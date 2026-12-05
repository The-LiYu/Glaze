use futures_util::stream::{FuturesUnordered, StreamExt};
use once_cell::sync::OnceCell;
use reqwest::Client;
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use crate::report::Emitter;

pub const BMCLAPI: &str = "https://bmclapi2.bangbang93.com";

fn build_client(pinned: Option<(&str, IpAddr)>) -> Client {
    let mut b = Client::builder()
        .connect_timeout(Duration::from_secs(20))
        // 下载没有总时长上限（294MB 在 200KB/s 下要 25 分钟，按总时长掐会把正常下载干掉），
        // 掐「不动」这件事交给 read_timeout 和分段里的慢速判定。
        .timeout(Duration::from_secs(1800))
        // 参考 PCL2：单次读 15~30s 没数据就认作死连接。这里取 8s，坏连接当天就能换掉。
        .read_timeout(Duration::from_secs(8))
        // PCL2 全程 HTTP/1.1；实测这条线路的 h2 会握手正常但不出数据，统一降级。
        .http1_only()
        .user_agent(crate::USER_AGENT)
        .pool_max_idle_per_host(32);
    if let Some((host, ip)) = pinned {
        b = b.resolve(host, std::net::SocketAddr::new(ip, 443));
    }
    b.build().expect("failed to build http client")
}

pub fn client() -> &'static Client {
    static C: OnceCell<Client> = OnceCell::new();
    C.get_or_init(|| build_client(None))
}

// ---------------------------------------------------------------------------
// CDN 边缘节点优选
//
// 同一个 CDN 域名经不同递归解析器会返回不同的边缘 IP，实测差距极大：
// 系统解析给到的 mediafilez.forgecdn.net 三个 IP 里两个完全不出数据、一个 20KB/s，
// 换成别的边缘节点后单连接能到 130~210KB/s。所以下载前先探一遍候选 IP，钉住最快的那个。
// ---------------------------------------------------------------------------

/// 优选结果的存活时间：节点会漂，半小时后重新探。
const EDGE_TTL: Duration = Duration::from_secs(30 * 60);
/// 探测时最多读这么多字节就够判断快慢了（2 秒内读不完的节点也不算快）
const EDGE_PROBE_BYTES: u64 = 512 * 1024;
/// 低于这个速度视为「这个节点不可用」
const EDGE_MIN_BYTES: u64 = 32 * 1024;

#[derive(Clone, Copy)]
struct EdgePick {
    ip: IpAddr,
    at: Instant,
}

fn edge_cache() -> &'static tokio::sync::Mutex<std::collections::HashMap<String, EdgePick>> {
    static M: OnceCell<tokio::sync::Mutex<std::collections::HashMap<String, EdgePick>>> = OnceCell::new();
    M.get_or_init(|| tokio::sync::Mutex::new(std::collections::HashMap::new()))
}

fn pinned_client(host: &str, ip: IpAddr) -> Client {
    static M: OnceCell<Mutex<std::collections::HashMap<(String, IpAddr), Client>>> = OnceCell::new();
    let m = M.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = m.lock().unwrap();
    guard
        .entry((host.to_string(), ip))
        .or_insert_with(|| build_client(Some((host, ip))))
        .clone()
}

fn host_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let host = rest.split('/').next()?;
    let host = host.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// 只有实测存在劣质节点的 CDN 才值得多花几百毫秒去挑；Mojang / BMCLAPI 这些都直连。
fn needs_edge_pick(host: &str) -> bool {
    host.ends_with("forgecdn.net")
}

/// 走 DoH 拿 A 记录（阿里 / DNSPod 的 JSON 接口，国内可达）
async fn doh_a(base: &str, host: &str) -> Vec<IpAddr> {
    let url = format!("{base}?name={host}&type=A");
    let Ok(resp) = client()
        .get(&url)
        .header("Accept", "application/dns-json")
        .timeout(Duration::from_secs(3))
        .send()
        .await
    else {
        return Vec::new();
    };
    let Ok(v) = resp.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    v.get("Answer")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("type").and_then(|t| t.as_u64()) == Some(1))
                .filter_map(|r| r.get("data").and_then(|d| d.as_str()))
                .filter_map(|s| s.parse::<IpAddr>().ok())
                .filter(|ip| ip.is_ipv4())
                .collect()
        })
        .unwrap_or_default()
}

/// 探一个 IP：限定范围只读前 512KB，看能读到多少
async fn probe_edge(host: &str, ip: IpAddr, url: &str) -> u64 {
    let c = pinned_client(host, ip);
    let Ok(resp) = c
        .get(url)
        .header("Range", format!("bytes=0-{}", EDGE_PROBE_BYTES - 1))
        .timeout(Duration::from_secs(4))
        .send()
        .await
    else {
        return 0;
    };
    if !resp.status().is_success() {
        return 0;
    }
    let mut got = 0u64;
    let mut stream = resp.bytes_stream();
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Some(Ok(chunk)) = stream.next().await {
        got += chunk.len() as u64;
        if got >= EDGE_PROBE_BYTES || Instant::now() >= deadline {
            break;
        }
    }
    got
}

/// 下载用的 client：forgecdn 这类域名返回钉了最快 IP 的，其余走全局 client。
///
/// 同一个域名只会探一次（持锁期间探测，后来者直接拿缓存），失败则退回默认 client 并在下次重试。
pub async fn download_client(url: &str) -> Client {
    let Some(host) = host_of(url) else {
        return client().clone();
    };
    if !needs_edge_pick(&host) {
        return client().clone();
    }
    let mut cache = edge_cache().lock().await;
    if let Some(p) = cache.get(&host) {
        if p.at.elapsed() < EDGE_TTL {
            return pinned_client(&host, p.ip);
        }
    }

    let mut cands: Vec<IpAddr> = Vec::new();
    let mut push = |ip: IpAddr| {
        if ip.is_ipv4() && !cands.contains(&ip) {
            cands.push(ip);
        }
    };
    if let Ok(addrs) = tokio::net::lookup_host((host.as_str(), 443u16)).await {
        for a in addrs {
            push(a.ip());
        }
    }
    for base in ["https://dns.alidns.com/resolve", "https://doh.pub/dns-query"] {
        for ip in doh_a(base, &host).await {
            push(ip);
        }
    }
    if cands.is_empty() {
        return client().clone();
    }

    let mut best: Option<(u64, IpAddr)> = None;
    let mut futs = futures_util::stream::iter(
        cands
            .iter()
            .copied()
            .map(|ip| {
                let host = host.clone();
                let url = url.to_string();
                async move { (probe_edge(&host, ip, &url).await, ip) }
            })
            .collect::<Vec<_>>(),
    )
    .buffer_unordered(8);
    while let Some((got, ip)) = futs.next().await {
        if got > best.map(|b| b.0).unwrap_or(0) {
            best = Some((got, ip));
        }
    }
    match best {
        Some((got, ip)) if got >= EDGE_MIN_BYTES => {
            eprintln!("[edge] {host} 选定 {ip}（探测 {got} B）");
            cache.insert(host.clone(), EdgePick { ip, at: Instant::now() });
            pinned_client(&host, ip)
        }
        _ => {
            eprintln!("[edge] {host} 无可用候选，退回默认解析");
            client().clone()
        }
    }
}

/// 下载镜像。kind: official / bmclapi / custom
#[derive(Clone, Debug)]
pub struct Mirror {
    pub kind: String,
    pub custom: String,
}

impl Mirror {
    pub fn new(kind: &str, custom: &str) -> Self {
        let k = if kind.is_empty() { "official" } else { kind };
        Self { kind: k.to_string(), custom: custom.trim().trim_end_matches('/').to_string() }
    }

    pub fn from_settings(s: &crate::settings::Settings) -> Self {
        Self::new(&s.mirror, &s.custom_mirror)
    }

    /// 镜像基地址；官方源没有镜像，返回 None
    pub fn base(&self) -> Option<String> {
        match self.kind.as_str() {
            "bmclapi" => Some(BMCLAPI.to_string()),
            "custom" if !self.custom.is_empty() => Some(self.custom.clone()),
            _ => None,
        }
    }

