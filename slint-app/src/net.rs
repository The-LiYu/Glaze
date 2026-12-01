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
            .user_agent("PCLX-R/0.1 (personal launcher)")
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

    fn base(&self) -> Option<String> {
        match self.kind.as_str() {
            "bmclapi" => Some(BMCLAPI.to_string()),
            "custom" if !self.custom.is_empty() => Some(self.custom.clone()),
            _ => None,
        }
    }

    /// 官方地址 -> 镜像地址
    pub fn map(&self, url: &str) -> String {
        let Some(base) = self.base() else { return url.to_string() };
        let table: [(&str, String); 14] = [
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
    finished: Arc<AtomicBool>,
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

    /// 直接给一个百分比（installer 阶段用）；`None` 交回计数驱动的进度
    pub fn set_percent(&self, value: Option<f64>) {
        if let Ok(mut p) = self.percent.lock() {
            *p = value.map(|v| v.clamp(0.0, 100.0));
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
                if stop2.load(Ordering::Relaxed) {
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

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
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
                let _ = app.emit(&ev, me.snapshot(speed));
                if stop2.load(Ordering::Relaxed) {
                    let _ = app.emit(&ev, me.snapshot(speed));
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
        if app.is_none() {
            return None;
        }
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
        } else if task.size > 0 {
            if std::fs::metadata(&task.path).map(|m| m.len() == task.size).unwrap_or(false) {
                prog.add_done_file();
                prog.add_bytes(task.size);
                return Ok(());
            }
        }
    }

    let mut last_err = String::new();
    // 有些任务建的时候不知道大小（installer jar 就没给 size），第一次拿到响应头就把总补上，
    // 否则 bytes_total 一直是 0，进度条永远是 0%
    let mut size_patched = false;
    for attempt in 0..4u64 {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        // 偶数次走主地址（镜像），奇数次切备用地址（官方），避免单向失效
        let target = match (attempt % 2, &task.alt_url) {
            (1, Some(alt)) => alt.clone(),
            _ => task.url.clone(),
        };
        let resp = client().get(&target).send().await;
        let resp = match resp {
            Ok(r) if r.status().is_success() => r,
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

        // 大小未知的任务：按 Content-Length 补齐总量（只补一次，重试不再累加）
        if task.size == 0 && !size_patched {
            if let Some(len) = resp.content_length() {
                if len > 0 {
                    prog.add_total_bytes(len);
                    size_patched = true;
                }
            }
        }

        let tmp = task.path.with_extension("part");
        let mut file = tokio::fs::File::create(&tmp).await.map_err(|e| format!("写入失败：{e}"))?;
        use tokio::io::AsyncWriteExt;
        let mut stream = resp.bytes_stream();
        let mut ok = true;
        let mut got = 0u64;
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
                    got += bytes.len() as u64;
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
            let _ = tokio::fs::remove_file(&tmp).await;
            continue;
        }
        // 校验
        if let Some(expected) = &task.sha1 {
            match sha1_of(&tmp) {
                Some(actual) if actual.eq_ignore_ascii_case(expected) => {}
                _ => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    last_err = "哈希校验失败".into();
                    continue;
                }
            }
        }
        // Windows 上刚写完的文件偶尔被杀软/索引器占住，rename 会短暂报拒绝访问，重试几次
        let mut renamed = false;
        let mut rename_err = String::new();
        for attempt in 0..3u64 {
            match tokio::fs::rename(&tmp, &task.path).await {
                Ok(()) => {
                    renamed = true;
                    break;
                }
                Err(e) => {
                    rename_err = e.to_string();
                    tokio::time::sleep(Duration::from_millis(200 * (attempt + 1))).await;
                }
            }
        }
        if !renamed {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!("重命名 {} 失败：{rename_err}", task.path.display()));
        }
        prog.add_done_file();
        let _ = got;
        return Ok(());
    }
    Err(format!("下载失败 {}：{}", task.path.display(), last_err))
}

/// 并发下载一组文件
pub async fn download_all(app: Option<Emitter>, tasks: Vec<DlTask>, prog: &Progress, concurrency: usize) -> Result<(), String> {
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

pub async fn get_text(url: &str) -> Result<String, String> {
    let resp = client().get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.text().await.map_err(|e| e.to_string())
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




