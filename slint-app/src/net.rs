use futures_util::stream::{FuturesUnordered, StreamExt};
use once_cell::sync::OnceCell;
use reqwest::Client;
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use crate::report::Emitter;

pub const BMCLAPI: &str = "https://bmclapi2.bangbang93.com";
const DOWNLOAD_WRITE_BUFFER: usize = 128 * 1024;
const BMCL_REQUEST_GAP: Duration = Duration::from_millis(100);

/// 自定义 DNS 解析：IPv4 地址排在前面，IPv6 只作后备。
///
/// 这台机器（以及不少国内网络）到 Cloudflare 的 IPv6 时通时断：有的连接能跑，
/// 有的连接一个字节都不出。hyper 默认按系统解析顺序先连 IPv6，就会卡在坏连接上
/// 等读超时（Forge 安装器早就用 `-Djava.net.preferIPv4Stack=true` 绕开了）。
struct PreferIpv4;

impl reqwest::dns::Resolve for PreferIpv4 {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let mut ordered: Vec<std::net::SocketAddr> =
                addrs.iter().copied().filter(|a| a.is_ipv4()).collect();
            ordered.extend(addrs.into_iter().filter(|a| a.is_ipv6()));
            Ok(Box::new(ordered.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn base_client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .dns_resolver(Arc::new(PreferIpv4))
        .connect_timeout(Duration::from_secs(20))
        // 下载没有总时长上限（294MB 在 200KB/s 下要 25 分钟，按总时长掐会把正常下载干掉），
        // 掐「不动」这件事交给 read_timeout 和分段里的慢速判定。
        .timeout(Duration::from_secs(1800))
        // 单次读超时由下载流按失败次数动态控制（15~30s）；底层不能先用更短超时截断。
        .read_timeout(Duration::from_secs(30))
        // PCL2 全程 HTTP/1.1；实测这条线路的 h2 会握手正常但不出数据，统一降级。
        .http1_only()
        .user_agent(crate::USER_AGENT)
        .pool_max_idle_per_host(32)
}

fn build_client(pinned: Option<(&str, IpAddr)>) -> Client {
    let mut b = base_client_builder().no_proxy();
    if let Some((host, ip)) = pinned {
        b = b.resolve(host, std::net::SocketAddr::new(ip, 443));
    }
    b.build().expect("failed to build http client")
}

/// 全局直连 HTTP client；严格绕过系统与环境变量代理。
pub fn client() -> Client {
    static C: OnceCell<Client> = OnceCell::new();
    C.get_or_init(|| build_client(None)).clone()
}

/// 代理配置（仅用于游戏下载、资源文件下载与启动器版本更新）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConfig {
    pub enabled: bool,
    /// system（自动跟随系统代理与环境变量）| custom（手动代理地址）
    pub mode: String,
    pub url: String,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "system".into(),
            url: String::new(),
        }
    }
}

impl ProxyConfig {
    pub fn from_settings(s: &crate::settings::Settings) -> Self {
        Self {
            enabled: s.proxy_enabled,
            mode: crate::settings::normalize_proxy_mode(&s.proxy_mode).into(),
            url: s.proxy_url.trim().to_string(),
        }
    }

    pub fn is_active(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if self.mode == "custom" {
            crate::settings::validate_proxy_url(&self.url).is_ok()
        } else {
            true
        }
    }
}

const SYSTEM_PROXY_CLIENT_TTL: Duration = Duration::from_secs(30);

#[derive(Default)]
struct ProxyState {
    initialized: bool,
    config: ProxyConfig,
    cached: Option<(Instant, Client)>,
}

fn proxy_state() -> &'static Mutex<ProxyState> {
    static S: OnceCell<Mutex<ProxyState>> = OnceCell::new();
    S.get_or_init(|| Mutex::new(ProxyState::default()))
}

pub(crate) fn build_proxy_client(cfg: &ProxyConfig) -> Result<Client, String> {
    let mut b = base_client_builder();
    if !cfg.is_active() {
        b = b.no_proxy();
    } else if cfg.mode == "custom" {
        let proxy = reqwest::Proxy::all(&cfg.url).map_err(|e| format!("代理配置无效：{e}"))?;
        b = b.proxy(proxy);
    }
    b.build().map_err(|e| format!("创建代理客户端失败：{e}"))
}

/// 更新全局代理配置并清空缓存的代理客户端。
pub fn set_proxy(cfg: ProxyConfig) {
    let mut state = proxy_state().lock().unwrap_or_else(|e| e.into_inner());
    state.initialized = true;
    state.config = cfg;
    state.cached = None;
}

/// 读取当前生效的代理配置；尚未初始化时从配置文件懒加载一次。
pub fn proxy_config() -> ProxyConfig {
    let mut state = proxy_state().lock().unwrap_or_else(|e| e.into_inner());
    if !state.initialized {
        state.config = ProxyConfig::from_settings(&crate::settings::Settings::load());
        state.initialized = true;
    }
    state.config.clone()
}

pub fn proxy_enabled() -> bool {
    proxy_config().is_active()
}

/// 可走代理的 HTTP client；仅用于游戏下载、资源文件下载与启动器版本更新。
pub fn proxy_client() -> Client {
    let mut state = proxy_state().lock().unwrap_or_else(|e| e.into_inner());
    if !state.initialized {
        state.config = ProxyConfig::from_settings(&crate::settings::Settings::load());
        state.initialized = true;
    }
    if !state.config.is_active() {
        return client();
    }
    let is_system = state.config.mode != "custom";
    if let Some((built_at, cached)) = &state.cached {
        if !is_system || built_at.elapsed() < SYSTEM_PROXY_CLIENT_TTL {
            return cached.clone();
        }
    }
    match build_proxy_client(&state.config) {
        Ok(c) => {
            state.cached = Some((Instant::now(), c.clone()));
            c
        }
        Err(e) => {
            crate::log_warn!("[proxy] {e}，已回退直连");
            client()
        }
    }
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
    ip: Option<IpAddr>,
    at: Instant,
}

impl EdgePick {
    fn fresh(self) -> bool {
        let ttl = if self.ip.is_some() { EDGE_TTL } else { Duration::from_secs(30) };
        self.at.elapsed() < ttl
    }
}

async fn remember_edge(host: &str, ip: Option<IpAddr>) {
    let mut cache = edge_cache().lock().await;
    if cache.len() >= 64 && !cache.contains_key(host) {
        if let Some(key) = cache.iter().min_by_key(|(_, pick)| pick.at).map(|(key, _)| key.clone()) {
            cache.remove(&key);
        }
    }
    cache.insert(host.to_owned(), EdgePick { ip, at: Instant::now() });
}

fn edge_cache() -> &'static tokio::sync::Mutex<std::collections::HashMap<String, EdgePick>> {
    static M: OnceCell<tokio::sync::Mutex<std::collections::HashMap<String, EdgePick>>> = OnceCell::new();
    M.get_or_init(|| tokio::sync::Mutex::new(std::collections::HashMap::new()))
}