    /// 加载器安装专用：设置里选的是官方时也优先 BMCLAPI。
    ///
    /// Forge / NeoForge 的库只在 maven 上，官方源在国内经常要几十秒才回一个请求；
    /// BMCLAPI 实测快一个数量级。官方地址仍作为 `DlTask` 的备用地址保留。
    pub fn loader_mirror(s: &crate::settings::Settings) -> Self {
        let m = Self::from_settings(s);
        if m.base().is_some() {
            m
        } else {
            Self::new("bmclapi", "")
        }
    }

    /// 安装器 `--mirror` 要的地址。
    ///
    /// 安装器会把库地址整体改写成 `<mirror>/<相对路径>`（`maven.minecraftforge.net/x.jar`
    /// → `<mirror>/x.jar`），自己不认识 BMCLAPI 那种「所有 maven 都塞在 /maven/ 下」的
    /// 目录布局，所以基地址必须直接带 `/maven`。
    pub fn loader_mirror_arg(s: &crate::settings::Settings) -> String {
        match Self::loader_mirror(s).base() {
            Some(base) => format!("{}/maven", base.trim_end_matches('/')),
            None => String::new(),
        }
    }

    /// 官方地址 -> 镜像地址
    pub fn map(&self, url: &str) -> String {
        let Some(base) = self.base() else { return url.to_string() };
        let table: [(&str, String); 15] = [
            // 必须排在 neoforged 通用项前面：官方地址带 `releases/`，BMCLAPI 上没有这一段
            ("https://maven.neoforged.net/releases", format!("{base}/maven")),
            ("https://launchermeta.mojang.com", base.clone()),
            ("https://piston-meta.mojang.com", base.clone()),
            ("https://piston-data.mojang.com", base.clone()),
            ("https://launcher.mojang.com", base.clone()),
            ("https://resources.download.minecraft.net", format!("{base}/assets")),
            ("https://libraries.minecraft.net", format!("{base}/maven")),
            ("https://files.minecraftforge.net/maven", format!("{base}/maven")),
            ("https://maven.minecraftforge.net", format!("{base}/maven")),
            ("https://maven.fabricmc.net", format!("{base}/maven")),
            ("https://meta.fabricmc.net", format!("{base}/fabric-meta")),
            ("https://meta.quiltmc.org", format!("{base}/quilt-meta")),
            ("https://maven.quiltmc.org", format!("{base}/maven")),
            ("https://maven.neoforged.net", format!("{base}/maven")),
            ("https://maven.parchmentmc.org", format!("{base}/maven")),
        ];
        for (from, to) in table {
            if let Some(rest) = url.strip_prefix(from) {
                return format!("{to}{rest}");
            }
        }
        url.to_string()
    }

    /// 依次尝试的地址：镜像优先，官方兜底
    pub fn candidates(&self, url: &str) -> Vec<String> {
        let mapped = self.map(url);
        let mut out = vec![mapped.clone()];
        if mapped != url {
            out.push(url.to_string());
        }
        out.dedup();
        out
    }
}

pub fn sha1_of(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha1::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(format!("{:x}", hasher.finalize()))
}

#[derive(Serialize, Clone)]
pub struct ProgressPayload {
    pub label: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub speed: u64,
    /// 手动指定的百分比（0~100）。`None` 表示靠 files / bytes 计数算，界面走不确定态。
    /// 给 Forge / NeoForge installer 这种「只有一个 java 进程、没有下载计数」的阶段用。
    pub percent: Option<f64>,
}

#[derive(Clone, Default)]
pub struct Progress {
    label: Arc<Mutex<String>>,
    percent: Arc<Mutex<Option<f64>>>,
    /// 派生百分比（按 bytes / files 算出来的）的历史峰值；换阶段时归零。
    /// 单独存一份，否则一旦写进 `percent` 就再也不重算，百分比会永远停在第一个值。
    peak: Arc<Mutex<f64>>,
    pub files_total: Arc<AtomicU64>,
    pub files_done: Arc<AtomicU64>,
    pub bytes_total: Arc<AtomicU64>,
    pub bytes_done: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
}

impl Progress {
    pub fn new(label: &str) -> Self {
        let p = Self::default();
        p.set_label(label);
        p
    }

    pub fn set_label(&self, text: &str) {
        if let Ok(mut l) = self.label.lock() {
            *l = text.to_string();
        }
    }

    pub fn percent(&self) -> Option<f64> {
        self.percent.lock().ok().and_then(|p| *p)
    }

    /// 只许往上走，避免不同阶段来回跳（例如下载完 98% 又退回 3%）
    pub fn raise_percent(&self, value: f64) {
        if let Ok(mut p) = self.percent.lock() {
            let v = value.clamp(0.0, 100.0);
            if p.map(|cur| v > cur).unwrap_or(true) {
                *p = Some(v);
            }
        }
    }

    /// 兜底蠕动：真实进度拿不到时（安装器把自己的下载吞掉了），每秒挪一点，别让条看着卡死。
    /// 返回停止句柄，调用方结束阶段时置 true。
    pub fn spawn_creep(&self, step: f64, cap: f64) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                // 取消后别再偷偷把进度往上推，否则界面上看着像还在干活
                if stop2.load(Ordering::Relaxed) || me.cancelled() {
                    break;
                }
                let cur = me.percent().unwrap_or(0.0);
                if cur < cap {
                    me.raise_percent((cur + step).min(cap));
                }
            }
        });
        stop
    }

    pub fn add_total_file(&self) {
        self.files_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_total_bytes(&self, n: u64) {
        self.bytes_total.fetch_add(n, Ordering::Relaxed);
    }

    pub fn add_done_file(&self) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_bytes(&self, n: u64) {
        self.bytes_done.fetch_add(n, Ordering::Relaxed);
    }

    /// 分段下载失败回退单连接时，把已计入的字节退回去，免得百分比与速度翻倍
    pub fn discard_bytes(&self, n: u64) {
        self.bytes_done.fetch_sub(n, Ordering::Relaxed);
    }

    /// 换阶段时把显式百分比清掉，让新阶段自己从低处重新走。
    /// `raise_percent` 只许往上，不先清的话上个阶段留下的 100% 会一直顶着。
    pub fn clear_percent(&self) {
        if let Ok(mut p) = self.percent.lock() {
            *p = None;
        }
        if let Ok(mut p) = self.peak.lock() {
            *p = 0.0;
        }
    }

    /// 一批下载开始时调一次：清掉上一阶段留下的显式百分比与计数。
    /// 安装器那种「没有下载计数」的阶段会把 percent 一路推到 100，
    /// 不清理的话后面真正的下载阶段会一直顶着 100%，看着像卡死。
    pub fn begin_batch(&self) {
        self.clear_percent();
        self.files_total.store(0, Ordering::Relaxed);
        self.files_done.store(0, Ordering::Relaxed);
        self.bytes_total.store(0, Ordering::Relaxed);
        self.bytes_done.store(0, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// 每个阶段开头调一次：用户点了「取消」就在这里直接退出，
    /// 别让解压 / 安装器 / 归位这些不经过下载队列的步骤继续跑完。
    pub fn ensure_not_cancelled(&self) -> Result<(), String> {
        if self.cancelled() {
            Err("已取消".into())
        } else {
            Ok(())
        }
    }

    pub fn snapshot(&self, speed: u64) -> ProgressPayload {
        let files_done = self.files_done.load(Ordering::Relaxed);
        let files_total = self.files_total.load(Ordering::Relaxed);
        let bytes_done = self.bytes_done.load(Ordering::Relaxed);
        let bytes_total = self.bytes_total.load(Ordering::Relaxed);
        // 没有显式百分比时按字节算（再不行按文件数）。这条派生值也要过单调闸门：
        // 分段下载超时会 discard_bytes 把已计字节退回去重下，字节比例就会掉头，
        // 界面上表现为进度条回缩、来回蹦。这里只记历史峰值，换阶段
        // （clear_percent / begin_batch）才归零。
        let percent = match self.percent() {
            Some(p) => Some(p),
            None => {
                let derived = if bytes_total > 0 {
                    Some((bytes_done.min(bytes_total) as f64 / bytes_total as f64) * 100.0)
                } else if files_total > 0 {
                    Some((files_done.min(files_total) as f64 / files_total as f64) * 100.0)
                } else {
                    None
                };
                derived.map(|d| {
                    self.peak
                        .lock()
                        .map(|mut peak| {
                            if d > *peak {
                                *peak = d;
                            }
                            *peak
                        })
                        .unwrap_or(d)
                })
            }
        };
        ProgressPayload {
            label: self.label.lock().map(|l| l.clone()).unwrap_or_default(),
            files_done,
            files_total,
            bytes_done,
            bytes_total,
            speed,
            percent,
        }
    }

    /// 起一个定时上报任务，返回停止句柄
    pub fn spawn_reporter(&self, app: Option<Emitter>, event: &'static str) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let Some(app) = app else { return stop };
        let stop2 = stop.clone();
        let me = self.clone();
        let ev = event.to_string();
        tokio::spawn(async move {
            let mut last_bytes = 0u64;
            let mut last_t = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(220)).await;
                let now = Instant::now();
                let bytes = me.bytes_done.load(Ordering::Relaxed);
                let dt = now.duration_since(last_t).as_secs_f64().max(0.001);
                let speed = ((bytes.saturating_sub(last_bytes)) as f64 / dt) as u64;
                last_bytes = bytes;
                last_t = now;
                app.emit(&ev, me.snapshot(speed));
                if stop2.load(Ordering::Relaxed) {
                    app.emit(&ev, me.snapshot(speed));
                    break;
                }
            }
        });
        stop
    }
}

