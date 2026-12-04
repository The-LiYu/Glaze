use futures_util::stream::{FuturesUnordered, StreamExt};
use once_cell::sync::OnceCell;
use reqwest::Client;
use serde::Serialize;
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use crate::report::Emitter;

pub const BMCLAPI: &str = "https://bmclapi2.bangbang93.com";

pub fn client() -> &'static Client {
    static C: OnceCell<Client> = OnceCell::new();
    C.get_or_init(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(300))
            .user_agent(crate::USER_AGENT)
            .pool_max_idle_per_host(32)
            .build()
            .expect("failed to build http client")
    })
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

    /// 换阶段时把显式百分比清掉，让新阶段自己从低处重新走。
    /// `raise_percent` 只许往上，不先清的话上个阶段留下的 100% 会一直顶着。
    pub fn clear_percent(&self) {
        if let Ok(mut p) = self.percent.lock() {
            *p = None;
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
        ProgressPayload {
            label: self.label.lock().map(|l| l.clone()).unwrap_or_default(),
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            speed,
            percent: self.percent(),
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

async fn download_one(task: &DlTask, prog: &Progress) -> Result<(), String> {
    if prog.cancelled() {
        return Err("已取消".into());
    }
    if let Some(parent) = task.path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| format!("创建目录失败：{e}"))?;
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
        let mut req = client().get(&target);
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
        while let Some(chunk) = stream.next().await {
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

/// 并发下载一组文件
pub async fn download_all(app: Option<Emitter>, tasks: Vec<DlTask>, prog: &Progress, concurrency: usize) -> Result<(), String> {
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
                    let from = if support_range {
                        req.lines()
                            .find_map(|l| {
                                l.trim()
                                    .strip_prefix("range: bytes=")
                                    .map(|v| v.trim_end_matches('-').parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    let head = if from > 0 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                            data.len() - from,
                            from,
                            data.len() - 1,
                            data.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        )
                    };
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&data[from..]).await;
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
}