fn pinned_client(host: &str, ip: IpAddr) -> Client {
    static M: OnceCell<Mutex<std::collections::HashMap<(String, IpAddr), Client>>> = OnceCell::new();
    let m = M.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = m.lock().unwrap();
    if guard.len() >= 64 && !guard.contains_key(&(host.to_string(), ip)) {
        if let Some(key) = guard.keys().next().cloned() {
            guard.remove(&key);
        }
    }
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

pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap, fallback: Duration) -> Duration {
    let Some(value) = headers.get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()) else {
        return fallback;
    };
    if let Ok(seconds) = value.parse::<u64>() {
        return Duration::from_secs(seconds.min(86400));
    }
    // HTTP-date (IMF-fixdate), seconds since Unix epoch.
    let parsed = (|| {
        let mut parts = value.split_whitespace();
        parts.next()?;
        let day: i64 = parts.next()?.parse().ok()?;
        let month_name = parts.next()?;
        let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
            .iter().position(|m| *m == month_name)? as i64 + 1;
        let year: i64 = parts.next()?.parse().ok()?;
        let mut clock = parts.next()?.split(':');
        let hour: i64 = clock.next()?.parse().ok()?;
        let minute: i64 = clock.next()?.parse().ok()?;
        let second: i64 = clock.next()?.parse().ok()?;
        if parts.next()? != "GMT" || !(1970..=9999).contains(&year)
            || !(1..=31).contains(&day) || !(0..=23).contains(&hour)
            || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
            return None;
        }
        let y = year - i64::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = month + if month > 2 { -3 } else { 9 };
        let doy = (153 * mp + 2) / 5 + day - 1;
        let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
        Some(days * 86400 + hour * 3600 + minute * 60 + second)
    })();
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    parsed.map(|seconds| Duration::from_secs((seconds as u64).saturating_sub(now).min(86400))).unwrap_or(fallback)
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
        return client();
    };
    if host.contains("bmclapi") {
        static NEXT: OnceCell<tokio::sync::Mutex<Instant>> = OnceCell::new();
        let mut next = NEXT.get_or_init(|| tokio::sync::Mutex::new(Instant::now())).lock().await;
        tokio::time::sleep_until((*next).into()).await;
        *next = Instant::now() + BMCL_REQUEST_GAP;
    }
    // 开启代理时直接走代理客户端，不做国内 DoH 边缘 IP 钉扎（否则会与代理路由冲突）。
    if proxy_enabled() {
        return proxy_client();
    }
    if !needs_edge_pick(&host) {
        return client();
    }
    if let Some(p) = edge_cache().lock().await.get(&host).copied() {
        if p.fresh() {
            return p.ip.map_or_else(client, |ip| pinned_client(&host, ip));
        }
    }
    // 只让同一域名的一次选点持有网络探测锁，不阻塞其他域名。
    type Locks = Mutex<std::collections::HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>;
    static LOCKS: OnceCell<Locks> = OnceCell::new();
    let host_lock = {
        let mut locks = LOCKS.get_or_init(Default::default).lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&host).and_then(std::sync::Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(host.clone(), Arc::downgrade(&lock));
            lock
        }
    };
    let _guard = host_lock.lock().await;
    if let Some(p) = edge_cache().lock().await.get(&host).copied() {
        if p.fresh() {
            return p.ip.map_or_else(client, |ip| pinned_client(&host, ip));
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
        remember_edge(&host, None).await;
        return client();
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
            crate::log_info!("[edge] {host} 选定 {ip}（探测 {got} B）");
            remember_edge(&host, Some(ip)).await;
            pinned_client(&host, ip)
        }
        _ => {
            crate::log_warn!("[edge] {host} 无可用候选，退回默认解析");
            remember_edge(&host, None).await;
            client()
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

    /// 加载器安装用：尊重用户在设置里选的下载源。
    ///
    /// 以前选官方时也会被强制改走 BMCLAPI，但 BMCLAPI 的下载节点是随机分配的，
    /// 撞到慢节点只有一百多 KB/s（比官方慢一个数量级）。现在官方就是官方，
    /// BMCLAPI 只作为 `DlTask::loader` 里的备用地址，官方失败时才切过去。
    pub fn loader_mirror(s: &crate::settings::Settings) -> Self {
        Self::from_settings(s)
    }

    /// 安装器 `--mirror` 要的地址；选官方源时返回空串（安装器自己走官方地址）。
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
            if let Some(rest) = url.strip_prefix(from).filter(|rest| rest.is_empty() || rest.starts_with('/')) {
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

type VerifiedFiles = std::collections::HashMap<PathBuf, (u64, SystemTime, String)>;

#[derive(Clone, Default)]
pub struct Progress {
    label: Arc<Mutex<String>>,
    // 并行安装共用一个界面，所有常驻上报任务都跟随当前可见的下载。
    report_source: Arc<Mutex<Option<Progress>>>,
    percent: Arc<Mutex<Option<f64>>>,
    /// 派生百分比（按 bytes / files 算出来的）的历史峰值；换阶段时归零。
    /// 单独存一份，否则一旦写进 `percent` 就再也不重算，百分比会永远停在第一个值。
    peak: Arc<Mutex<f64>>,
    pub files_total: Arc<AtomicU64>,
    pub files_done: Arc<AtomicU64>,
    pub bytes_total: Arc<AtomicU64>,
    pub bytes_done: Arc<AtomicU64>,
    pub network_bytes: Arc<AtomicU64>,
    pub probe_bytes: Arc<AtomicU64>,
    pub retry_bytes: Arc<AtomicU64>,
    batch_started: Arc<Mutex<Option<Instant>>>,
    first_payload_ms: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
    verified: Arc<Mutex<VerifiedFiles>>,
    verify_cache_enabled: Arc<AtomicBool>,
}

impl Progress {
    pub(crate) fn enable_verify_cache(&self) {
        self.verify_cache_enabled.store(true, Ordering::Relaxed);
    }

    pub(crate) fn disable_verify_cache(&self) {
        self.verify_cache_enabled.store(false, Ordering::Relaxed);
        self.verified.lock().unwrap().clear();
    }

    fn remember_verified(&self, task: &DlTask) {
        if !self.verify_cache_enabled.load(Ordering::Relaxed) {
            return;
        }
        let Some(digest) = task.digest_identity() else { return };
        let Ok(meta) = std::fs::metadata(&task.path) else { return };
        let Ok(modified) = meta.modified() else { return };
        let mut cache = self.verified.lock().unwrap();
        if cache.len() >= 16384 {
            cache.clear();
        }
        cache.insert(task.path.clone(), (meta.len(), modified, digest));
    }

    fn verify_cached(&self, task: &DlTask) -> bool {
        if !self.verify_cache_enabled.load(Ordering::Relaxed) {
            return task.verify_file(&task.path);
        }
        let Some(digest) = task.digest_identity() else { return false };
        let Ok(before) = std::fs::metadata(&task.path) else { return false };
        let Ok(modified) = before.modified() else { return task.verify_file(&task.path) };
        let fingerprint = (before.len(), modified, digest);
        if self.verified.lock().unwrap().get(&task.path) == Some(&fingerprint) {
            return true;
        }
        if !task.verify_file(&task.path) {
            return false;
        }
        if std::fs::metadata(&task.path).is_ok_and(|after| after.len() == before.len() && after.modified().ok() == Some(modified)) {
            let mut cache = self.verified.lock().unwrap();
            if cache.len() >= 16384 {
                cache.clear();
            }
            cache.insert(task.path.clone(), fingerprint);
        }
        true
    }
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

    pub fn add_network_bytes(&self, n: u64) {
        if n > 0 && self.first_payload_ms.load(Ordering::Relaxed) == 0 {
            if let Some(started) = *self.batch_started.lock().unwrap() {
                let ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let _ = self.first_payload_ms.compare_exchange(0, ms.max(1), Ordering::Relaxed, Ordering::Relaxed);
            }
        }
        self.network_bytes.fetch_add(n, Ordering::Relaxed);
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
        *self.batch_started.lock().unwrap() = Some(Instant::now());
        self.first_payload_ms.store(0, Ordering::Relaxed);
        self.clear_percent();
        self.files_total.store(0, Ordering::Relaxed);
        self.files_done.store(0, Ordering::Relaxed);
        self.bytes_total.store(0, Ordering::Relaxed);
        self.bytes_done.store(0, Ordering::Relaxed);
        self.network_bytes.store(0, Ordering::Relaxed);
        self.probe_bytes.store(0, Ordering::Relaxed);
        self.retry_bytes.store(0, Ordering::Relaxed);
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
                    // 字节数可能先到顶（分段重叠、最后一个文件仍在校验或换源重试）。
                    let d = if files_done < files_total { d.min(99.0) } else { d };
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

    pub(crate) fn set_report_source(&self, source: Option<&Progress>) {
        *self.report_source.lock().unwrap() = source.cloned();
    }

    /// 起一个定时上报任务，返回停止句柄
    pub fn spawn_reporter(&self, app: Option<Emitter>, event: &'static str) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let Some(app) = app else { return stop };
        let stop2 = stop.clone();
        let me = self.clone();
        let ev = event.to_string();
        tokio::spawn(async move {
            let mut last_counter = me.network_bytes.clone();
            let mut last_bytes = 0u64;
            let mut last_t = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(220)).await;
                let now = Instant::now();
                let source = me.report_source.lock().unwrap();
                let current = source.as_ref().unwrap_or(&me);
                let bytes = current.network_bytes.load(Ordering::Relaxed);
                let dt = now.duration_since(last_t).as_secs_f64().max(0.001);
                let speed = if Arc::ptr_eq(&last_counter, &current.network_bytes) {
                    (bytes.saturating_sub(last_bytes) as f64 / dt) as u64
                } else {
                    last_counter = current.network_bytes.clone();
                    0
                };
                let snapshot = current.snapshot(speed);
                drop(source);
                last_bytes = bytes;
                last_t = now;
                app.emit(&ev, snapshot);
                if stop2.load(Ordering::Relaxed) {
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
    pub sha512: Option<String>,
    pub extra_urls: Vec<String>,
    pub size: u64,
}

impl DlTask {
    pub fn new(mirror: &Mirror, official_url: &str, path: PathBuf, sha1: Option<String>, size: u64) -> Self {
        let mapped = mirror.map(official_url);
        let alt_url = if mapped != official_url { Some(official_url.to_string()) } else { None };
        Self { url: mapped, alt_url, path, sha1, sha512: None, extra_urls: Vec::new(), size }
    }

    pub(crate) fn urls(&self) -> Vec<String> {
        let mut urls = vec![self.url.clone()];
        for url in self.alt_url.iter().chain(self.extra_urls.iter()) {
            if !urls.contains(url) {
                urls.push(url.clone());
            }
        }
        urls
    }

    fn has_digest(&self) -> bool {
        self.sha1.is_some() || self.sha512.is_some()
    }

    fn digest_identity(&self) -> Option<String> {
        match (&self.sha1, &self.sha512) {
            (Some(a), Some(b)) => Some(format!("sha1:{a};sha512:{b}")),
            (Some(a), None) => Some(format!("sha1:{a}")),
            (None, Some(b)) => Some(format!("sha512:{b}")),
            _ => None,
        }
    }

    fn verify_file(&self, path: &Path) -> bool {
        if let Some(expected) = &self.sha1 {
            if !sha1_of(path).is_some_and(|actual| actual.eq_ignore_ascii_case(expected)) {
                return false;
            }
        }
        if let Some(expected) = &self.sha512 {
            let Ok(mut file) = std::fs::File::open(path) else { return false };
            let mut hash = sha2::Sha512::new();
            return std::io::copy(&mut file, &mut hash).is_ok()
                && format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected);
        }
        self.sha1.is_some()
    }

    /// 加载器下载用：主地址按用户的镜像设置，另一个地址做备用。
    ///
    /// 选官方时备用是 BMCLAPI，选镜像时备用是官方。BMCLAPI 的节点是随机分配的，
    /// 有时只有一百多 KB/s，所以官方地址任何时候都不能丢。
    pub fn loader(mirror: &Mirror, official_url: &str, path: PathBuf, sha1: Option<String>, size: u64) -> Self {
        let mut task = Self::new(mirror, official_url, path, sha1, size);
        if task.alt_url.is_none() {
            let bm = Mirror::new("bmclapi", "").map(official_url);
            if bm != task.url {
                task.alt_url = Some(bm);
            }
        }
        task
    }
}

// 同时限制清单、探测结果和无 Content-Length 的流，避免异常大小进入预分配。
const MAX_DOWNLOAD_BYTES: u64 = 16 * 1024 * 1024 * 1024;

fn check_download_size(size: u64) -> Result<(), String> {
    if size > MAX_DOWNLOAD_BYTES {
        return Err("单个下载文件超过 16 GiB 上限".into());
    }
    Ok(())
}

// 先打开并核实普通单链接文件，确认后才允许截断或续写。
fn open_part(path: &Path, create: bool, append: bool) -> std::io::Result<std::fs::File> {
    use crate::mc::install::resource_target::{is_reparse, open_regular_file_identity};
    let invalid = || std::io::Error::other("下载临时文件不是普通单链接文件");
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() || is_reparse(&m) => return Err(invalid()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::File::options();
    options.write(true).create(create).append(append);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_reparse(&meta) || open_regular_file_identity(&file)?.1 != 1 {
        return Err(invalid());
    }
    if create && !append {
        file.set_len(0)?;
    }
    Ok(file)
}

fn response_range(resp: &reqwest::Response) -> Option<(u64, u64, u64)> {
    let ranges = resp.headers().get_all(reqwest::header::CONTENT_RANGE);
    let mut values = ranges.iter();
    let range = v2::content_range(values.next()?.to_str().ok()?)?;
    values.next().is_none().then_some(range)
}

// 200 表示整份重下。206 必须从预期断点一直覆盖到文件末尾。
fn response_size(
    status: reqwest::StatusCode,
    range: Option<(u64, u64, u64)>,
    length: Option<u64>,
    offset: u64,
    expected: u64,
) -> Option<u64> {
    let total = match status {
        reqwest::StatusCode::OK => length.unwrap_or(expected),
        reqwest::StatusCode::PARTIAL_CONTENT => {
            let (start, end, total) = range?;
            if start != offset || end.checked_add(1)? != total || start > end
                || length.is_some_and(|n| n != total - start)
            {
                return None;
            }
            total
        }
        _ => return None,
    };
    (total <= MAX_DOWNLOAD_BYTES && (expected == 0 || total == expected)).then_some(total)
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
    download_one_inner(task, prog, true).await
}

/// `allow_segments = false` 时只走单连接。
///
/// v2 引擎的多连接由全局调度器负责；它退回单连接时不能再让这里偷偷开分段，
/// 否则会绕过全局连接上限，还会和 `.part` 的写入语义打架。
async fn download_one_inner(task: &DlTask, prog: &Progress, allow_segments: bool) -> Result<(), String> {
    if prog.cancelled() {
        return Err("已取消".into());
    }
    check_download_size(task.size)?;
    if let Some(parent) = task.path.parent() {
        if !parent.is_dir() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| format!("创建目录失败：{e}"))?;
        }
    }
    // 大文件先试多连接分段：CDN 单连接常被限到几百 KB/s，开几段能明显变快。
    // 只在「知道大小、还没有半截文件」时走——有 .part 时续传逻辑已经在手，别弄两套。
    if allow_segments {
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
                    crate::log_warn!("[download] 分段下载失败，改用单连接：{e}");                }
            }
        }
    }
    // 已有文件校验
    if task.path.exists() {
        if task.has_digest() {
            if (task.size == 0 || task.path.metadata().is_ok_and(|m| m.len() == task.size))
                && task.verify_file(&task.path)
            {
                prog.add_done_file();
                prog.add_bytes(task.size);
                return Ok(());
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
    // 跟踪本文件已经计入进度的长度，整份重试时退回旧数据。
    let mut counted = 0u64;
    let tmp = part_path(&task.path);
    let urls = task.urls();
    let mut missing_sources = std::collections::HashSet::new();
    for attempt in 0..4u64.max(urls.len() as u64) {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        if attempt > 0 && urls.len() > 1 && !task.has_digest() {
            // 不能证明源间内容一致时，换源必须从头获取文件。
            let _ = tokio::fs::remove_file(&tmp).await;
            prog.discard_bytes(counted);
            counted = 0;
        }
        // 上一次可能刚好写完、只差改名：直接收尾，别重下
        if let Ok(meta) = std::fs::symlink_metadata(&tmp) {
            if !meta.is_file() || crate::mc::install::resource_target::is_reparse(&meta) {
                return Err("下载临时文件类型无效".into());
            }
            let len = meta.len();
            let acceptable = len <= MAX_DOWNLOAD_BYTES && (task.size == 0 || len == task.size)
                && task.has_digest() && task.verify_file(&tmp);
            if acceptable && rename_with_retry(&tmp, &task.path).await.is_ok() {
                prog.add_bytes(len.saturating_sub(counted));
                prog.add_done_file();
                return Ok(());
            }
        }
        // 偶数次走主地址（镜像），奇数次切备用地址（官方），避免单向失效
        let target = urls[attempt as usize % urls.len()].clone();
        if missing_sources.contains(&target) {
            continue;
        }
        // 有半截文件就带 Range 接着下；比目标还大说明这份 .part 不可信，从头来
        let have = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        let resume_at = if task.has_digest() && have > 0 && have < MAX_DOWNLOAD_BYTES
            && (task.size == 0 || have < task.size)
        {
            Some(have)
        } else {
            if have > 0 {
                let _ = std::fs::remove_file(&tmp);
            }
            None
        };
        // 文件内容要按字节校验，不能让 gzip 解码改变字节流
        let mut req = download_client(&target)
            .await
            .get(&target)
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        if let Some(from) = resume_at {
            req = req.header("Range", format!("bytes={from}-"));
        }
        let resp = req.send().await;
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
                if matches!(status.as_u16(), 404 | 410) {
                    missing_sources.insert(target.clone());
                    if missing_sources.len() == urls.len() {
                        return Err(format!("下载源均不存在：{}（{last_err}）", task.path.display()));
                    }
                    continue;
                }
                let wait = if status.as_u16() == 429 {
                    retry_after(r.headers(), Duration::from_millis(1200 * (attempt + 1)))
                } else {
                    Duration::from_millis(500 * (attempt + 1))
                };
                tokio::time::sleep(wait).await;
                continue;
            }
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                continue;
            }
        };

        if target.starts_with("https://") && resp.url().scheme() != "https" {
            last_err = "下载地址发生 HTTPS 降级".into();
            continue;
        }
        let Some(total) = response_size(
            resp.status(), response_range(&resp), resp.content_length(), resume_at.unwrap_or(0), task.size,
        ) else {
            last_err = "响应区间或长度不符".into();
            continue;
        };
        if task.size == 0 && !size_patched && total > 0 {
            prog.add_total_bytes(total);
            size_patched = true;
        }
        use tokio::io::AsyncWriteExt;
        let append = resume_at.is_some() && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let file = open_part(&tmp, !append, append).map_err(|e| format!("写入失败：{e}"))?;
        let file = tokio::fs::File::from_std(file);
        let mut file = tokio::io::BufWriter::with_capacity(DOWNLOAD_WRITE_BUFFER, file);
        let retained = if append { resume_at.unwrap_or(0) } else { 0 };
        if retained >= counted {
            prog.add_bytes(retained - counted);
        } else {
            prog.discard_bytes(counted - retained);
        }
        counted = retained;
        let mut hash = (!append && task.sha1.is_some() && task.sha512.is_none()).then(Sha1::new);
        let mut hash512 = (!append && task.sha1.is_none() && task.sha512.is_some()).then(sha2::Sha512::new);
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
                    prog.add_network_bytes(bytes.len() as u64);
                    if attempt > 0 {
                        prog.retry_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    }
                    let cap = if total == 0 { MAX_DOWNLOAD_BYTES } else { total };
                    if bytes.len() as u64 > cap.saturating_sub(counted) {
                        ok = false;
                        break;
                    }
                    if file.write_all(&bytes).await.is_err() {
                        ok = false;
                        break;
                    }
                    if let Some(hash) = &mut hash {
                        hash.update(&bytes);
                    }
                    if let Some(hash) = &mut hash512 {
                        hash.update(&bytes);
                    }
                    counted += bytes.len() as u64;
                    prog.add_bytes(bytes.len() as u64);
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let flush = file.flush().await;
        drop(file);
        if let Err(e) = flush {
            let _ = tokio::fs::remove_file(&tmp).await;
            prog.discard_bytes(counted);
            counted = 0;
            last_err = format!("写入失败：{e}");
            continue;
        }
        if stalled {
            invalidate_edge(&target).await;
        }

        if !ok {
            // 有摘要的断点可以在重试时继续使用。
            if prog.cancelled() {
                return Err("已取消".into());
            }
            last_err = "下载中断或响应超过允许长度".into();
            continue;
        }
        // 知道大小就要求长度对得上，短一截说明连接被提前掐断，留着 .part 续传
        let now = tmp.metadata().map_err(|e| e.to_string())?.len();
        if now != counted || (total > 0 && now != total) || (now == 0 && !task.has_digest()) {
            last_err = format!("大小不符（{now} / {total}），已保留断点");
            continue;
        }
        // 校验
        if task.has_digest() {
            let valid = match (hash, hash512) {
                (Some(h), _) => task.sha1.as_ref().is_some_and(|expected| format!("{:x}", h.finalize()).eq_ignore_ascii_case(expected)),
                (_, Some(h)) => task.sha512.as_ref().is_some_and(|expected| format!("{:x}", h.finalize()).eq_ignore_ascii_case(expected)),
                _ => task.verify_file(&tmp),
            };
            if !valid {
                    // 内容不对，续传也没意义，整份丢弃
                    let _ = tokio::fs::remove_file(&tmp).await;
                    last_err = "哈希校验失败".into();
                    continue;
            }
        }
        prog.ensure_not_cancelled()?;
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
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header("Range", format!("bytes={from}-{end}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    // 服务器不认 Range（回 200）或范围无效：整份文件当一段处理没有意义，退回去单连接
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        let _ = tokio::fs::remove_file(&part).await;
        return Err("服务端不支持分段".into());
    }
    if (task.url.starts_with("https://") && resp.url().scheme() != "https")
        || response_range(&resp) != Some((from, end, task.size))
        || resp.content_length().is_some_and(|n| n != want - have)
    {
        return Err("分段响应区间或长度不符".into());
    }
    let file = open_part(&part, true, true).map_err(|e| format!("写入失败：{e}"))?;
    let mut file = tokio::fs::File::from_std(file);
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
                if bytes.len() as u64 > want - written {
                    return Err("分段响应超过预期长度".into());
                }
                if file.write_all(&bytes).await.is_err() {
                    let _ = file.flush().await;
                    drop(file);
                    return Err("写入失败".into());
                }
                written += bytes.len() as u64;
                prog.add_network_bytes(bytes.len() as u64);
                if attempt > 0 {
                    prog.retry_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                }
                prog.add_bytes(bytes.len() as u64);
            }
            Err(_) => {
                let _ = file.flush().await;
                drop(file);
                return Err("下载中断".into());
            }
        }
    }
    file.flush().await.map_err(|e| format!("写入分段失败：{e}"))?;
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

    // 无摘要时不能确认上次运行留下的分段属于本次请求。
    if !task.has_digest() {
        for path in &parts {
            if let Err(e) = tokio::fs::remove_file(path).await {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("清理旧分段失败：{e}"));
                }
            }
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
        let file = open_part(&tmp, true, false).map_err(|e| format!("写入失败：{e}"))?;
        let mut out = tokio::fs::File::from_std(file);
        for p in &parts {
            let mut src = tokio::fs::File::open(p)
                .await
                .map_err(|e| format!("读取分段失败：{e}"))?;
            tokio::io::copy(&mut src, &mut out)
                .await
                .map_err(|e| format!("拼接分段失败：{e}"))?;
        }
        out.flush().await.map_err(|e| format!("拼接分段失败：{e}"))?;
    }
    cleanup(&parts).await;
    if tmp.metadata().map_err(|e| e.to_string())?.len() != total {
        return Err("分段合并长度不符".into());
    }

    if task.has_digest() && !task.verify_file(&tmp) {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err("哈希校验失败".into());
    }
    prog.ensure_not_cancelled()?;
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
/// 一行 JSON，包含逻辑字节、实际下载字节及吞吐。
/// 用来对比改动前后的真实吞吐，不参与任何业务逻辑，也不记录 URL 与账号信息。
#[derive(Default)]
struct ProcessUsage {
    cpu_100ns: u64,
    read_bytes: u64,
    write_bytes: u64,
    peak_working_set: u64,
    memory_load: Option<u32>,
}

#[cfg(windows)]
fn process_usage() -> Option<ProcessUsage> {
    use windows_sys::Win32::System::{ProcessStatus::*, Threading::*};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::Foundation::FILETIME;
    unsafe {
        let process = GetCurrentProcess();
        let mut created: FILETIME = std::mem::zeroed();
        let mut exited = created;
        let mut kernel = created;
        let mut user = created;
        let mut io: IO_COUNTERS = std::mem::zeroed();
        let mut memory: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let memory_size = std::mem::size_of_val(&memory) as u32;
        memory.cb = memory_size;
        if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) == 0
            || GetProcessIoCounters(process, &mut io) == 0
            || GetProcessMemoryInfo(process, &mut memory, memory_size) == 0 {
            return None;
        }
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of_val(&status) as u32;
        let memory_load = (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.dwMemoryLoad);
        Some(ProcessUsage {
            cpu_100ns: ticks(kernel) + ticks(user),
            read_bytes: io.ReadTransferCount,
            write_bytes: io.WriteTransferCount,
            peak_working_set: memory.PeakWorkingSetSize as u64,
            memory_load,
        })
    }
}