/// 整段安装常驻的上报任务句柄，Drop 时停。
///
/// 注意：`download_all` 只在自己的下载期间上报；Forge / NeoForge 跑 Java 安装器那段
/// 没有任何 download_all 在跑，界面一条进度事件都收不到，进度条就永远是死的。
/// 所以要在整个安装外面套一层常驻上报。
pub struct ReporterGuard(Arc<AtomicBool>);

impl Drop for ReporterGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Progress {
    /// 整个安装期间常驻上报（没有 emitter 时返回 None，不占资源）
    pub fn keep_reporting(&self, app: Option<Emitter>, event: &'static str) -> Option<ReporterGuard> {
        app.as_ref()?;
        Some(ReporterGuard(self.spawn_reporter(app, event)))
    }
}

#[derive(Clone)]
pub struct DlTask {
    pub url: String,
    pub alt_url: Option<String>,
    pub path: PathBuf,
    pub sha1: Option<String>,
    pub size: u64,
}

impl DlTask {
    pub fn new(mirror: &Mirror, official_url: &str, path: PathBuf, sha1: Option<String>, size: u64) -> Self {
        let mapped = mirror.map(official_url);
        let alt_url = if mapped != official_url { Some(official_url.to_string()) } else { None };
        Self { url: mapped, alt_url, path, sha1, size }
    }
}

/// 半成品文件名：`a.jar` → `a.jar.part`（保留扩展名，避免 `a.jar`/`a.zip` 撞成同一个 `a.part`）
fn part_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Windows 上刚写完的文件偶尔被杀软/索引器占住，rename 会短暂报拒绝访问，重试几次
async fn rename_with_retry(from: &Path, to: &Path) -> Result<(), String> {
    let mut err = String::new();
    for attempt in 0..3u64 {
        match tokio::fs::rename(from, to).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                err = e.to_string();
                tokio::time::sleep(Duration::from_millis(200 * (attempt + 1))).await;
            }
        }
    }
    Err(format!("重命名 {} 失败：{err}", to.display()))
}

/// 这个任务要不要走分段下载；返回要分几段（None = 走单连接）。
fn segment_plan(task: &DlTask) -> Option<u64> {
    if task.size < SEGMENT_MIN_SIZE || task.path.exists() || part_path(&task.path).exists() {
        return None;
    }
    Some((task.size / SEGMENT_MIN_SIZE).clamp(2, SEGMENT_MAX))
}