#[cfg(not(windows))]
fn process_usage() -> Option<ProcessUsage> {
    None
}

fn bench_write(path: &str, engine: &str, files: usize, prog: &Progress, ok: bool, t0: Instant, before: Option<ProcessUsage>) {
    use std::io::Write as _;
    let secs = t0.elapsed().as_secs_f64().max(0.001);
    let bytes = prog.bytes_done.load(Ordering::Relaxed);
    let network = prog.network_bytes.load(Ordering::Relaxed);
    let mbs = network as f64 / 1048576.0 / secs;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let usage = before.zip(process_usage()).map(|(before, after)| serde_json::json!({
            "cpu_seconds": after.cpu_100ns.saturating_sub(before.cpu_100ns) as f64 / 10_000_000.0,
            "process_read_bytes": after.read_bytes.saturating_sub(before.read_bytes),
            "process_write_bytes": after.write_bytes.saturating_sub(before.write_bytes),
            "process_peak_working_set_bytes": after.peak_working_set,
            "system_memory_load_percent": after.memory_load,
        }));
        let record = serde_json::json!({
            "unix_seconds": now,
            "engine": engine,
            "files": files,
            "files_done": prog.files_done.load(Ordering::Relaxed),
            "logical_bytes": bytes,
            "network_bytes": network,
            "speed_probe_bytes": prog.probe_bytes.load(Ordering::Relaxed),
            "retry_payload_bytes": prog.retry_bytes.load(Ordering::Relaxed),
            "first_payload_ms": prog.first_payload_ms.load(Ordering::Relaxed),
            "elapsed_seconds": secs,
            "network_mib_per_second": mbs,
            "ok": ok,
            "process_usage": usage,
        });
        let _ = writeln!(f, "{record}");
    }
}

/// 下载入口：按设置选引擎（v2 全局调度 / v1 旧的按文件分段）。
pub async fn download_all(app: Option<Emitter>, tasks: Vec<DlTask>, prog: &Progress, concurrency: usize) -> Result<(), String> {
    let engine = crate::settings::Settings::load().download_engine;
    download_all_with_engine(app, tasks, prog, concurrency, &engine).await
}

/// 使用显式指定的引擎执行同一套下载流程；供健康检查等调用方固定本次策略，
/// 不重新读取当前设置。空值或未知值按默认 v2 处理，与原入口一致。
pub(crate) async fn download_all_with_engine(
    app: Option<Emitter>,
    tasks: Vec<DlTask>,
    prog: &Progress,
    concurrency: usize,
    engine: &str,
) -> Result<(), String> {
    for task in &tasks {
        check_download_size(task.size)?;
    }
    let files = tasks.len();
    let bytes: u64 = tasks.iter().map(|t| t.size).sum();
    let started = Instant::now();
    let usage = std::env::var_os("GLAZE_DL_BENCH").and_then(|_| process_usage());
    crate::log_info!(
        "下载开始：{files} 个文件，{:.1} MiB，{concurrency} 线程",
        bytes as f64 / 1048576.0
    );
    let engine = engine.trim().to_string();
    let result = if engine == "v1" {
        download_all_v1(app, tasks, prog, concurrency).await
    } else {
        download_all_v2(app, tasks, prog, concurrency).await
    };
    let secs = started.elapsed().as_secs_f64();
    if let Ok(path) = std::env::var("GLAZE_DL_BENCH") {
        bench_write(&path, &engine, files, prog, result.is_ok(), started, usage);
    }
    match &result {
        Ok(()) => crate::log_info!("下载完成：{files} 个文件，耗时 {secs:.1}s"),
        Err(e) if e.contains("取消") => {
            crate::log_warn!("下载已取消：{e}（{files} 个文件，耗时 {secs:.1}s）");
            crate::install_log::warn(&format!("下载已取消：{e}"));
        }
        Err(e) => {
            crate::log_error!("下载失败：{e}（{files} 个文件，耗时 {secs:.1}s）");
            crate::install_log::error(&format!("下载失败：{e}"));
            let detail = download_progress_line(prog);
            crate::install_log::diagnostic_with_detail("下载失败", Some(&detail));
        }
    }
    result
}