async fn download_one(task: &DlTask, prog: &Progress) -> Result<(), String> {
    if prog.cancelled() {
        return Err("已取消".into());
    }
    if let Some(parent) = task.path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| format!("创建目录失败：{e}"))?;
    }
    // 大文件先试多连接分段：CDN 单连接常被限到几百 KB/s，开几段能明显变快。
    // 只在「知道大小、还没有半截文件」时走——有 .part 时续传逻辑已经在手，别弄两套。
    if let Some(segs) = segment_plan(task) {
        let before = prog.bytes_done.load(Ordering::Relaxed);
        match download_segmented(task, prog, segs).await {
            Ok(()) => return Ok(()),
            Err(e) if e == "已取消" => return Err(e),
            Err(e) => {
                // 服务端不支持 Range / 某段失败：把分段已经计入的字节退回去，交回单连接重下
                let spent = prog.bytes_done.load(Ordering::Relaxed).saturating_sub(before);
                prog.discard_bytes(spent);
                for i in 0..segs as usize {
                    let _ = tokio::fs::remove_file(seg_part_path(&task.path, i)).await;
                }
                eprintln!("[download] 分段下载失败，改用单连接：{e}");
            }
        }
    }
    // 已有文件校验
    if task.path.exists() {
        if let Some(expected) = &task.sha1 {
            if let Some(actual) = sha1_of(&task.path) {
                if actual.eq_ignore_ascii_case(expected) {
                    prog.add_done_file();
                    prog.add_bytes(task.size);
                    return Ok(());
                }
            }
        } else if task.size > 0
            && std::fs::metadata(&task.path)
                .map(|m| m.len() == task.size)
                .unwrap_or(false)
        {
            prog.add_done_file();
            prog.add_bytes(task.size);
            return Ok(());
        }
    }

    let mut last_err = String::new();
    // 有些任务建的时候不知道大小（installer jar 就没给 size），第一次拿到响应头就把总补上，
    // 否则 bytes_total 一直是 0，进度条永远是 0%
    let mut size_patched = false;
    // 续传时 .part 里已有的字节要计入进度；只计一次，免得每次重试都重复累加
    let mut resume_counted = false;
    let tmp = part_path(&task.path);
    for attempt in 0..4u64 {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        // 上一次可能刚好写完、只差改名：直接收尾，别重下
        if let Ok(meta) = std::fs::metadata(&tmp) {
            let len = meta.len();
            let acceptable = match &task.sha1 {
                Some(expected) => sha1_of(&tmp)
                    .map(|a| a.eq_ignore_ascii_case(expected))
                    .unwrap_or(false),
                None => task.size > 0 && len == task.size,
            };
            if acceptable && rename_with_retry(&tmp, &task.path).await.is_ok() {
                prog.add_done_file();
                return Ok(());
            }
        }
        // 偶数次走主地址（镜像），奇数次切备用地址（官方），避免单向失效
        let target = match (attempt % 2, &task.alt_url) {
            (1, Some(alt)) => alt.clone(),
            _ => task.url.clone(),
        };
        // 有半截文件就带 Range 接着下；比目标还大说明这份 .part 不可信，从头来
        let have = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        let resume_at = if have > 0 && (task.size == 0 || have < task.size) {
            Some(have)
        } else {
            if have > 0 {
                let _ = std::fs::remove_file(&tmp);
            }
            None
        };
        let mut req = download_client(&target).await.get(&target);
        if let Some(from) = resume_at {
            req = req.header("Range", format!("bytes={from}-"));
        }
        let resp = req.timeout(Duration::from_secs(20)).send().await;
        let resp = match resp {
            Ok(r) if r.status().is_success() => r,
            Ok(r) if r.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && resume_at.is_some() => {
                // 服务端说范围不合法，丢掉半截文件从头下
                let _ = tokio::fs::remove_file(&tmp).await;
                last_err = "续传范围无效，已丢弃半截文件".into();
                continue;
            }
            Ok(r) => {
                let status = r.status();
                last_err = format!("HTTP {status}");
                let wait = if status.as_u16() == 429 { 1200 * (attempt + 1) } else { 500 * (attempt + 1) };
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                continue;
            }
        };

        // 大小未知的任务：按 Content-Length 补齐总量（只补一次，重试不再累加；
        // 续传时拿到的长度只是剩余部分，不能当总大小）
        if task.size == 0 && !size_patched && resume_at.is_none() {
            if let Some(len) = resp.content_length() {
                if len > 0 {
                    prog.add_total_bytes(len);
                    size_patched = true;
                }
            }
        }

        use tokio::io::AsyncWriteExt;
        // 206 才说明服务端接受了 Range；200 意味着不支持续传，只能整份重下
        let append = resume_at.is_some() && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let mut file = if append {
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(&tmp)
                .await
                .map_err(|e| format!("写入失败：{e}"))?
        } else {
            tokio::fs::File::create(&tmp).await.map_err(|e| format!("写入失败：{e}"))?
        };
        if append && !resume_counted {
            if let Some(from) = resume_at {
                prog.add_bytes(from);
            }
            resume_counted = true;
        }
        let mut stream = resp.bytes_stream();
        let mut ok = true;
        // 一条连接超过阈值没有数据就认作死连接；阈值随失败次数放宽（15→30 秒），
        // 避免把「慢但还在传」的连接判死。断掉后靠 .part 续传接着下。
        let mut stalled = false;
        let limit = read_timeout(attempt);
        loop {
            let next = match tokio::time::timeout(limit, stream.next()).await {
                Ok(v) => v,
                Err(_) => {
                    stalled = true;
                    ok = false;
                    break;
                }
            };
            let Some(chunk) = next else { break };
            if prog.cancelled() {
                ok = false;
                break;
            }
            match chunk {
                Ok(bytes) => {
                    if file.write_all(&bytes).await.is_err() {
                        ok = false;
                        break;
                    }
                    prog.add_bytes(bytes.len() as u64);
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let _ = file.flush().await;
        drop(file);
        if stalled {
            invalidate_edge(&target).await;
        }

        if !ok {
            // 断网 / 手动取消：保留 .part，下次从断点接着下
            if prog.cancelled() {
                return Err("已取消".into());
            }
            last_err = "下载中断，已保留断点".into();
            continue;
        }
        // 知道大小就要求长度对得上，短一截说明连接被提前掐断，留着 .part 续传
        if task.size > 0 {
            let now = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
            if now != task.size {
                last_err = format!("大小不符（{now} / {}），已保留断点", task.size);
                continue;
            }
        }
        // 校验
        if let Some(expected) = &task.sha1 {
            match sha1_of(&tmp) {
                Some(actual) if actual.eq_ignore_ascii_case(expected) => {}
                _ => {
                    // 内容不对，续传也没意义，整份丢弃
                    let _ = tokio::fs::remove_file(&tmp).await;
                    last_err = "哈希校验失败".into();
                    continue;
                }
            }
        }
        rename_with_retry(&tmp, &task.path).await?;
        prog.add_done_file();
        return Ok(());
    }
    Err(format!("下载失败 {}：{}", task.path.display(), last_err))
}

/// 多大的文件才值得开多连接分段下载。小文件开分段反而更慢（额外握手、服务端限流）。
const SEGMENT_MIN_SIZE: u64 = 8 * 1024 * 1024;
/// 单文件最多分几段并发。CDN 对单连接限速严重，段数太少大文件就是一条慢管子；
/// 但也不是越多越好，整条线路就那么多带宽，段数上限和 `download_threads` 一起兜住总连接数。
const SEGMENT_MAX: u64 = 8;

/// 读超时：起步 15 秒，失败一次放宽 10 秒，封顶 30 秒。
///
/// 参考 PCL 的 `max(连接均值, 15s) × (1+失败次数)` 封顶 30 秒。固定 8 秒会把
/// 「慢但还在传」的连接判死，换到的节点未必更快，还白扔已经下好的数据。
fn read_timeout(attempt: u64) -> Duration {
    Duration::from_secs((15 + 10 * attempt).min(30))
}

/// 段内续传的起点：`want` 是这一段的总长度，`have` 是 `.part.<i>` 已有字节。
/// 已经写满返回 `None`（不必再发请求）。
fn seg_resume_start(start: u64, want: u64, have: u64) -> Option<u64> {
    if have >= want {
        None
    } else {
        Some(start + have)
    }
}

/// 丢掉某个域名的优选结果：连接反复卡死时用，下次重新探一遍候选
async fn invalidate_edge(url: &str) {
    let Some(host) = host_of(url) else { return };
    if !needs_edge_pick(&host) {
        return;
    }
    edge_cache().lock().await.remove(&host);
}

/// 下载一段到 `<file>.part.<i>`，返回实际写入字节数
async fn download_segment(
    task: &DlTask,
    start: u64,
    end: u64,
    i: usize,
    prog: &Progress,
    attempt: u64,
) -> Result<u64, String> {
    use tokio::io::AsyncWriteExt;
    let part = seg_part_path(&task.path, i);
    let want = end - start + 1;
    // 段内续传：上一次中断留下的部分接着用，不从段首重来。
    // 旧逻辑一次卡顿就删掉 `.part.<i>` 重下整段，8 MB 一段等于白下 8 MB。
    let mut have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if have > want {
        // 比这一段还长，说明文件被换过，这份半成品不可信
        let _ = tokio::fs::remove_file(&part).await;
        have = 0;
    }
    let Some(from) = seg_resume_start(start, want, have) else {
        return Ok(want);
    };
    let resp = download_client(&task.url)
        .await
        .get(&task.url)
        .header("Range", format!("bytes={from}-{end}"))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    // 服务器不认 Range（回 200）或范围无效：整份文件当一段处理没有意义，退回去单连接
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        let _ = tokio::fs::remove_file(&part).await;
        return Err("服务端不支持分段".into());
    }
    let mut file = tokio::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&part)
        .await
        .map_err(|e| format!("写入失败：{e}"))?;
    let mut written = have;
    let mut stream = resp.bytes_stream();
    let limit = read_timeout(attempt);
    loop {
        let next = match tokio::time::timeout(limit, stream.next()).await {
            Ok(v) => v,
            Err(_) => {
                let _ = file.flush().await;
                drop(file);
                // 保留 .part 与已计字节：下一次从断点续，进度不回缩
                return Err(format!("连接 {} 秒无数据", limit.as_secs()));
            }
        };
        let Some(chunk) = next else { break };
        if prog.cancelled() {
            let _ = file.flush().await;
            drop(file);
            return Err("已取消".into());
        }
        match chunk {
            Ok(bytes) => {
                if file.write_all(&bytes).await.is_err() {
                    let _ = file.flush().await;
                    drop(file);
                    return Err("写入失败".into());
                }
                written += bytes.len() as u64;
                prog.add_bytes(bytes.len() as u64);
            }
            Err(_) => {
                let _ = file.flush().await;
                drop(file);
                return Err("下载中断".into());
            }
        }
    }
    let _ = file.flush().await;
    drop(file);
    if written != want {
        return Err(format!("分段长度不符（{written} / {want}）"));
    }
    Ok(written)
}

/// 多连接分段下载。
///
/// 前提：知道确切大小、且没有现成的 `.part`（断点续传走 `download_one`，语义简单得多）。
/// 每段写独立的 `<file>.part.<i>`，全部下完按顺序拼成 `<file>.part`，再走统一的校验 + 改名。
/// 任何一段失败（含服务端不支持 Range）整体失败，由调用方退回单连接重下。
async fn download_segmented(task: &DlTask, prog: &Progress, segs: u64) -> Result<(), String> {
    let tmp = part_path(&task.path);
    let total = task.size;
    let seg_size = total.div_ceil(segs.max(1));
    let ranges: Vec<(u64, u64)> = (0..segs.max(1))
        .map(|i| (i * seg_size, ((i + 1) * seg_size).min(total) - 1))
        .collect();
    let parts: Vec<PathBuf> = (0..ranges.len())
        .map(|i| seg_part_path(&task.path, i))
        .collect();
    async fn cleanup(paths: &[PathBuf]) {
        for p in paths {
            let _ = tokio::fs::remove_file(p).await;
        }
    }

    // 各段并发拉，谁先完成谁先回来；单段卡死只重试这一段，不牵连整份文件
    let mut futs = FuturesUnordered::new();
    for (i, (start, end)) in ranges.iter().copied().enumerate() {
        let t = task.clone();
        let p = prog.clone();
        futs.push(async move {
            let mut last_err = String::new();
            for attempt in 0..4u64 {
                match download_segment(&t, start, end, i, &p, attempt).await {
                    Ok(n) => return Ok(n),
                    Err(e) if e == "已取消" => return Err(e),
                    Err(e) => {
                        last_err = e;
                        // 这条线路上的节点可能整体变差，丢掉优选结果，下一轮重新挑
                        invalidate_edge(&t.url).await;
                        tokio::time::sleep(Duration::from_millis(300 * (attempt + 1))).await;
                    }
                }
            }
            Err(last_err)
        });
    }
    let mut first_err: Option<String> = None;
    while let Some(res) = futs.next().await {
        if let Err(e) = res {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }
    if let Some(e) = first_err {
        cleanup(&parts).await;
        return Err(e);
    }

    // 按序号拼成 .part
    {
        use tokio::io::AsyncWriteExt;
        let mut out = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| format!("写入失败：{e}"))?;
        for p in &parts {
            let mut src = tokio::fs::File::open(p)
                .await
                .map_err(|e| format!("读取分段失败：{e}"))?;
            tokio::io::copy(&mut src, &mut out)
                .await
                .map_err(|e| format!("拼接分段失败：{e}"))?;
        }
        let _ = out.flush().await;
    }
    cleanup(&parts).await;

    if let Some(expected) = &task.sha1 {
        let ok = sha1_of(&tmp)
            .map(|a| a.eq_ignore_ascii_case(expected))
            .unwrap_or(false);
        if !ok {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err("哈希校验失败".into());
        }
    }
    rename_with_retry(&tmp, &task.path).await?;
    prog.add_done_file();
    Ok(())
}

/// 分段临时文件：`a.jar` → `a.jar.part.0`、`a.jar.part.1`…
fn seg_part_path(path: &Path, i: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".part.{i}"));
    PathBuf::from(s)
}

/// 下载批次计时写盘（仅调试用）。
///
/// 设了 `GLAZE_DL_BENCH=<文件路径>` 才写，一行一批：
/// `unix秒  文件数  字节数  耗时秒  平均MB/s  是否成功`。
/// 用来对比改动前后的真实吞吐，不参与任何业务逻辑，也不记录 URL 与账号信息。
fn bench_write(path: &str, files: usize, bytes: u64, ok: bool, t0: Instant) {
    use std::io::Write as _;
    let secs = t0.elapsed().as_secs_f64().max(0.001);
    let mbs = bytes as f64 / 1048576.0 / secs;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{now}\t{files}\t{bytes}\t{secs:.1}\t{mbs:.2}\t{ok}");
    }
}

/// 下载入口：按设置选引擎（v2 全局块队列 / v1 旧的按文件分段）。
pub async fn download_all(app: Option<Emitter>, tasks: Vec<DlTask>, prog: &Progress, concurrency: usize) -> Result<(), String> {
    if crate::settings::Settings::load().download_engine == "v1" {
        return download_all_v1(app, tasks, prog, concurrency).await;
    }
    download_all_v2(app, tasks, prog, concurrency).await
}

/// v1：并发按文件算，每个大文件再切 8 段。
pub(crate) async fn download_all_v1(app: Option<Emitter>, tasks: Vec<DlTask>, prog: &Progress, concurrency: usize) -> Result<(), String> {
    // 这一批从现在开始自己算百分比，先把上一阶段的残留清干净
    prog.begin_batch();
    for t in &tasks {
        prog.add_total_file();
        // 大小未知的任务（profile json 里没给 size）不计入字节总量，否则百分比会飙到几千万
        if t.size > 0 {
            prog.add_total_bytes(t.size);
        }
    }
    let stop = prog.spawn_reporter(app.clone(), "install-progress");
    let bench = std::env::var("GLAZE_DL_BENCH").ok();
    let bench_t0 = Instant::now();
    let bench_n = tasks.len();
    let mut futs = FuturesUnordered::new();
    let mut iter = tasks.into_iter();
    let conc = concurrency.max(1);
    for _ in 0..conc {
        if let Some(t) = iter.next() {
            let p = prog.clone();
            futs.push(tokio::spawn(async move { download_one(&t, &p).await }));
        }
    }
    let mut first_err: Option<String> = None;
    while let Some(res) = futs.next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e.to_string());
                }
            }
        }
        if prog.cancelled() {
            break;
        }
        if let Some(t) = iter.next() {
            let p = prog.clone();
            futs.push(tokio::spawn(async move { download_one(&t, &p).await }));
        }
    }
    stop.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(260)).await;
    let bench_bytes = prog.bytes_done.load(Ordering::Relaxed);
    if let Some(path) = bench.as_deref() {
        bench_write(path, bench_n, bench_bytes, first_err.is_none(), bench_t0);
    }
    if prog.cancelled() {
        return Err("已取消".into());
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    // 这一批全下完了，把条推满；调用方随后会收起进度行
    prog.raise_percent(100.0);
    Ok(())
}

/// 块大小照 PCL：固定 256 KB。块越小，一次卡顿或断流要重下的量越少。
const V2_PIECE: u64 = 256 * 1024;
/// 全局连接上限：整批共用，不随文件数放大。
/// PCL 的默认下载线程是 63 + 1 = 64，这里对齐同一个量级。
const V2_WORKERS_MAX: usize = 64;
/// 同一块最多重排多少次。PCL 的做法是「重排队让别的线程再试」，不轻易判整批失败。
const V2_PIECE_RETRIES: u32 = 8;

/// 一个文件在 v2 里的状态
struct PieceJob {
    task: DlTask,
    /// 还没写完的块数
    left: AtomicUsize,
    /// 有人已经用单连接兜底下完了（服务端不认 Range 时）
    done: AtomicBool,
    /// 兜底只能有一个 worker 做
    fallback: AtomicBool,
    err: Mutex<Option<String>>,
}

impl PieceJob {
    fn fail(&self, e: String) {
        if let Ok(mut slot) = self.err.lock() {
            if slot.is_none() {
                *slot = Some(e);
            }
        }
    }

    fn failed(&self) -> Option<String> {
        self.err.lock().ok().and_then(|g| g.clone())
    }
}

/// 一块的结局
enum PieceErr {
    /// 用户取消
    Cancelled,
    /// 服务端不认 Range（回 200 全文）
    NoRange,
    /// 这一次失败，`written` 是已经落盘、可以接着下的字节数
    Failed { written: u64, msg: String },
}

/// v2 下载引擎：全局连接池 + 256 KB 块队列 + 动态抢块 + 块内续传。
///
/// 这是按 PCL 的下载模型重写的调度层：
/// - 连接数是全局的，所有线程共用一个块队列，谁空谁领，等价于 PCL 的「慢线程从队尾抢块」；
/// - 单块失败不丢已下字节：把 `off + written` 之后的剩余部分重新排队，换个源再试；
/// - 同一块重排 8 次仍失败才判整批失败，不再是「三次不成直接报错」；
/// - 服务端不认 Range 时，该文件退回单连接整份下载，其余文件不受影响。
async fn download_all_v2(
    app: Option<Emitter>,
    tasks: Vec<DlTask>,
    prog: &Progress,
    concurrency: usize,
) -> Result<(), String> {
    prog.begin_batch();
    let workers = (concurrency.max(1)).clamp(4, V2_WORKERS_MAX);
    let mut jobs: Vec<Arc<PieceJob>> = Vec::new();
    let mut no_size: Vec<DlTask> = Vec::new();

    for t in tasks {
        prog.add_total_file();
        if t.size > 0 {
            prog.add_total_bytes(t.size);
        }
        if t.size == 0 {
            // 大小未知（installer jar 之类）交给单连接逻辑，它在拿到响应头后补总量
            no_size.push(t);
            continue;
        }
        if already_complete(&t) {
            prog.add_done_file();
            prog.add_bytes(t.size);
            continue;
        }
        jobs.push(Arc::new(PieceJob {
            task: t,
            left: AtomicUsize::new(0),
            done: AtomicBool::new(false),
            fallback: AtomicBool::new(false),
            err: Mutex::new(None),
        }));
    }

    // (文件下标, 起始偏移, 长度, 已失败次数)
    let mut queue: VecDeque<(usize, u64, u64, u32)> = VecDeque::new();
    for (i, job) in jobs.iter().enumerate() {
        let want = job.task.size;
        let mut off = 0u64;
        let mut count = 0usize;
        while off < want {
            let len = V2_PIECE.min(want - off);
            queue.push_back((i, off, len, 0));
            off += len;
            count += 1;
        }
        job.left.store(count, Ordering::SeqCst);
        // v2 按块随便写，旧的 .part 里哪些块已完成无从判断，直接重来
        let part = part_path(&job.task.path);
        let _ = std::fs::remove_file(&part);
        if let Some(dir) = part.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&part)
            .map_err(|e| format!("创建临时文件失败：{e}"))?;
        // 先占好大小，多连接各自 seek 写自己的块
        f.set_len(want).map_err(|e| format!("预分配失败：{e}"))?;
    }

    let queue = Arc::new(Mutex::new(queue));
    let jobs = Arc::new(jobs);
    let mut handles = Vec::new();
    for _ in 0..workers {
        let q = queue.clone();
        let js = jobs.clone();
        let p = prog.clone();
        handles.push(tokio::spawn(async move {
            v2_worker(q, js, p).await;
        }));
    }
    for h in handles {
        let _ = h.await;
    }

    if prog.cancelled() {
        return Err("已取消".into());
    }
    if let Some(e) = jobs.iter().find_map(|j| j.failed()) {
        return Err(e);
    }

    // 大小未知的任务走单连接，数量很少，限到同样的连接数
    if !no_size.is_empty() {
        let mut futs = FuturesUnordered::new();
        let mut iter = no_size.into_iter();
        for _ in 0..workers.min(4) {
            if let Some(t) = iter.next() {
                let p = prog.clone();
                futs.push(tokio::spawn(async move { download_one(&t, &p).await }));
            }
        }
        let mut first_err: Option<String> = None;
        while let Some(res) = futs.next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
            if prog.cancelled() {
                return Err("已取消".into());
            }
            if let Some(t) = iter.next() {
                let p = prog.clone();
                futs.push(tokio::spawn(async move { download_one(&t, &p).await }));
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
    }

    prog.raise_percent(100.0);
    let _ = app; // v2 的进度由调用方的常驻 reporter 上报
    Ok(())
}