/// 当前批次的进度摘要，用于安装任务诊断块（拿不到的字段不编造）。
fn download_progress_line(prog: &Progress) -> String {
    let snap = prog.snapshot(0);
    let label = if snap.label.trim().is_empty() {
        "未知"
    } else {
        snap.label.trim()
    };
    let percent = snap
        .percent
        .map(|p| format!("{p:.1}%"))
        .unwrap_or_else(|| "未知".to_string());
    format!(
        "当前进度：阶段={label} 字节={}/{} 文件={}/{} 百分比={percent} 速度=未知",
        snap.bytes_done, snap.bytes_total, snap.files_done, snap.files_total
    )
}

/// 下载源与连接统计摘要（供安装任务诊断块使用）。
pub(crate) fn download_stats_summary() -> String {
    v2::stats_summary()
}

pub(crate) async fn download_stream<S>(
    source: S,
    count: usize,
    prog: &Progress,
    concurrency: usize,
) -> Result<Vec<(PathBuf, String)>, String>
where
    S: futures_util::Stream<Item = Result<Option<DlTask>, String>>,
{
    let started = Instant::now();
    let usage = std::env::var_os("GLAZE_DL_BENCH").and_then(|_| process_usage());
    let result = v2::run_stream(source, count, prog, concurrency).await;
    if let Ok(path) = std::env::var("GLAZE_DL_BENCH") {
        bench_write(&path, "v2-stream", count, prog, result.as_ref().is_ok_and(|failures| failures.is_empty()), started, usage);
    }
    result
}

/// 整合包缺件补全专用的 v1 下载：并发执行，每项独立返回失败，不因单项失败中断整批。
///
/// 保留取消语义与按文件并发，复用 v1 的 `download_one`（含断点续传、备用 URL、
/// 校验与无覆盖改名到暂存路径）。取消返回 `Err("已取消")`。
pub(crate) async fn download_items_v1(
    app: Option<Emitter>,
    tasks: Vec<DlTask>,
    prog: &Progress,
    concurrency: usize,
) -> Result<Vec<(PathBuf, String)>, String> {
    prog.begin_batch();
    for t in &tasks {
        check_download_size(t.size)?;
        prog.add_total_file();
        if t.size > 0 {
            prog.add_total_bytes(t.size);
        }
    }
    let stop = prog.spawn_reporter(app, "install-progress");
    let mut failures = Vec::new();
    let conc = concurrency.clamp(1, 64);
    let mut iter = tasks.into_iter();
    let mut futs = FuturesUnordered::new();
    let run = |t: DlTask, p: Progress| async move {
        let result = download_one(&t, &p).await;
        (t.path, result)
    };
    for _ in 0..conc {
        if let Some(t) = iter.next() {
            futs.push(run(t, prog.clone()));
        }
    }
    while !futs.is_empty() {
        if prog.cancelled() {
            stop.store(true, Ordering::Relaxed);
            return Err("已取消".into());
        }
        let next = tokio::select! {
            next = futs.next() => next,
            _ = async {
                while !prog.cancelled() {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            } => {
                stop.store(true, Ordering::Relaxed);
                return Err("已取消".into());
            }
        };
        let Some((path, res)) = next else { break };
        match res {
            Ok(()) => {}
            Err(e) if e == "已取消" || prog.cancelled() => {
                stop.store(true, Ordering::Relaxed);
                return Err("已取消".into());
            }
            Err(e) => failures.push((path, e)),
        }
        if prog.cancelled() {
            stop.store(true, Ordering::Relaxed);
            return Err("已取消".into());
        }
        if let Some(t) = iter.next() {
            futs.push(run(t, prog.clone()));
        }
    }
    stop.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(260)).await;
    if prog.cancelled() {
        return Err("已取消".into());
    }
    prog.raise_percent(100.0);
    Ok(failures)
}

/// v1：并发按文件算，每个大文件再切 8 段。
pub(crate) async fn download_all_v1(app: Option<Emitter>, tasks: Vec<DlTask>, prog: &Progress, concurrency: usize) -> Result<(), String> {
    // 这一批从现在开始自己算百分比，先把上一阶段的残留清干净
    prog.begin_batch();
    for t in &tasks {
        check_download_size(t.size)?;
        prog.add_total_file();
        // 大小未知的任务（profile json 里没给 size）不计入字节总量，否则百分比会飙到几千万
        if t.size > 0 {
            prog.add_total_bytes(t.size);
        }
    }
    let stop = prog.spawn_reporter(app.clone(), "install-progress");
    let mut futs = FuturesUnordered::new();
    let mut iter = tasks.into_iter();
    let conc = concurrency.clamp(1, 64);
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

mod health;
mod v2;

/// v2：PCL 风格的全局调度器（持久分段连接 + 动态拆分 + 下载源禁用）。
///
/// 具体实现在 `net/v2.rs`：连接数按实际吞吐动态增长，单条连接持续下完一整段，
/// 不再为每个 1 MiB 发一次 Range 请求；服务端不支持 Range 时先停掉该文件的
/// 所有分段，再独占退回单连接，避免多个写入者同时改同一个 `.part`。
async fn download_all_v2(
    app: Option<Emitter>,
    tasks: Vec<DlTask>,
    prog: &Progress,
    concurrency: usize,
) -> Result<(), String> {
    v2::run(app, tasks, prog, concurrency).await
}

pub(crate) const MAX_METADATA_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn read_metadata_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut text = String::new();
    file.take(MAX_METADATA_BYTES as u64 + 1).read_to_string(&mut text)?;
    if text.len() > MAX_METADATA_BYTES {
        return Err(std::io::Error::other("元数据超过大小上限"));
    }
    Ok(text)
}