/// v2 的一个 worker：领块 → 下一块，失败就把剩余部分塞回队尾。
async fn v2_worker(
    queue: Arc<Mutex<VecDeque<(usize, u64, u64, u32)>>>,
    jobs: Arc<Vec<Arc<PieceJob>>>,
    prog: Progress,
) {
    loop {
        if prog.cancelled() {
            return;
        }
        if jobs.iter().any(|j| j.failed().is_some()) {
            return;
        }
        let next = queue.lock().ok().and_then(|mut q| q.pop_front());
        let Some((idx, off, len, fails)) = next else { return };
        let job = jobs[idx].clone();
        if job.done.load(Ordering::Relaxed) {
            continue;
        }
        match v2_fetch_piece(&job.task, off, len, fails, &prog).await {
            Ok(()) => {
                if job.left.fetch_sub(1, Ordering::SeqCst) == 1 {
                    if let Err(e) = v2_finish(&job, &prog).await {
                        job.fail(e);
                    }
                }
            }
            Err(PieceErr::Cancelled) => return,
            Err(PieceErr::NoRange) => {
                // 这个文件改成单连接整份下；只让一个 worker 做，其余块直接丢弃
                if !job.fallback.swap(true, Ordering::SeqCst) {
                    match download_one(&job.task, &prog).await {
                        Ok(()) => {
                            job.done.store(true, Ordering::SeqCst);
                        }
                        Err(e) => job.fail(e),
                    }
                }
            }
            Err(PieceErr::Failed { written, msg }) => {
                // 已经落盘的字节不丢，从 off + written 继续；失败次数记在这块头上
                if written > 0 {
                    if let Ok(mut q) = queue.lock() {
                        q.push_back((idx, off + written, len - written, fails + 1));
                        continue;
                    }
                }
                if fails + 1 >= V2_PIECE_RETRIES {
                    job.fail(format!("{msg}（块 {off}，已重试 {fails} 次）"));
                    continue;
                }
                if let Ok(mut q) = queue.lock() {
                    // 换到队尾，让别的连接先试
                    q.push_back((idx, off, len, fails + 1));
                }
                tokio::time::sleep(Duration::from_millis(200 * (fails as u64 + 1).min(3))).await;
            }
        }
    }
}

/// v2 里判断文件是不是已经完整（避免重复下载）
fn already_complete(t: &DlTask) -> bool {
    let Ok(meta) = std::fs::metadata(&t.path) else { return false };
    if t.size > 0 && meta.len() != t.size {
        return false;
    }
    match &t.sha1 {
        Some(expected) => sha1_of(&t.path)
            .map(|a| a.eq_ignore_ascii_case(expected))
            .unwrap_or(false),
        None => t.size > 0 && meta.len() == t.size,
    }
}

/// 取一块写进 `.part` 的指定偏移。一次调用只发一次请求，失败交给 worker 重排。
async fn v2_fetch_piece(
    task: &DlTask,
    off: u64,
    len: u64,
    fails: u32,
    prog: &Progress,
) -> Result<(), PieceErr> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};
    let part = part_path(&task.path);
    let end = off + len - 1;
    if prog.cancelled() {
        return Err(PieceErr::Cancelled);
    }
    // 失败过的块轮换备用地址
    let target = match (fails % 2, &task.alt_url) {
        (1, Some(alt)) => alt.clone(),
        _ => task.url.clone(),
    };
    let resp = download_client(&target)
        .await
        .get(&target)
        .header("Range", format!("bytes={off}-{end}"))
        .timeout(Duration::from_secs(20))
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            return Err(PieceErr::Failed {
                written: 0,
                msg: e.to_string(),
            })
        }
    };
    let status = resp.status();
    if status == reqwest::StatusCode::OK {
        return Err(PieceErr::NoRange);
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(PieceErr::Failed {
            written: 0,
            msg: format!("HTTP {status}"),
        });
    }

    let mut file = match tokio::fs::OpenOptions::new().write(true).open(&part).await {
        Ok(f) => f,
        Err(e) => {
            return Err(PieceErr::Failed {
                written: 0,
                msg: format!("写入失败：{e}"),
            })
        }
    };
    if let Err(e) = file.seek(std::io::SeekFrom::Start(off)).await {
        return Err(PieceErr::Failed {
            written: 0,
            msg: format!("定位失败：{e}"),
        });
    }
    let mut written = 0u64;
    let mut stream = resp.bytes_stream();
    let limit = read_timeout(fails as u64);
    while written < len {
        match tokio::time::timeout(limit, stream.next()).await {
            Ok(Some(Ok(bytes))) => {
                let take = bytes.len().min((len - written) as usize);
                if file.write_all(&bytes[..take]).await.is_err() {
                    break;
                }
                written += take as u64;
                prog.add_bytes(take as u64);
            }
            _ => break,
        }
    }
    let _ = file.flush().await;
    drop(file);
    if written >= len {
        return Ok(());
    }
    if fails == 0 {
        // 第一次失败才去重新优选边缘，避免每块失败都探测一遍
        invalidate_edge(&task.url).await;
    }
    Err(PieceErr::Failed {
        written,
        msg: format!("分块未完成（{written}/{len}）"),
    })
}

/// v2 收尾：校验并改名
async fn v2_finish(job: &PieceJob, prog: &Progress) -> Result<(), String> {
    let part = part_path(&job.task.path);
    let ok = match &job.task.sha1 {
        Some(expected) => {
            let p = part.clone();
            let expected = expected.clone();
            tokio::task::spawn_blocking(move || {
                sha1_of(&p)
                    .map(|a| a.eq_ignore_ascii_case(&expected))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false)
        }
        None => std::fs::metadata(&part)
            .map(|m| m.len() == job.task.size)
            .unwrap_or(false),
    };
    if !ok {
        let _ = std::fs::remove_file(&part);
        return Err("哈希校验失败".into());
    }
    rename_with_retry(&part, &job.task.path).await?;
    prog.add_done_file();
    Ok(())
}

/// 拉 JSON（带镜像兜底）
pub async fn get_json<T: serde::de::DeserializeOwned>(mirror: &Mirror, official_url: &str) -> Result<T, String> {
    let mut last = String::new();
    for url in mirror.candidates(official_url) {
        match client().get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<T>().await {
                Ok(v) => return Ok(v),
                Err(e) => last = format!("解析失败：{e}"),
            },
            Ok(resp) => last = format!("HTTP {}", resp.status()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("请求失败 {official_url}：{last}"))
}

/// 探一下远端文件大小（HEAD，拿不到就返回 0）。
/// 给「大小未知的单个大文件」用：有了总量，下载进度才不是一条 0% 的死条。
pub async fn remote_size(mirror: &Mirror, official_url: &str) -> u64 {
    for url in mirror.candidates(official_url) {
        let resp = client()
            .head(&url)
            .timeout(Duration::from_secs(12))
            .send()
            .await;
        if let Ok(resp) = resp {
            if resp.status().is_success() {
                if let Some(len) = resp.content_length() {
                    if len > 0 {
                        return len;
                    }
                }
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn part_file_keeps_extension() {
        // 不能只换成 .part，否则 a.jar 与 a.zip 会共用一个断点文件
        let p = part_path(Path::new("C:/mc/libraries/a.jar"));
        assert_eq!(p.file_name().unwrap().to_string_lossy(), "a.jar.part");
    }

    #[test]
    fn begin_batch_clears_previous_phase() {
        // 上个阶段（安装器蠕动）留下的 100% 与计数不能带进下一批下载，
        // 否则进度条会一直顶着 100%
        let p = Progress::new("运行安装器");
        p.raise_percent(100.0);
        p.add_total_file();
        p.add_done_file();
        p.add_total_bytes(1000);
        p.add_bytes(1000);

        p.begin_batch();
        assert_eq!(p.percent(), None);
        assert_eq!(p.files_total.load(Ordering::Relaxed), 0);
        assert_eq!(p.files_done.load(Ordering::Relaxed), 0);
        assert_eq!(p.bytes_total.load(Ordering::Relaxed), 0);
        assert_eq!(p.bytes_done.load(Ordering::Relaxed), 0);
        // 清干净后新阶段可以从低处重新往上走
        p.raise_percent(4.0);
        assert_eq!(p.percent(), Some(4.0));
    }

    #[test]
    fn read_timeout_grows_then_caps() {
        assert_eq!(read_timeout(0).as_secs(), 15);
        assert_eq!(read_timeout(1).as_secs(), 25);
        assert_eq!(read_timeout(2).as_secs(), 30);
        assert_eq!(read_timeout(9).as_secs(), 30);
    }

    #[test]
    fn segment_resume_start_skips_finished_bytes() {
        let start = 8 * 1024 * 1024u64;
        let want = 4 * 1024 * 1024u64;
        // 全新一段从段首开始
        assert_eq!(seg_resume_start(start, want, 0), Some(start));
        // 上次写了 1 MB，从 start + 1 MB 续
        assert_eq!(seg_resume_start(start, want, 1024 * 1024), Some(start + 1024 * 1024));
        // 已经写满（或更长）就不用再发请求
        assert_eq!(seg_resume_start(start, want, want), None);
        assert_eq!(seg_resume_start(start, want, want + 1), None);
    }

    #[test]
    fn segment_resumes_after_connection_drop() {
        // 本地假 CDN：第一次只发 64 KB 就掐断，第二次按 Range 把剩下的补齐。
        // 验证「段内续传」真的从断点接着下，而不是删掉重来。
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        const TOTAL: u64 = 512 * 1024;
        const FIRST: u64 = 64 * 1024;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for round in 0..2 {
                let Ok((mut sock, _)) = listener.accept() else { return };
                let mut buf = [0u8; 4096];
                let mut req = Vec::new();
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = sock.read(&mut buf) else { return };
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let text = String::from_utf8_lossy(&req).to_string();
                let from: u64 = text
                    .split("bytes=")
                    .nth(1)
                    .and_then(|s| s.split('-').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let end = TOTAL - 1;
                let want = end - from + 1;
                let body_len = if round == 0 { FIRST.min(want) } else { want };
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {want}\r\nContent-Range: bytes {from}-{end}/{TOTAL}\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(&vec![b'x'; body_len as usize]);
                let _ = sock.flush();
                // 第一轮故意少发，直接断开，模拟 CDN 掐连接
                drop(sock);
            }
        });

        let dir = std::env::temp_dir().join("glaze-seg-resume-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mods/test.jar");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        let mirror = Mirror::new("official", "");
        let url = format!("http://{addr}/mods/test.jar");
        let task = DlTask::new(&mirror, &url, path.clone(), None, TOTAL);
        let prog = Progress::new("测试");
        prog.begin_batch();
        prog.add_total_bytes(TOTAL);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 第一次必然失败，但已写字节要保留、计数不能退
        let r1 = rt.block_on(download_segment(&task, 0, TOTAL - 1, 0, &prog, 0));
        assert!(r1.is_err(), "首个连接被掐断，应当返回错误");
        let part = seg_part_path(&path, 0);
        let have = std::fs::metadata(&part).unwrap().len();
        assert!(have > 0 && have <= FIRST, "断点文件应保留已写字节，实际 {have}");
        assert_eq!(prog.bytes_done.load(Ordering::Relaxed), have, "已计字节不该被退回");

        // 第二次从断点续，一次补齐
        let r2 = rt.block_on(download_segment(&task, 0, TOTAL - 1, 0, &prog, 1));
        assert!(r2.is_ok(), "续传应当成功：{r2:?}");
        assert_eq!(std::fs::metadata(&part).unwrap().len(), TOTAL);
        assert_eq!(prog.bytes_done.load(Ordering::Relaxed), TOTAL);
    }

    #[test]
    fn snapshot_percent_never_goes_back() {
        // 分段下载超时会把已计字节退回去重下；派生百分比只能取峰值，
        // 否则界面上的进度条会回缩、来回蹦。
        let p = Progress::new("下载整合包文件");
        p.begin_batch();
        p.add_total_bytes(1000);
        p.add_bytes(400);
        assert_eq!(p.snapshot(0).percent, Some(40.0));
        p.discard_bytes(200);
        assert_eq!(p.snapshot(0).percent, Some(40.0), "重试不能让进度回缩");
        p.add_bytes(400);
        assert_eq!(p.snapshot(0).percent, Some(60.0));
        // 换阶段才允许归零
        p.begin_batch();
        assert_eq!(p.percent(), None);
    }

    #[test]
    fn segment_plan_skips_small_and_existing() {
        let dir = std::env::temp_dir().join("glaze-segplan-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mirror = Mirror::new("official", "");
        let f = dir.join("a.jar");
        // 小文件不分段
        assert_eq!(segment_plan(&DlTask::new(&mirror, "http://x/a.jar", f.clone(), None, 1024)), None);
        // 大文件按 SEGMENT_MIN_SIZE 一段，最多 SEGMENT_MAX 段
        let min = SEGMENT_MIN_SIZE;
        assert_eq!(
            segment_plan(&DlTask::new(&mirror, "http://x/a.jar", f.clone(), None, min * 2 + 1024)),
            Some(2)
        );
        assert_eq!(
            segment_plan(&DlTask::new(
                &mirror,
                "http://x/a.jar",
                f.clone(),
                None,
                min * (SEGMENT_MAX + 4)
            )),
            Some(SEGMENT_MAX)
        );
        // 已经有半成品就不分段（走 .part 续传）
        std::fs::write(part_path(&f), b"x").unwrap();
        assert_eq!(segment_plan(&DlTask::new(&mirror, "http://x/a.jar", f.clone(), None, min * 2)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn segmented_download_reassembles_in_order() {
        // 4 段并发下完，按序号拼回去，内容与哈希都要对
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-segmented-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("big.jar");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), true).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/big.jar"),
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            // 直接调分段实现（download_one 的 24MB 门槛不适合单测造这么大的数据）
            download_segmented(&task, &prog, 4).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "分段拼接后内容必须一致");
        assert!(!part_path(&target).exists(), "完成后 .part 要清掉");
        for i in 0..4 {
            assert!(!seg_part_path(&target, i).exists(), "分段临时文件要清掉");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn segmented_falls_back_when_server_ignores_range() {
        // 服务端不认 Range：分段必须报错并清掉自己写下的文件，交给单连接重下
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 97) as u8).collect();
        let dir = std::env::temp_dir().join("glaze-segmented-fallback");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("big.jar");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), false).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/big.jar"),
                target.clone(),
                None,
                data.len() as u64,
            );
            let prog = Progress::default();
            let err = download_segmented(&task, &prog, 4).await.unwrap_err();
            assert_eq!(err, "服务端不支持分段");
        });

        assert!(!target.exists(), "不支持分段时不能留下成品");
        for i in 0..4 {
            assert!(!seg_part_path(&target, i).exists(), "分段临时文件要清掉");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 起一个最小 HTTP 服务：认 `Range: bytes=N-` 就回 206 + 剩余部分，否则回 200 全文
    async fn spawn_range_server(data: Vec<u8>, support_range: bool) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = data.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    // "range: bytes=100-" 或 "range: bytes=100-199"
                    let (from, to) = if support_range {
                        req.lines()
                            .find_map(|l| l.trim().strip_prefix("range: bytes="))
                            .map(|v| {
                                let (a, b) = v.trim().split_once('-').unwrap_or((v.trim(), ""));
                                (
                                    a.parse::<usize>().unwrap_or(0),
                                    b.trim().parse::<usize>().unwrap_or(usize::MAX),
                                )
                            })
                            .unwrap_or((0, usize::MAX))
                    } else {
                        (0, usize::MAX)
                    };
                    let end = to.min(data.len().saturating_sub(1));
                    let head = if support_range {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                            end + 1 - from,
                            from,
                            end,
                            data.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        )
                    };
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&data[from..=end]).await;
                    let _ = sock.flush().await;
                });
            }
        });
        port
    }

    #[test]
    fn resumes_from_part_file() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-resume-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("lib.jar");
        // 模拟上次下到一半被杀掉
        let half = data.len() / 2;
        {
            let mut f = std::fs::File::create(part_path(&target)).unwrap();
            f.write_all(&data[..half]).unwrap();
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), true).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/lib.jar"),
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            download_one(&task, &prog).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "续传后内容必须完整");
        assert!(!part_path(&target).exists(), "完成后 .part 要清掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restarts_when_server_ignores_range() {
        // 有的镜像不认 Range，回 200 全文：这时必须整份重下，不能把全文追加到半截文件后面
        let data: Vec<u8> = (0..3000u32).map(|i| (i % 199) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-resume-test-200");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("lib.jar");
        {
            let mut f = std::fs::File::create(part_path(&target)).unwrap();
            f.write_all(&data[..800]).unwrap();
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), false).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/lib.jar"),
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            download_one(&task, &prog).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "不支持续传时要整份重下");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_pieces_assemble_from_range_server() {
        // 3 MB → 6 个 512 KB 块，全部由不同的 Range 请求写进同一个 .part
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-v2-pieces");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("big.jar");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), true).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/big.jar"),
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            download_all_v2(None, vec![task], &prog, 6).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "所有块拼起来必须和原文一致");
        assert!(!part_path(&target).exists(), "完成后 .part 要清掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_falls_back_when_server_ignores_range() {
        // 服务端不认 Range：该文件退回单连接整份下载，不能把全文叠到 .part 后面
        let data: Vec<u8> = (0..2_000_000u32).map(|i| (i % 199) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-v2-fallback");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("big.jar");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), false).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/big.jar"),
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            download_all_v2(None, vec![task], &prog, 4).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "兜底下载后内容必须完整");
        assert!(!part_path(&target).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_skips_files_already_complete() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i % 97) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-v2-skip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("lib.jar");
        std::fs::write(&target, &data).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                "http://127.0.0.1:1/unreachable.jar",
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            // 地址不可达也不该发请求：文件已完整就直接记账跳过
            download_all_v2(None, vec![task], &prog, 4).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_resumes_piece_after_connection_drop() {
        // 第一块的第一个请求只发一半就掐断：剩下的一半必须从 off+written 续上，
        // 不能整块重下，更不能把整批判失败
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 233) as u8).collect();
        let sha1 = {
            let mut h = Sha1::new();
            h.update(&data);
            format!("{:x}", h.finalize())
        };
        let dir = std::env::temp_dir().join("glaze-v2-piece-resume");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("big.jar");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_flaky_server(data.clone()).await;
            let mirror = Mirror::new("official", "");
            let task = DlTask::new(
                &mirror,
                &format!("http://127.0.0.1:{port}/big.jar"),
                target.clone(),
                Some(sha1),
                data.len() as u64,
            );
            let prog = Progress::default();
            download_all_v2(None, vec![task], &prog, 4).await.unwrap();
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "断流后续传必须拼出完整文件");
        assert!(!part_path(&target).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 第一次带 Range 的请求只回一半就断开，之后恢复正常
    async fn spawn_flaky_server(data: Vec<u8>) -> u16 {
        use std::sync::atomic::AtomicBool;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let first = std::sync::Arc::new(AtomicBool::new(true));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = data.clone();
                let first = first.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    let (from, to) = req
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("range: bytes="))
                        .map(|v| {
                            let (a, b) = v.trim().split_once('-').unwrap_or((v.trim(), ""));
                            (
                                a.parse::<usize>().unwrap_or(0),
                                b.trim().parse::<usize>().unwrap_or(usize::MAX),
                            )
                        })
                        .unwrap_or((0, usize::MAX));
                    let end = to.min(data.len().saturating_sub(1));
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        end + 1 - from,
                        from,
                        end,
                        data.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let slice = &data[from..=end];
                    if first.swap(false, Ordering::SeqCst) && slice.len() > 2 {
                        // 只发一半就关连接，模拟 CDN 断流
                        let _ = sock.write_all(&slice[..slice.len() / 2]).await;
                        let _ = sock.flush().await;
                        return;
                    }
                    let _ = sock.write_all(slice).await;
                    let _ = sock.flush().await;
                });
            }
        });
        port
    }

    #[test]
    fn host_of_and_edge_pick_scope() {
        let host = host_of("https://mediafilez.forgecdn.net/files/1/2/a.jar").unwrap();
        assert_eq!(host, "mediafilez.forgecdn.net");
        assert!(needs_edge_pick(&host), "forgecdn 的 CDN 要走边缘优选");
        assert_eq!(host_of("https://example.com").unwrap(), "example.com");
        assert!(!needs_edge_pick("piston-data.mojang.com"), "Mojang 直连不做优选");
        assert!(host_of("not a url").is_none());
    }

    /// 手动跑：`cargo test --release -- --ignored --nocapture manual_cdn_edge`
    ///
    /// 用来核对「系统解析给的边缘节点很慢，优选之后能到多少」，需要联网，不进常规回归。
    /// 手动跑：`cargo test --release -- --ignored --nocapture manual_engine_ab`
    ///
    /// 同一批真实 CDN 文件分别走 v1 / v2，比较总耗时。需要联网，不进常规回归。
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore]
    async fn manual_engine_ab() {
        let url = "https://mediafilez.forgecdn.net/files/5182/632/The_Undergarden-1.20.1-0.8.14.jar";
        let size = 45_084_263u64;
        let dir = std::env::temp_dir().join("glaze-ab");
        let mirror = Mirror::new("official", "");

        for engine in ["v2", "v1"] {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let tasks: Vec<DlTask> = (0..3)
                .map(|i| {
                    DlTask::new(
                        &mirror,
                        url,
                        dir.join(format!("copy{i}.jar")),
                        None,
                        size,
                    )
                })
                .collect();
            let prog = Progress::default();
            let t = Instant::now();
            let r = if engine == "v1" {
                download_all_v1(None, tasks, &prog, 64).await
            } else {
                download_all_v2(None, tasks, &prog, 24).await
            };
            let secs = t.elapsed().as_secs_f64();
            match r {
                Ok(()) => println!(
                    "{engine}: {:.2} s  {:.2} MB/s（{} 个文件）",
                    secs,
                    (size as f64 * 3.0) / 1048576.0 / secs,
                    3
                ),
                Err(e) => println!("{engine}: 失败（{secs:.2} s）{e}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn manual_cdn_edge_speed() {
        let url = "https://mediafilez.forgecdn.net/files/5182/632/The_Undergarden-1.20.1-0.8.14.jar";
        let t = Instant::now();
        let c = download_client(url).await;
        println!("边缘选择耗时 {:?}", t.elapsed());
        let resp = c.get(url).send().await.unwrap();
        assert!(resp.status().is_success());
        let mut got = 0u64;
        let mut stream = resp.bytes_stream();
        let t0 = Instant::now();
        while let Some(Ok(chunk)) = stream.next().await {
            got += chunk.len() as u64;
            if t0.elapsed() >= Duration::from_secs(10) {
                break;
            }
        }
        println!(
            "10s 单连接 {got} B（{:.0} KB/s）",
            got as f64 / 1024.0 / 10.0
        );
    }
}