pub(crate) async fn bounded_body(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if resp.status() != reqwest::StatusCode::OK {
        return Err(format!("HTTP {}", resp.status()));
    }
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err("响应超过大小上限".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if chunk.len() > limit - bytes.len() {
            return Err("响应超过大小上限".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) fn check_metadata(bytes: &[u8], size: Option<u64>, sha1: Option<&str>) -> Result<(), String> {
    if bytes.len() > MAX_METADATA_BYTES || size.is_some_and(|n| n != bytes.len() as u64) {
        return Err("清单长度不符或超过上限".into());
    }
    if let Some(expected) = sha1 {
        if !format!("{:x}", Sha1::digest(bytes)).eq_ignore_ascii_case(expected) {
            return Err("清单 SHA-1 校验失败".into());
        }
    }
    Ok(())
}

/// 对每个候选源的原始字节做校验，再解析 JSON。校验失败时仍可回退官方源。
pub(crate) async fn get_checked_json<T: serde::de::DeserializeOwned>(
    mirror: &Mirror,
    official_url: &str,
    size: Option<u64>,
    sha1: Option<&str>,
) -> Result<(T, Vec<u8>), String> {
    let limit = size.unwrap_or(MAX_METADATA_BYTES as u64);
    if limit > MAX_METADATA_BYTES as u64 {
        return Err("清单超过大小上限".into());
    }
    let mut last = String::new();
    for url in mirror.candidates(official_url) {
        let result = async {
            let resp = proxy_client().get(&url).timeout(Duration::from_secs(60))
                .send().await.map_err(|e| e.to_string())?;
            if url.starts_with("https://") && resp.url().scheme() != "https" {
                return Err("清单地址发生 HTTPS 降级".to_string());
            }
            let bytes = bounded_body(resp, limit as usize).await?;
            check_metadata(&bytes, size, sha1)?;
            let value = serde_json::from_slice(&bytes).map_err(|e| format!("解析失败：{e}"))?;
            Ok::<_, String>((value, bytes))
        }.await;
        match result {
            Ok(pair) => return Ok(pair),
            Err(e) => last = e,
        }
    }
    Err(format!("请求失败 {official_url}：{last}"))
}

pub async fn get_json<T: serde::de::DeserializeOwned>(mirror: &Mirror, official_url: &str) -> Result<T, String> {
    get_checked_json(mirror, official_url, None, None).await.map(|(value, _)| value)
}

/// 安装器摘要只取自官方 Maven。明确不存在和请求/格式失败必须分开处理。
pub async fn maven_sha1(official_url: &str) -> Result<Option<String>, String> {
    let resp = proxy_client().get(format!("{official_url}.sha1"))
        .timeout(Duration::from_secs(20)).send().await
        .map_err(|e| format!("读取安装器校验文件失败：{e}"))?;
    if resp.url().scheme() != "https" {
        return Err("安装器校验文件需要 HTTPS".into());
    }
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let bytes = bounded_body(resp, 4096).await?;
    let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    parse_sha1_sidecar(text).map(Some).ok_or_else(|| "安装器校验文件格式无效".into())
}

/// `.sha1` 边车文件的内容是 40 位十六进制摘要，可能带文件名后缀。不合法就返回 None。
fn parse_sha1_sidecar(text: &str) -> Option<String> {
    let digest = text.split_whitespace().next().unwrap_or_default();
    let digest = digest.trim().to_ascii_lowercase();
    (digest.len() == 40 && digest.chars().all(|c| c.is_ascii_hexdigit())).then_some(digest)
}

/// 解析 `Content-Range: bytes 0-0/7928442` 里的文件总大小。
fn content_range_total(value: &str) -> Option<u64> {
    let (start, end, total) = v2::content_range(value)?;
    (start == 0 && end == 0 && total <= MAX_DOWNLOAD_BYTES).then_some(total)
}

/// 探一个地址的文件大小：`GET` + `Range: bytes=0-0`。
///
/// 不用 HEAD：reqwest 对 HEAD 的 `content_length()` 给的是 0，而且 BMCLAPI 这类
/// 302 的源跟完跳转后 HEAD 也拿不到大小（之前 installer jar 一直显示 0.0 MiB）。
/// 206 读 `Content-Range` 的总量；服务端不认 Range 回 200 时退回 `Content-Length`，
/// 响应体不读直接丢掉。
async fn probe_size_one(url: &str) -> u64 {
    let Ok(resp) = proxy_client()
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header("Range", "bytes=0-0")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return 0;
    };
    let status = resp.status();
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        return resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(content_range_total)
            .unwrap_or(0);
    }
    if status == reqwest::StatusCode::OK {
        return resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(0);
    }
    0
}

/// 并发探多个地址，谁先报出大小就用谁；全拿不到返回 0。
pub async fn probe_size(urls: &[String]) -> u64 {
    let mut futs = FuturesUnordered::new();
    for url in urls {
        futs.push(async move { probe_size_one(url).await });
    }
    while let Some(n) = futs.next().await {
        if n > 0 {
            return n;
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
    fn both_declared_digests_are_required() {
        let dir = crate::util::temp_test_dir("download-digests");
        let path = dir.join("file");
        std::fs::write(&path, b"data").unwrap();
        let mut task = DlTask::new(&Mirror::new("official", ""), "", path.clone(), sha1_of(&path), 4);
        task.sha512 = Some(format!("{:x}", sha2::Sha512::digest(b"data")));
        assert!(task.verify_file(&path));
        let identity = task.digest_identity();
        task.sha512 = Some(format!("{:x}", sha2::Sha512::digest(b"next")));
        assert_ne!(identity, task.digest_identity());
        assert!(!task.verify_file(&path));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn response_bounds_match_resume_and_whole_file() {
        const OK: reqwest::StatusCode = reqwest::StatusCode::OK;
        const PART: reqwest::StatusCode = reqwest::StatusCode::PARTIAL_CONTENT;
        let tail = Some((4, 9, 10));
        assert_eq!(response_size(PART, tail, Some(6), 4, 10), Some(10));
        assert_eq!(response_size(PART, tail, None, 4, 0), Some(10));
        assert_eq!(response_size(PART, tail, None, 3, 10), None);
        assert_eq!(response_size(PART, tail, Some(5), 4, 10), None);
        assert_eq!(response_size(PART, tail, None, 4, 11), None);
        assert_eq!(response_size(PART, None, None, 0, 10), None);
        assert_eq!(response_size(OK, None, Some(10), 4, 10), Some(10));
        assert_eq!(response_size(OK, None, Some(MAX_DOWNLOAD_BYTES + 1), 0, 0), None);
        assert!(check_download_size(MAX_DOWNLOAD_BYTES).is_ok());
    }

    #[test]
    fn part_file_checks_links_before_truncation() {
        let dir = crate::util::temp_test_dir("download-part");
        let file = dir.join("data");
        let part = part_path(&file);
        std::fs::write(&file, b"keep").unwrap();
        std::fs::hard_link(&file, &part).unwrap();
        assert!(open_part(&part, true, false).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_checks_original_bytes_and_declared_size() {
        let data = b"{}\n";
        let hash = format!("{:X}", Sha1::digest(data));
        assert!(check_metadata(data, Some(3), Some(&hash)).is_ok());
        assert!(check_metadata(b"{}", None, Some(&hash)).is_err());
        assert!(check_metadata(data, Some(2), None).is_err());
        assert!(check_metadata(data, None, Some("")).is_err());
    }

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

    #[tokio::test]
    async fn reporter_follows_pending_installer_after_vanilla_completes() {
        let main = Progress::new("下载游戏文件");
        let installer = Progress::new("下载 Forge 安装器");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let emitter = Emitter::new(move |_, value| { let _ = tx.send(value); });
        let _report = main.keep_reporting(Some(emitter), "install-progress");
        main.raise_percent(100.0);
        installer.add_total_file();
        installer.add_total_bytes(1000);
        installer.add_bytes(400);
        installer.add_network_bytes(400);
        main.set_report_source(Some(&installer));
        let waiting = rx.recv().await.unwrap();
        assert_eq!(waiting["label"], "下载 Forge 安装器");
        assert_eq!(waiting["percent"], 40.0);
        assert_eq!(waiting["bytes_done"], 400);
        assert_eq!(waiting["speed"], 0);
        installer.add_bytes(600);
        assert_eq!(installer.snapshot(0).percent, Some(99.0));
        installer.add_done_file();
        assert_eq!(installer.snapshot(0).percent, Some(100.0));
        main.begin_batch();
        main.set_report_source(None);
        main.set_label("准备 Java");
        let next = rx.recv().await.unwrap();
        assert_eq!(next["label"], "准备 Java");
        assert!(next["percent"].is_null());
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
        // 3 MB → 3 个 1 MiB 块，全部由不同的 Range 请求写进同一个 .part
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
            assert_eq!(prog.network_bytes.load(Ordering::Relaxed), 0);
        });

        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_downloads_prepared_unknown_task_and_deduplicates_paths() {
        let data = vec![42u8; 4096];
        let dir = crate::util::temp_test_dir("v2-prepared");
        let known = dir.join("known.jar");
        let unknown = dir.join("unknown.jar");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), true).await;
            let mirror = Mirror::new("official", "");
            let url = format!("http://127.0.0.1:{port}/file");
            let known_task = DlTask::new(&mirror, &url, known.clone(), None, data.len() as u64);
            let unknown_task = DlTask::new(&mirror, &url, unknown.clone(), None, 0);
            let progress = Progress::default();
            download_all_v2(None, vec![known_task.clone(), known_task, unknown_task], &progress, 4)
                .await
                .unwrap();
        });
        assert_eq!(std::fs::read(&known).unwrap(), data);
        assert_eq!(std::fs::read(&unknown).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streamed_tasks_download_before_metadata_finishes() {
        let data = vec![7u8; 4096];
        let dir = crate::util::temp_test_dir("v2-stream");
        let first = dir.join("first.jar");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), true).await;
            let source = futures_util::stream::iter(0..2).then(|i| {
                let first = first.clone();
                async move {
                    if i == 0 {
                        let mirror = Mirror::new("official", "");
                        Ok(Some(DlTask::new(&mirror, &format!("http://127.0.0.1:{port}/file"),
                            first, None, 4096)))
                    } else {
                        tokio::time::timeout(Duration::from_secs(3), async {
                            while !first.exists() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }).await.map_err(|_| "首个文件没有开始下载".to_string())?;
                        Ok(None)
                    }
                }
            });
            let progress = Progress::default();
            download_stream(source, 2, &progress, 2).await.unwrap();
            assert_eq!(progress.files_done.load(Ordering::Relaxed), 2);
        });
        assert_eq!(std::fs::read(first).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha512_only_task_uses_backup_url() {
        let data = vec![23u8; 4096];
        let dir = crate::util::temp_test_dir("v2-sha512");
        let target = dir.join("file.jar");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let port = spawn_range_server(data.clone(), true).await;
            let bad_port = spawn_range_server(vec![0u8; data.len()], true).await;
            let mirror = Mirror::new("official", "");
            let mut task = DlTask::new(&mirror, &format!("http://127.0.0.1:{bad_port}/invalid"),
                target.clone(), None, data.len() as u64);
            task.sha512 = Some(format!("{:x}", sha2::Sha512::digest(&data)));
            task.extra_urls.push(format!("http://127.0.0.1:{port}/file"));
            download_all_v2(None, vec![task], &Progress::default(), 2).await.unwrap();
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

    #[tokio::test]
    async fn v2_restarts_unhashed_download_on_backup_after_interruption() {
        let data = vec![73u8; 512 * 1024];
        let dir = crate::util::temp_test_dir("installer-fallback");
        let target = dir.join("installer.jar");
        let primary = spawn_flaky_server(vec![11u8; data.len()]).await;
        let backup = spawn_range_server(data.clone(), true).await;
        let mut task = DlTask::new(
            &Mirror::new("official", ""),
            &format!("http://127.0.0.1:{primary}/installer.jar"),
            target.clone(), None, data.len() as u64,
        );
        // 避开测速请求，保证主源的第一次断流发生在实际传输中。
        task.extra_urls.push(format!("http://127.0.0.1:{backup}/installer.jar"));
        let prog = Progress::default();
        download_all_v2(None, vec![task], &prog, 2).await.unwrap();
        assert!(std::fs::read(&target).unwrap() == data, "换源不能保留主源的半截内容");
        let snapshot = prog.snapshot(0);
        assert_eq!(snapshot.bytes_done, data.len() as u64);
        assert_eq!(snapshot.files_done, 1);
        assert_eq!(snapshot.percent, Some(100.0));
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
    fn sha1_sidecar_parses_only_valid_digests() {
        let valid = "89919ac6914a29f39cce7b8ee3c9dbae50aa929b";
        assert_eq!(parse_sha1_sidecar(valid), Some(valid.to_string()));
        assert_eq!(
            parse_sha1_sidecar(&format!("{valid}  forge-26.2-65.1.9-installer.jar\n")),
            Some(valid.to_string())
        );
        assert_eq!(parse_sha1_sidecar("89919ac6914a29f39cce7b8ee3c9dbae50aa929"), None);
        assert_eq!(parse_sha1_sidecar(&format!("{valid}0")), None);
        assert_eq!(parse_sha1_sidecar("zzzz"), None);
        assert_eq!(parse_sha1_sidecar("<html>404</html>"), None);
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

    #[test]
    fn content_range_total_reads_total_size() {
        assert_eq!(content_range_total("bytes 0-0/7928442"), Some(7928442));
        assert_eq!(content_range_total(" bytes 0-0/1 "), Some(1));
        // 空文件 / 未知总量都不能当成有效大小
        assert_eq!(content_range_total("bytes */0"), None);
        assert_eq!(content_range_total("bytes 0-0/*"), None);
        assert_eq!(content_range_total("items 0-0/5"), None);
    }

    #[test]
    fn loader_task_keeps_official_and_bmclapi_as_fallback() {
        let official = "https://maven.minecraftforge.net/net/minecraftforge/forge/26.4-67.0.6/forge-26.4-67.0.6-installer.jar";
        let bmclapi = format!("{BMCLAPI}/maven/net/minecraftforge/forge/26.4-67.0.6/forge-26.4-67.0.6-installer.jar");
        let path = std::path::PathBuf::from("installer.jar");

        // 用户选官方源：主地址就是官方，BMCLAPI 只作备用，绝不强行改主地址
        let m = Mirror::new("official", "");
        let t = DlTask::loader(&m, official, path.clone(), None, 0);
        assert_eq!(t.url, official);
        assert_eq!(t.alt_url.as_deref(), Some(bmclapi.as_str()));

        // 用户选 BMCLAPI：主地址是镜像，官方地址仍然是备用
        let m = Mirror::new("bmclapi", "");
        let t = DlTask::loader(&m, official, path, None, 0);
        assert_eq!(t.url, bmclapi);
        assert_eq!(t.alt_url.as_deref(), Some(official));
    }

    #[test]
    fn loader_mirror_follows_user_setting() {
        let mut s = crate::settings::Settings::default();
        assert_eq!(s.mirror, "official");
        assert_eq!(Mirror::loader_mirror_arg(&s), "", "官方源不该再给安装器塞 --mirror");
        s.mirror = "bmclapi".into();
        assert_eq!(
            Mirror::loader_mirror_arg(&s),
            format!("{BMCLAPI}/maven"),
            "用户选 BMCLAPI 时安装器仍拿镜像参数"
        );
    }

    /// 可重复的本地冷 / 热下载基准，要求每次指定一个空的测试根目录。
    #[test]
    #[ignore]
    fn local_download_benchmark() {
        let root = PathBuf::from(std::env::var("GLAZE_BENCH_CASE_ROOT")
            .expect("请将 GLAZE_BENCH_CASE_ROOT 指向 Temp/ 内的新目录"));
        let data = vec![42u8; 4096];
        let large = vec![17u8; 8 * 1024 * 1024];
        let hash = format!("{:x}", Sha1::digest(&data));
        let large_hash = format!("{:x}", Sha1::digest(&large));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4).enable_all().build().unwrap();
        rt.block_on(async {
            let small_port = spawn_range_server(data.clone(), true).await;
            let large_port = spawn_range_server(large.clone(), true).await;
            let small_url = format!("http://127.0.0.1:{small_port}/asset");
            let large_url = format!("http://127.0.0.1:{large_port}/jar");
            let mirror = Mirror::new("official", "");
            for round in 0..5 {
                let dir = root.join(format!("round-{round}"));
                assert!(!dir.exists(), "冷缓存测试目录必须不存在");
                let mut tasks = Vec::new();
                for i in 0..2000 {
                    tasks.push(DlTask::new(&mirror, &small_url, dir.join(format!("assets/{i}.obj")),
                        Some(hash.clone()), data.len() as u64));
                }
                tasks.push(DlTask::new(&mirror, &large_url, dir.join("client.jar"),
                    Some(large_hash.clone()), large.len() as u64));
                let started = Instant::now();
                let cold_progress = Progress::default();
                let usage = process_usage();
                download_all_v2(None, tasks.clone(), &cold_progress, 32).await.unwrap();
                let cold = started.elapsed().as_secs_f64();
                if let Ok(path) = std::env::var("GLAZE_DL_BENCH") {
                    bench_write(&path, "v2-local-cold", tasks.len(), &cold_progress, true, started, usage);
                }
                let started = Instant::now();
                let warm_progress = Progress::default();
                let usage = process_usage();
                let count = tasks.len();
                download_all_v2(None, tasks, &warm_progress, 32).await.unwrap();
                let warm = started.elapsed().as_secs_f64();
                if let Ok(path) = std::env::var("GLAZE_DL_BENCH") {
                    bench_write(&path, "v2-local-warm", count, &warm_progress, true, started, usage);
                }
                println!("BENCH,{round},{cold:.6},{warm:.6}");
            }
        });
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_date() {
        let mut headers = reqwest::header::HeaderMap::new();
        let fallback = Duration::from_secs(9);
        headers.insert(reqwest::header::RETRY_AFTER, "15".parse().unwrap());
        assert_eq!(retry_after(&headers, fallback), Duration::from_secs(15));
        headers.insert(reqwest::header::RETRY_AFTER, "Thu, 01 Jan 1970 00:00:01 GMT".parse().unwrap());
        assert_eq!(retry_after(&headers, fallback), Duration::ZERO);
        headers.insert(reqwest::header::RETRY_AFTER, "invalid".parse().unwrap());
        assert_eq!(retry_after(&headers, fallback), fallback);
    }

    #[test]
    fn scoped_verification_cache_invalidates_replaced_file() {
        let dir = crate::util::temp_test_dir("verified-cache");
        let path = dir.join("asset");
        std::fs::write(&path, b"valid").unwrap();
        let task = DlTask::new(&Mirror::new("official", ""), "https://example.invalid/asset",
            path.clone(), Some(format!("{:x}", Sha1::digest(b"valid"))), 5);
        let progress = Progress::default();
        progress.enable_verify_cache();
        assert!(progress.verify_cached(&task));
        std::fs::write(&path, b"changed").unwrap();
        assert!(!progress.verify_cached(&task));
    }

    #[tokio::test]
    async fn missing_source_is_not_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = crate::util::temp_test_dir("download-not-found");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/missing", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicU64::new(0));
        let count = requests.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::Relaxed);
                let mut buf = [0; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        for (name, size) in [("small", 1024), ("large", 1024 * 1024)] {
            let task = DlTask::new(&Mirror::new("official", ""), &url, dir.join(name), None, size);
            assert!(download_all_v2(None, vec![task], &Progress::default(), 1).await.is_err());
        }
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        let data = vec![7u8; 1024];
        let valid_port = spawn_range_server(data.clone(), true).await;
        let valid = dir.join("valid");
        let source = futures_util::stream::iter([
            Ok(Some(DlTask::new(&Mirror::new("official", ""), &url, dir.join("stream-missing"), None, 1024))),
            Ok(Some(DlTask::new(&Mirror::new("official", ""), &format!("http://127.0.0.1:{valid_port}/file"),
                valid.clone(), Some(format!("{:x}", Sha1::digest(&data))), data.len() as u64))),
        ]);
        let failures = download_stream(source, 2, &Progress::default(), 2).await.unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, dir.join("stream-missing"));
        assert_eq!(std::fs::read(valid).unwrap(), data);
        server.abort();
    }

    /// 实际网络业务回归。每个引擎使用独立的 Temp 根目录，绝不加载用户实例配置。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn real_download_workload() {
        use crate::{curseforge, mc, modrinth, paths, settings::Settings};
        let root = PathBuf::from(std::env::var("GLAZE_ROOT").expect("请指定独立的 Temp 测试根目录"));
        let temp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Temp").canonicalize().unwrap();
        std::fs::create_dir_all(&root).unwrap();
        assert!(root.canonicalize().unwrap().starts_with(temp));
        let resume = std::env::var("GLAZE_REAL_RESUME").as_deref() == Ok("1");
        assert!(resume || !root.join("config.json").exists(), "必须使用新的测试根目录");
        paths::init();
        let cfg = Settings {
            mirror: "official".into(),
            download_engine: std::env::var("GLAZE_REAL_ENGINE").unwrap_or_else(|_| "v2".into()),
            download_threads: 32,
            java_path: std::env::var("GLAZE_REAL_JAVA").unwrap_or_default(),
            ..Settings::default()
        };
        assert!(matches!(cfg.download_engine.as_str(), "v1" | "v2"));
        if resume {
            assert_eq!(Settings::load().download_engine, cfg.download_engine, "续测引擎必须与原测试一致");
        } else {
            cfg.save().unwrap();
        }
        let mc = "1.21.1";
        let mirror = Mirror::new("official", "");
        let app = Emitter::new(|_, _| {});
        let scenario = std::env::var("GLAZE_REAL_CASE").unwrap_or_else(|_| "all".into());
        let mut errors = Vec::new();
        let mut report = |name: &str, started: Instant, result: Result<(), String>| {
            println!("REAL,{},{name},{:.3},{}", cfg.download_engine, started.elapsed().as_secs_f64(),
                result.as_ref().map(|_| "ok").unwrap_or("failed"));
            if let Err(error) = result {
                println!("{name}: {error}");
                errors.push(name.to_owned());
            }
        };
        if matches!(scenario.as_str(), "all" | "vanilla" | "loaders" | "packs" | "curseforge") {
            let base_ok = if resume {
                mc::install::missing_files(mc) == 0
            } else {
                let start = Instant::now();
                let result = mc::install::install(None, &cfg, mc, mc, &Progress::default()).await;
                let ok = result.is_ok();
                report("vanilla-cold", start, result);
                ok
            };
            if base_ok {
                if !resume {
                    let start = Instant::now();
                    report("vanilla-warm", start, mc::install::install(None, &cfg, mc, mc, &Progress::default()).await);
                }
                if matches!(scenario.as_str(), "all" | "loaders") {
                    let skipped = std::env::var("GLAZE_REAL_SKIP_LOADERS").unwrap_or_default();
                    for kind in [mc::loader::Kind::Fabric, mc::loader::Kind::Quilt, mc::loader::Kind::Forge, mc::loader::Kind::NeoForge] {
                        if resume && skipped.split(',').any(|name| name.trim() == kind.name()) {
                            continue;
                        }
                        let start = Instant::now();
                        let name = format!("test-{}", kind.name());
                        if resume && paths::versions_dir().join(&name).exists()
                            && mc::install::missing_files(&name) == 0 {
                            continue;
                        }
                        let result = mc::loader::install(None, &cfg, kind, mc, "latest", &name, &Progress::default()).await.map(|_| ());
                        report(kind.name(), start, result);
                    }
                }
            }
        }
        for (slug, cat) in [("sodium", 0), ("fabulously-optimized", 1)] {
            if !(scenario == "all" || scenario == "curseforge" || (cat == 0 && scenario == "resources") || (cat == 1 && scenario == "packs")) {
                continue;
            }
            if scenario != "curseforge" {
            let start = Instant::now();
            let result = async {
                let file = modrinth::pick_file("Glaze/1.2.0", slug, mc, "fabric", cat).await?;
                let target = root.join(format!("mr-{slug}")).with_extension(if cat == 1 { "mrpack" } else { "jar" });
                let mut task = DlTask::new(&mirror, &file.url, target.clone(),
                    file.hashes.get("sha1").cloned(), file.size);
                task.sha512 = file.hashes.get("sha512").cloned();
                println!("Modrinth {slug}: {} bytes, digest {:?}", task.size, task.digest_identity());
                download_all(None, vec![task], &Progress::default(), 32).await?;
                if cat == 1 {
                    let pack = mc::modpack::import(&app, &cfg, &target, "mr-pack", &Progress::default()).await?;
                    println!("Modrinth pack: {}/{}", pack.files_ok, pack.files_total);
                    if !pack.files_missing.is_empty() {
                        return Err(format!("整合包有 {} 项未完成", pack.files_missing.len()));
                    }
                }
                Ok(())
            }.await;
            report(&format!("modrinth-{slug}"), start, result);
            }
            let start = Instant::now();
            let result = async {
                let query = curseforge::Query { cat, text: slug.replace('-', " "), mc: mc.into(),
                    loader: "fabric".into(), ..Default::default() };
                let projects = curseforge::search(&query, 20).await?;
                let project = projects.iter().find(|item| item.slug == slug).ok_or_else(|| format!("未找到 CurseForge 项目 {slug}"))?;
                let file = curseforge::files(&project.project_id, mc, "fabric", cat).await?
                    .into_iter().find(|file| file.download_url.as_ref().is_some_and(|url| !url.is_empty()))
                    .ok_or_else(|| "没有允许第三方下载的文件".to_string())?;
                let project_id: u64 = project.project_id.parse().map_err(|_| "项目 ID 无效".to_string())?;
                match curseforge::batch_file_meta(&[(project_id, file.id)]).await {
                    Ok(items) => println!("CurseForge 批量接口返回 {} 项", items.len()),
                    Err(e) => println!("CurseForge 批量接口测试失败：{e}"),
                }
                let target = root.join(format!("cf-{slug}")).with_extension(if cat == 1 { "zip" } else { "jar" });
                let digest = file.sha1();
                let task = DlTask::new(&mirror, file.download_url.as_deref().unwrap(), target.clone(),
                    (!digest.is_empty()).then_some(digest), file.file_length);
                println!("CurseForge {slug}: {} bytes, digest {:?}", task.size, task.digest_identity());
                download_all(None, vec![task], &Progress::default(), 32).await?;
                if cat == 1 {
                    let pack = mc::modpack::import(&app, &cfg, &target, "cf-pack", &Progress::default()).await?;
                    println!("CurseForge pack: {}/{}", pack.files_ok, pack.files_total);
                    if !pack.files_missing.is_empty() {
                        return Err(format!("整合包有 {} 项未完成", pack.files_missing.len()));
                    }
                }
                Ok(())
            }.await;
            report(&format!("curseforge-{slug}"), start, result);
        }
        assert!(errors.is_empty(), "真实业务失败：{errors:?}");
    }

    #[test]
    fn proxy_config_active_state() {
        let off = ProxyConfig { enabled: false, mode: "system".into(), url: String::new() };
        assert!(!off.is_active());

        let sys = ProxyConfig { enabled: true, mode: "system".into(), url: String::new() };
        assert!(sys.is_active());

        let custom_ok = ProxyConfig {
            enabled: true,
            mode: "custom".into(),
            url: "http://127.0.0.1:7890".into(),
        };
        assert!(custom_ok.is_active());

        let custom_empty = ProxyConfig { enabled: true, mode: "custom".into(), url: String::new() };
        assert!(!custom_empty.is_active());

        let custom_bad = ProxyConfig {
            enabled: true,
            mode: "custom".into(),
            url: "socks5://127.0.0.1".into(),
        };
        assert!(!custom_bad.is_active());
    }

    #[tokio::test]
    async fn custom_proxy_client_routes_through_http_proxy_and_direct_does_not() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = "proxied-ok";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            req
        });

        let cfg = ProxyConfig {
            enabled: true,
            mode: "custom".into(),
            url: format!("http://{addr}"),
        };
        let proxied = build_proxy_client(&cfg).unwrap();
        let resp = proxied
            .get("http://example.invalid/glaze-proxy-test")
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "proxied-ok");
        let req_line = server.await.unwrap();
        assert!(
            req_line.starts_with("GET http://example.invalid/glaze-proxy-test "),
            "unexpected proxy request: {req_line}"
        );

        let direct = build_client(None);
        assert!(
            direct
                .get("http://example.invalid/glaze-proxy-test")
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_err()
        );
    }
}




