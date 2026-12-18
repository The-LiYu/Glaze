//! v2 下载引擎：按 PCL 的调度模型实现。
//!
//! 与旧的「固定连接数 + 每块一次 Range 请求」不同，这里的核心是：
//! - 一条连接领到一段连续区间后一直下到段尾，不反复发请求；
//! - 先给每个文件一条连接，实测速度低于动态下限时才把最大的活动段尾部拆出来；
//! - 每个文件记住各下载源的连续失败次数，坏源单独禁用，不牵连整批任务；
//! - 多源任务先实测各源速度，快的当主源（官方和 BMCLAPI 谁快谁上），不写死优先级；
//! - 服务端不认 Range 时，先停掉该文件所有分段并等它们退出，再独占走单连接，
//!   避免多个写入者同时改同一个 `.part`；
//! - BMCLAPI / GitHub 等源按 PCL 的经验不给多连接，避免 403 / 429。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::task::JoinSet;

use crate::report::Emitter;

use super::{
    download_client, download_one_inner, host_of, part_path, read_timeout, rename_with_retry,
    DlTask, Progress,
};

/// 整批下载共用的连接上限，不随文件数放大。
const WORKERS_MAX: usize = 64;
/// 调度节拍：够快跟上速度变化，又不会把 CPU 吃满。
const TICK: Duration = Duration::from_millis(100);
/// 拆分出来的新段至少要有这么大，避免为几 KB 再开一条连接。
const SPLIT_MIN: u64 = 1024 * 1024;
/// 新连接拿走原段尾部的比例（PCL 取 40%）。
const SPLIT_TAIL: f64 = 0.4;
/// 同一段最多发几次请求，超过就整份改单连接。
const SEG_ATTEMPTS: u32 = 6;
/// 一个源连续失败多少次后，在本文件内禁用。
const SOURCE_FAILS: u32 = 5;
/// 动态拆分阈值：实测速度低于它才加连接（PCL 的初始下限）。
const SPEED_FLOOR: u64 = 256 * 1024;
/// BMCLAPI 的请求间隔，避免高频请求被 403 / 429。
const BMCL_GAP: Duration = Duration::from_millis(100);

/// 这些源同时开多条连接容易限流或直接拒绝，按单线程下。
const RESTRICTED_HOSTS: [&str; 7] = [
    "bmclapi",
    "github.com",
    "githubusercontent.com",
    "optifine.net",
    "momot.rs",
    "meloong.com",
    "pcl2-server",
];

fn url_host(url: &str) -> String {
    host_of(url).unwrap_or_default()
}

fn is_restricted(url: &str) -> bool {
    let host = url_host(url);
    RESTRICTED_HOSTS.iter().any(|k| host.contains(k))
}

fn is_bmclapi(url: &str) -> bool {
    url_host(url).contains("bmclapi")
}

/// 多源下载的测速结果缓存（host 优先级 + 探测时间）。
/// 官方 maven 和 BMCLAPI 谁快是会变的（BMCLAPI 随机节点、官方限速），
/// 同一组源短时间只测一次，别每批文件都重新测。
const SPEED_TTL: Duration = Duration::from_secs(180);
/// 测速读多少字节（读满或超时即止）
const PROBE_BYTES: u64 = 512 * 1024;
/// 测速最多等多久
const PROBE_TIME: Duration = Duration::from_millis(1200);

type SpeedEntry = (Vec<String>, Instant);
type SpeedCache = Mutex<HashMap<String, SpeedEntry>>;

fn speed_cache() -> &'static SpeedCache {
    static C: OnceLock<SpeedCache> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 两个地址的 host 组合键，顺序无关。
fn host_key(a: &str, b: &str) -> String {
    let (a, b) = (url_host(a), url_host(b));
    if a <= b {
        format!("{a}|{b}")
    } else {
        format!("{b}|{a}")
    }
}

/// 实测一个地址能跑多快（字节/秒）：Range 读前 512 KiB，最多等 1.2 秒。
/// 自动跟随 302（BMCLAPI 会跳到随机节点），只看实际到手多少数据。
async fn probe_speed(url: &str) -> f64 {
    let started = Instant::now();
    let Ok(resp) = download_client(url)
        .await
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header("Range", format!("bytes=0-{}", PROBE_BYTES - 1))
        .timeout(Duration::from_secs(6))
        .send()
        .await
    else {
        return 0.0;
    };
    if !resp.status().is_success() {
        return 0.0;
    }
    let deadline = started + PROBE_TIME;
    let mut got = 0u64;
    let mut stream = resp.bytes_stream();
    loop {
        let now = Instant::now();
        if now >= deadline || got >= PROBE_BYTES {
            break;
        }
        match tokio::time::timeout(deadline - now, stream.next()).await {
            Ok(Some(Ok(chunk))) => got += chunk.len() as u64,
            _ => break,
        }
    }
    got as f64 / started.elapsed().as_secs_f64().max(0.001)
}

/// 同一组源的 host 优先顺序：有没过期的缓存就用缓存，否则并发测速后按快的在前排。
/// 速度一样（包括都失败）时保持原来的先后，即用户设置的主源在前。
async fn host_order(key: &str, urls: &[String]) -> Vec<String> {
    if let Ok(cache) = speed_cache().lock() {
        if let Some((order, at)) = cache.get(key) {
            if at.elapsed() < SPEED_TTL {
                return order.clone();
            }
        }
    }
    let mut futs = FuturesUnordered::new();
    for url in urls {
        let url = url.clone();
        futs.push(async move {
            let host = url_host(&url);
            (host, probe_speed(&url).await)
        });
    }
    let mut measured: Vec<(String, f64)> = Vec::new();
    while let Some(item) = futs.next().await {
        measured.push(item);
    }
    measured.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let any_ok = measured.iter().any(|(_, s)| *s > 0.0);
    let order: Vec<String> = measured.into_iter().map(|(h, _)| h).collect();
    if any_ok {
        if let Ok(mut cache) = speed_cache().lock() {
            cache.insert(key.to_string(), (order.clone(), Instant::now()));
        }
    }
    order
}

/// 给带备用源的下载任务按实测速度排个优先顺序（快的当主地址，慢的退作备用）。
/// 同一组 host 只测一次：取这组里最大的文件做代表，测速更准。
async fn rank_sources(tasks: &mut [DlTask]) {
    let mut groups: HashMap<String, (usize, u64)> = HashMap::new();
    for (i, t) in tasks.iter().enumerate() {
        let Some(alt) = t.alt_url.as_deref() else { continue };
        if alt == t.url {
            continue;
        }
        let key = host_key(&t.url, alt);
        let slot = groups.entry(key).or_insert((i, 0));
        if t.size > slot.1 {
            *slot = (i, t.size);
        }
    }
    if groups.is_empty() {
        return;
    }
    let mut orders: HashMap<String, Vec<String>> = HashMap::new();
    for (key, (idx, _)) in &groups {
        let t = &tasks[*idx];
        let mut urls = vec![t.url.clone()];
        if let Some(alt) = &t.alt_url {
            urls.push(alt.clone());
        }
        orders.insert(key.clone(), host_order(key, &urls).await);
    }
    for t in tasks.iter_mut() {
        let Some(alt) = t.alt_url.clone() else { continue };
        let Some(order) = orders.get(&host_key(&t.url, &alt)) else { continue };
        let rank = |u: &str| order.iter().position(|h| *h == url_host(u)).unwrap_or(usize::MAX);
        if rank(&alt) < rank(&t.url) {
            let old = std::mem::replace(&mut t.url, alt);
            t.alt_url = Some(old);
        }
    }
}

fn permanent_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403 | 404 | 410 | 429 | 502)
}

/// `Content-Range: bytes 100-199/200` 里的起点
fn content_range_start(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (start, _) = rest.split_once('-')?;
    start.trim().parse().ok()
}

/// 把 `[pos, end]` 里正在下载的尾部按比例切出来。
/// 返回 `(原段的新终点, 新段起点)`；剩余不足或比例算不出来时返回 `None`。
fn split_range(pos: u64, end: u64) -> Option<(u64, u64)> {
    if pos > end {
        return None;
    }
    let remain = end - pos + 1;
    if remain < SPLIT_MIN {
        return None;
    }
    let take = (remain as f64 * SPLIT_TAIL) as u64;
    if take == 0 || take >= remain {
        return None;
    }
    let split = end + 1 - take;
    if split <= pos {
        return None;
    }
    Some((split - 1, split))
}

struct Source {
    url: String,
    disabled: bool,
    fails: u32,
    bmclapi: bool,
}

struct Seg {
    end: Arc<AtomicU64>,
    pos: Arc<AtomicU64>,
    got_data: Arc<AtomicBool>,
    attempts: u32,
    free: bool,
    done: bool,
    not_before: Option<Instant>,
}

struct Job {
    task: DlTask,
    sources: Mutex<Vec<Source>>,
    segs: Mutex<Vec<Seg>>,
    /// 已判定只能整份单连接（大小未知、服务端不认 Range、或哈希失败重试）
    single: AtomicBool,
    single_started: AtomicBool,
    started: AtomicBool,
    finalizing: AtomicBool,
    done: AtomicBool,
    failed: Mutex<Option<String>>,
    /// 本文件经分段写进磁盘、已计入进度的字节
    counted: AtomicU64,
    active: AtomicUsize,
    no_split: bool,
    unknown: bool,
}

impl Job {
    fn new(task: DlTask, sources: Vec<Source>, unknown: bool) -> Self {
        let size = task.size;
        let primary_restricted = sources.first().map(|s| is_restricted(&s.url)).unwrap_or(true);
        // BMCLAPI / GitHub 这种受限源当主源时不拆段（拆出来的段也没别的好源可用）；
        // 主源不限流（比如官方）时才拆，额外分段也只用不限流的源。
        let can_parallel = sources.iter().any(|s| !is_restricted(&s.url));
        let no_split = unknown || size < SPLIT_MIN || primary_restricted || !can_parallel;
        let segs = if unknown {
            Vec::new()
        } else {
            vec![Seg {
                end: Arc::new(AtomicU64::new(size.saturating_sub(1))),
                pos: Arc::new(AtomicU64::new(0)),
                got_data: Arc::new(AtomicBool::new(false)),
                attempts: 0,
                free: true,
                done: false,
                not_before: None,
            }]
        };
        Self {
            task,
            sources: Mutex::new(sources),
            segs: Mutex::new(segs),
            single: AtomicBool::new(unknown),
            single_started: AtomicBool::new(false),
            started: AtomicBool::new(false),
            finalizing: AtomicBool::new(false),
            done: AtomicBool::new(false),
            failed: Mutex::new(None),
            counted: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            no_split,
            unknown,
        }
    }

    fn failed(&self) -> Option<String> {
        self.failed.lock().ok().and_then(|g| g.clone())
    }

    fn fail(&self, msg: String) {
        if let Ok(mut slot) = self.failed.lock() {
            if slot.is_none() {
                *slot = Some(msg);
            }
        }
    }
}

/// 从 `attempt` 指定的位置开始，找第一个没被禁用、且满足 `allow` 的下载源。
fn pick_source_where(sources: &[Source], attempt: u32, allow: impl Fn(&Source) -> bool) -> Option<usize> {
    let n = sources.len();
    if n == 0 {
        return None;
    }
    for k in 0..n {
        let i = (attempt as usize + k) % n;
        if !sources[i].disabled && allow(&sources[i]) {
            return Some(i);
        }
    }
    None
}

/// 从 `attempt` 指定的位置开始，找第一个没被禁用的下载源。
fn pick_source(sources: &[Source], attempt: u32) -> Option<usize> {
    pick_source_where(sources, attempt, |_| true)
}

/// 额外分段优先用不限流的源：BMCLAPI / GitHub 这类同时开多条连接容易被限流或拒绝。
fn pick_parallel_source(sources: &[Source], attempt: u32) -> Option<usize> {
    pick_source_where(sources, attempt, |s| !is_restricted(&s.url))
}

/// 全局速度采样：加权平均，和 PCL 的显示速度一致。
struct Speed {
    last_bytes: u64,
    last_at: Instant,
    samples: VecDeque<u64>,
}

impl Speed {
    fn new(bytes: u64) -> Self {
        Self {
            last_bytes: bytes,
            last_at: Instant::now(),
            samples: VecDeque::new(),
        }
    }

    fn sample(&mut self, bytes: u64) -> u64 {
        let now = Instant::now();
        let dt = now.duration_since(self.last_at).as_secs_f64().max(0.001);
        let inst = (bytes.saturating_sub(self.last_bytes) as f64 / dt) as u64;
        self.last_bytes = bytes;
        self.last_at = now;
        self.samples.push_front(inst);
        if self.samples.len() > 30 {
            self.samples.pop_back();
        }
        let mut sum = 0u64;
        let mut div = 0u64;
        let mut weight = self.samples.len() as u64;
        for s in &self.samples {
            sum = sum.saturating_add(s.saturating_mul(weight));
            div += weight;
            weight = weight.saturating_sub(1);
        }
        sum.checked_div(div).unwrap_or(0)
    }

    /// 低于它才值得加连接：样本够多时按近 2 秒均速的 85% 算，否则用固定下限。
    fn limit(&self) -> u64 {
        if self.samples.len() >= 10 {
            let sum: u64 = self.samples.iter().take(10).sum();
            ((sum / 10) as f64 * 0.85) as u64
        } else {
            SPEED_FLOOR
        }
    }
}

enum SegResult {
    Done,
    Stopped,
    Cancelled,
    NoRange,
    BadSource(String),
    Retry(String),
}

enum FinalErr {
    Hash,
    Rename(String),
}

enum Ev {
    Seg {
        job: usize,
        seg: usize,
        src: usize,
        pos: u64,
        got_data: bool,
        result: SegResult,
    },
    Single {
        job: usize,
        result: Result<(), String>,
    },
    Final {
        job: usize,
        result: Result<(), FinalErr>,
    },
}

struct SegRun {
    job_idx: usize,
    seg_idx: usize,
    src: usize,
    attempt: u32,
    url: String,
    part: PathBuf,
    end: Arc<AtomicU64>,
    pos: Arc<AtomicU64>,
    got_data: Arc<AtomicBool>,
    job: Arc<Job>,
    prog: Progress,
    stop: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<Ev>,
}

async fn seg_worker(run: SegRun) {
    let mut pos = run.pos.load(Ordering::Relaxed);
    let mut got = run.got_data.load(Ordering::Relaxed);
    let result = fetch_segment(&run, &mut pos, &mut got).await;
    let _ = run.tx.send(Ev::Seg {
        job: run.job_idx,
        seg: run.seg_idx,
        src: run.src,
        pos,
        got_data: got,
        result,
    });
}

async fn fetch_segment(run: &SegRun, pos: &mut u64, got: &mut bool) -> SegResult {
    use std::io::SeekFrom;
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .open(&run.part)
        .await
    {
        Ok(f) => f,
        Err(e) => return SegResult::Retry(format!("写入失败：{e}")),
    };
    if let Err(e) = file.seek(SeekFrom::Start(*pos)).await {
        return SegResult::Retry(format!("定位失败：{e}"));
    }
    let end = run.end.load(Ordering::Relaxed);
    if *pos > end {
        return SegResult::Done;
    }
    // 和 PCL 的首线程一样：整份文件请求不带 Range，避免不认识 Range 的源（BMCLAPI 跳转的
    // 高校镜像）回 200 后被误判成「不支持分段」再整份重下一次
    let full_range = *pos == 0 && end + 1 == run.job.task.size;
    let mut req = download_client(&run.url)
        .await
        .get(&run.url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    if !full_range {
        req = req.header("Range", format!("bytes={}-{}", *pos, end));
    }
    let resp = req.send().await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return SegResult::Retry(e.to_string()),
    };
    let status = resp.status();
    if full_range {
        if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::PARTIAL_CONTENT {
            let msg = format!("HTTP {status}");
            return if permanent_status(status) {
                SegResult::BadSource(msg)
            } else {
                SegResult::Retry(msg)
            };
        }
    } else {
        if status == reqwest::StatusCode::OK
            || status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
        {
            return SegResult::NoRange;
        }
        if status != reqwest::StatusCode::PARTIAL_CONTENT {
            let msg = format!("HTTP {status}");
            return if permanent_status(status) {
                SegResult::BadSource(msg)
            } else {
                SegResult::Retry(msg)
            };
        }
        // 有的源会忽略 Range 的起点，回一份从 0 开始的内容；这时不能往中间写
        if let Some(start) = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(content_range_start)
        {
            if start != *pos {
                return SegResult::NoRange;
            }
        }
        // 和 PCL 一样核对返回的分段长度：Content-Length 不等于请求区间说明源没按 Range 给数据
        let want_len = end - *pos + 1;
        if let Some(len) = resp.content_length() {
            if len != want_len {
                return SegResult::NoRange;
            }
        }
    }

    let outcome: SegResult = async {
        let mut stream = resp.bytes_stream();
        let mut first_chunk = true;
        loop {
            if run.stop.load(Ordering::Relaxed) {
                return SegResult::Stopped;
            }
            if run.job.single.load(Ordering::Relaxed) {
                return SegResult::Stopped;
            }
            if run.prog.cancelled() {
                return SegResult::Cancelled;
            }
            let cur_end = run.end.load(Ordering::Relaxed);
            if *pos > cur_end {
                return SegResult::Done;
            }
            let wait_start = Instant::now();
            let next = match tokio::time::timeout(read_timeout(run.attempt as u64), stream.next()).await
            {
                Ok(v) => v,
                Err(_) => {
                    return SegResult::Retry(format!(
                        "连接 {} 秒无数据",
                        read_timeout(run.attempt as u64).as_secs()
                    ))
                }
            };
            let Some(chunk) = next else { break };
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => return SegResult::Retry(e.to_string()),
            };
            let remain = cur_end + 1 - *pos;
            let take = (bytes.len() as u64).min(remain) as usize;
            if take > 0 {
                if file.write_all(&bytes[..take]).await.is_err() {
                    return SegResult::Retry("写入失败".into());
                }
                *pos += take as u64;
                run.pos.store(*pos, Ordering::Relaxed);
                if !*got {
                    *got = true;
                    run.got_data.store(true, Ordering::Relaxed);
                }
                run.prog.add_bytes(take as u64);
                run.job.counted.fetch_add(take as u64, Ordering::Relaxed);
                // PCL 的慢速判定：数据包间隔超过 5 秒，且速度低于 1 KB/s。
                // 首个数据包不计：建连 / TLS 慢不算传输过慢，否则会把慢热连接反复掐死。
                let waited = wait_start.elapsed();
                if !first_chunk
                    && waited > Duration::from_secs(5)
                    && (take as u64) < waited.as_millis() as u64
                {
                    return SegResult::Retry("连接过慢".into());
                }
                first_chunk = false;
            }
            if take < bytes.len() {
                // 已经收到本段末尾之后的数据，剩下的留给下一段
                break;
            }
        }
        let cur_end = run.end.load(Ordering::Relaxed);
        if *pos > cur_end {
            SegResult::Done
        } else {
            SegResult::Retry(format!("分段未完成（{} / {}）", *pos, cur_end + 1))
        }
    }
    .await;
    // tokio::fs::File 可能还有缓冲没落盘；直接 drop 会丢尾部字节，哈希校验随之失败
    let _ = file.flush().await;
    outcome
}

async fn finalize(job: &Job) -> Result<(), FinalErr> {
    let part = part_path(&job.task.path);
    if job.task.size > 0
        && std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) != job.task.size
    {
        let _ = std::fs::remove_file(&part);
        return Err(FinalErr::Hash);
    }
    if let Some(expected) = job.task.sha1.clone() {
        let p = part.clone();
        let ok = tokio::task::spawn_blocking(move || {
            super::sha1_of(&p)
                .map(|a| a.eq_ignore_ascii_case(&expected))
                .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if !ok {
            let _ = std::fs::remove_file(&part);
            return Err(FinalErr::Hash);
        }
    }
    rename_with_retry(&part, &job.task.path)
        .await
        .map_err(FinalErr::Rename)
}

fn already_complete(t: &DlTask) -> bool {
    let Ok(meta) = std::fs::metadata(&t.path) else {
        return false;
    };
    if t.size > 0 && meta.len() != t.size {
        return false;
    }
    match &t.sha1 {
        Some(expected) => super::sha1_of(&t.path)
            .map(|a| a.eq_ignore_ascii_case(expected))
            .unwrap_or(false),
        None => t.size > 0 && meta.len() == t.size,
    }
}

struct Manager {
    jobs: Vec<Arc<Job>>,
    prog: Progress,
    workers: usize,
    stop: Arc<AtomicBool>,
    active: usize,
    tx: tokio::sync::mpsc::UnboundedSender<Ev>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Ev>,
    joins: JoinSet<()>,
    first_err: Option<String>,
    speed: Speed,
    last_bmcl: Instant,
    finished: usize,
}

impl Manager {
    async fn run(&mut self) -> Result<(), String> {
        loop {
            if self.prog.cancelled() {
                self.stop.store(true, Ordering::Relaxed);
                self.joins.abort_all();
                return Err("已取消".into());
            }
            if self.first_err.is_some() {
                break;
            }
            self.tick();
            if self.finished >= self.jobs.len() {
                break;
            }
            match tokio::time::timeout(TICK, self.rx.recv()).await {
                Ok(Some(ev)) => self.on_event(ev),
                Ok(None) => break,
                Err(_) => {}
            }
            while let Ok(ev) = self.rx.try_recv() {
                self.on_event(ev);
            }
        }
        self.stop.store(true, Ordering::Relaxed);
        self.joins.abort_all();
        if let Some(e) = self.first_err.take() {
            return Err(e);
        }
        if self.finished < self.jobs.len() {
            return Err("下载调度意外结束".into());
        }
        self.prog.raise_percent(100.0);
        Ok(())
    }

    fn tick(&mut self) {
        let bytes = self.prog.bytes_done.load(Ordering::Relaxed);
        let speed = self.speed.sample(bytes);
        if self.first_err.is_some() {
            return;
        }

        // 1. 只能单连接的任务：大小未知、服务端不认 Range、或哈希失败重试
        for i in 0..self.jobs.len() {
            if self.active >= self.workers {
                break;
            }
            let job = &self.jobs[i];
            if job.single.load(Ordering::Relaxed)
                && !job.single_started.load(Ordering::Relaxed)
                && !job.done.load(Ordering::Relaxed)
                && job.active.load(Ordering::Relaxed) == 0
            {
                self.start_single(i);
            }
        }

        // 2. 先保证每个文件都有一条连接
        for i in 0..self.jobs.len() {
            if self.active >= self.workers {
                break;
            }
            let job = self.jobs[i].clone();
            if job.unknown
                || job.single.load(Ordering::Relaxed)
                || job.done.load(Ordering::Relaxed)
                || job.started.load(Ordering::Relaxed)
                || job.failed().is_some()
            {
                continue;
            }
            if self.start_any_seg(i) {
                job.started.store(true, Ordering::Relaxed);
            }
        }

        // 3. 还有空槽就继续领空闲区间（重试后的剩余部分也在这里接上）
        'fill: for i in 0..self.jobs.len() {
            loop {
                if self.active >= self.workers {
                    break 'fill;
                }
                if !self.start_any_seg(i) {
                    break;
                }
            }
        }

        // 4. 实测速度不足时才拆段，避免高速线路无谓增加连接
        if self.active < self.workers && speed < self.speed.limit() {
            self.split_one();
        }

        for i in 0..self.jobs.len() {
            self.check_job(i);
        }
    }

    fn start_any_seg(&mut self, job_idx: usize) -> bool {
        let job = self.jobs[job_idx].clone();
        if job.unknown
            || job.single.load(Ordering::Relaxed)
            || job.done.load(Ordering::Relaxed)
            || job.failed().is_some()
        {
            return false;
        }
        // 单线程源同时只允许一条连接
        if job.no_split && job.active.load(Ordering::Relaxed) > 0 {
            return false;
        }
        let now = Instant::now();
        let (seg_idx, attempt) = {
            let Ok(segs) = job.segs.lock() else {
                return false;
            };
            let mut found = None;
            for (k, s) in segs.iter().enumerate() {
                if s.free && !s.done {
                    let ready = match s.not_before {
                        Some(t) => t <= now,
                        None => true,
                    };
                    if ready {
                        found = Some((k, s.attempts));
                        break;
                    }
                }
            }
            match found {
                Some(v) => v,
                None => return false,
            }
        };
        // 已经有一条连接在跑时，额外分段只用不限流的源，避免往 BMCLAPI 这类源上叠连接
        let parallel_only = job.active.load(Ordering::Relaxed) > 0;
        let (picked, any_enabled) = {
            let Ok(sources) = job.sources.lock() else {
                return false;
            };
            let any_enabled = sources.iter().any(|s| !s.disabled);
            let picked = if parallel_only {
                pick_parallel_source(&sources, attempt)
            } else {
                pick_source(&sources, attempt)
            };
            (picked.map(|i| (i, sources[i].url.clone(), sources[i].bmclapi)), any_enabled)
        };
        let Some((src, url, bmclapi)) = picked else {
            // 全都禁用了才退回单连接；只是暂时没有可并行的源就等下一次 tick
            if !any_enabled {
                job.single.store(true, Ordering::Relaxed);
            }
            return false;
        };
        if bmclapi && self.last_bmcl.elapsed() < BMCL_GAP {
            return false;
        }
        let run = {
            let Ok(mut segs) = job.segs.lock() else {
                return false;
            };
            let s = &mut segs[seg_idx];
            if !s.free || s.done {
                return false;
            }
            s.free = false;
            s.not_before = None;
            let attempt = s.attempts;
            s.attempts += 1;
            SegRun {
                job_idx,
                seg_idx,
                src,
                attempt,
                url,
                part: part_path(&job.task.path),
                end: s.end.clone(),
                pos: s.pos.clone(),
                got_data: s.got_data.clone(),
                job: job.clone(),
                prog: self.prog.clone(),
                stop: self.stop.clone(),
                tx: self.tx.clone(),
            }
        };
        if bmclapi {
            self.last_bmcl = Instant::now();
        }
        job.active.fetch_add(1, Ordering::SeqCst);
        self.active += 1;
        self.joins.spawn(seg_worker(run));
        true
    }

    fn start_single(&mut self, job_idx: usize) {
        let job = self.jobs[job_idx].clone();
        if job.done.load(Ordering::Relaxed)
            || job.single_started.swap(true, Ordering::SeqCst)
        {
            return;
        }
        // 分段写进去的字节要退回，否则单连接重下会让进度与速度翻倍
        let counted = job.counted.swap(0, Ordering::SeqCst);
        if counted > 0 {
            self.prog.discard_bytes(counted);
        }
        if !job.unknown {
            let _ = std::fs::remove_file(part_path(&job.task.path));
        }
        job.active.fetch_add(1, Ordering::SeqCst);
        self.active += 1;
        let task = job.task.clone();
        let prog = self.prog.clone();
        let tx = self.tx.clone();
        self.joins.spawn(async move {
            let result = download_one_inner(&task, &prog, false).await;
            let _ = tx.send(Ev::Single {
                job: job_idx,
                result,
            });
        });
    }

    fn split_one(&mut self) {
        let mut best: Option<(usize, usize, u64)> = None;
        for (i, job) in self.jobs.iter().enumerate() {
            if job.unknown
                || job.no_split
                || job.single.load(Ordering::Relaxed)
                || job.done.load(Ordering::Relaxed)
                || job.failed().is_some()
            {
                continue;
            }
            let Ok(segs) = job.segs.lock() else {
                continue;
            };
            for (k, s) in segs.iter().enumerate() {
                if s.done || s.free || !s.got_data.load(Ordering::Relaxed) {
                    continue;
                }
                let end = s.end.load(Ordering::Relaxed);
                let pos = s.pos.load(Ordering::Relaxed);
                if pos > end {
                    continue;
                }
                let remain = end - pos + 1;
                if remain < SPLIT_MIN {
                    continue;
                }
                if best.map(|b| remain > b.2).unwrap_or(true) {
                    best = Some((i, k, remain));
                }
            }
        }
        let Some((job_idx, seg_idx, _)) = best else {
            return;
        };
        let job = self.jobs[job_idx].clone();
        {
            let Ok(mut segs) = job.segs.lock() else {
                return;
            };
            let s = &mut segs[seg_idx];
            let end = s.end.load(Ordering::Relaxed);
            let pos = s.pos.load(Ordering::Relaxed);
            let Some((new_end, split)) = split_range(pos, end) else {
                return;
            };
            crate::log_trace!(
                "[download] 速度不足，拆分 {}：bytes={split}-{end}",
                job.task.path.display()
            );
            s.end.store(new_end, Ordering::SeqCst);
            segs.push(Seg {
                end: Arc::new(AtomicU64::new(end)),
                pos: Arc::new(AtomicU64::new(split)),
                got_data: Arc::new(AtomicBool::new(false)),
                attempts: 0,
                free: true,
                done: false,
                not_before: None,
            });
        }
        // 新段马上起连接；没有槽位就等下一次 tick
        let _ = self.start_any_seg(job_idx);
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Seg {
                job,
                seg,
                src,
                pos,
                got_data,
                result,
            } => self.on_seg(job, seg, src, pos, got_data, result),
            Ev::Single { job, result } => {
                self.active = self.active.saturating_sub(1);
                let j = self.jobs[job].clone();
                j.active.fetch_sub(1, Ordering::SeqCst);
                match result {
                    Ok(()) => {
                        j.done.store(true, Ordering::SeqCst);
                        self.finished += 1;
                    }
                    Err(e) => self.fail(job, e),
                }
            }
            Ev::Final { job, result } => {
                let j = self.jobs[job].clone();
                j.finalizing.store(false, Ordering::SeqCst);
                match result {
                    Ok(()) => {
                        self.prog.add_done_file();
                        j.done.store(true, Ordering::SeqCst);
                        self.finished += 1;
                    }
                    Err(FinalErr::Hash) => {
                        // 内容不对：整份丢掉，按单连接把两个源都再试一遍
                        crate::log_warn!(
                            "[download] 哈希校验失败，改单连接重试：{}",
                            j.task.path.display()
                        );
                        j.single.store(true, Ordering::SeqCst);
                        j.single_started.store(false, Ordering::SeqCst);
                    }
                    Err(FinalErr::Rename(e)) => self.fail(job, e),
                }
            }
        }
    }

    fn on_seg(
        &mut self,
        job_idx: usize,
        seg_idx: usize,
        src: usize,
        pos: u64,
        got_data: bool,
        result: SegResult,
    ) {
        self.active = self.active.saturating_sub(1);
        let job = self.jobs[job_idx].clone();
        job.active.fetch_sub(1, Ordering::SeqCst);
        if self.first_err.is_some() {
            return;
        }
        if let Ok(mut segs) = job.segs.lock() {
            if let Some(s) = segs.get_mut(seg_idx) {
                s.pos.store(pos, Ordering::SeqCst);
                s.free = true;
                if pos > s.end.load(Ordering::SeqCst) {
                    s.done = true;
                }
            }
        }
        let mut sources = match job.sources.lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if got_data {
            sources[src].fails = 0;
        }
        match result {
            SegResult::Done | SegResult::Stopped | SegResult::Cancelled => {}
            SegResult::NoRange => {
                crate::log_warn!("[download] 下载源不支持分段，改单连接：{}", job.task.path.display());
                job.single.store(true, Ordering::SeqCst);
            }
            SegResult::BadSource(msg) => {
                let bmclapi = sources[src].bmclapi;
                if bmclapi {
                    // BMCLAPI 高频请求可能临时 403/429，禁用反而更慢，只退避
                    sources[src].fails += 1;
                } else {
                    sources[src].disabled = true;
                    crate::log_warn!("[download] 禁用下载源 {}：{msg}", sources[src].url);
                }
                let no_source = !sources.iter().any(|s| !s.disabled);
                drop(sources);
                if no_source {
                    job.single.store(true, Ordering::SeqCst);
                } else {
                    self.retry_seg(&job, seg_idx, bmclapi);
                }
            }
            SegResult::Retry(msg) => {
                crate::log_trace!(
                    "[download] 分段重试 {}：{msg}",
                    job.task.path.display()
                );
                if !got_data {
                    sources[src].fails += 1;
                }
                let disable = !sources[src].bmclapi
                    && sources[src].fails >= SOURCE_FAILS
                    && job.counted.load(Ordering::Relaxed) == 0;
                if disable {
                    sources[src].disabled = true;
                    crate::log_warn!(
                        "[download] 连续失败，禁用下载源 {}：{msg}",
                        sources[src].url
                    );
                }
                let no_source = !sources.iter().any(|s| !s.disabled);
                drop(sources);
                if no_source {
                    job.single.store(true, Ordering::SeqCst);
                } else {
                    self.retry_seg(&job, seg_idx, false);
                }
            }
        }
    }

    fn retry_seg(&mut self, job: &Arc<Job>, seg_idx: usize, long_backoff: bool) {
        let Ok(mut segs) = job.segs.lock() else {
            return;
        };
        let Some(s) = segs.get_mut(seg_idx) else {
            return;
        };
        if s.done {
            return;
        }
        if s.attempts >= SEG_ATTEMPTS {
            crate::log_warn!(
                "[download] 分段多次重试失败，改单连接：{}",
                job.task.path.display()
            );
            job.single.store(true, Ordering::SeqCst);
            return;
        }
        let backoff = if long_backoff {
            1000
        } else {
            (200 * s.attempts as u64).min(2000)
        };
        s.not_before = Some(Instant::now() + Duration::from_millis(backoff));
    }

    fn check_job(&mut self, job_idx: usize) {
        let job = self.jobs[job_idx].clone();
        if job.unknown
            || job.single.load(Ordering::Relaxed)
            || job.done.load(Ordering::Relaxed)
            || job.finalizing.load(Ordering::Relaxed)
            || job.failed().is_some()
            || job.active.load(Ordering::Relaxed) > 0
        {
            return;
        }
        let all_done = job
            .segs
            .lock()
            .map(|s| s.iter().all(|x| x.done))
            .unwrap_or(false);
        if !all_done {
            return;
        }
        if job.finalizing.swap(true, Ordering::SeqCst) {
            return;
        }
        let j = job.clone();
        let tx = self.tx.clone();
        self.joins.spawn(async move {
            let result = finalize(&j).await;
            let _ = tx.send(Ev::Final {
                job: job_idx,
                result,
            });
        });
    }

    fn fail(&mut self, job_idx: usize, msg: String) {
        crate::log_error!(
            "[download] 任务失败 {}：{msg}",
            self.jobs[job_idx].task.path.display()
        );
        self.jobs[job_idx].fail(msg.clone());
        if self.first_err.is_none() {
            self.first_err = Some(msg);
        }
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// v2 入口：准备临时文件与任务表，然后把调度交给 `Manager`。
pub(super) async fn run(
    app: Option<Emitter>,
    tasks: Vec<DlTask>,
    prog: &Progress,
    concurrency: usize,
) -> Result<(), String> {
    prog.begin_batch();
    let workers = concurrency.clamp(1, WORKERS_MAX);
    let mut tasks = tasks;
    // 大小未知的任务（安装器 jar、Fabric loader 这类）先探一次大小：有了 size 才能预分配、分段，
    // 否则会被当成「未知大小只能单连接」一路慢到底。多个未知任务并发探，别让每个 10 秒超时串起来。
    let pending: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.size == 0)
        .map(|(i, _)| i)
        .collect();
    if !pending.is_empty() {
        let mut futs = FuturesUnordered::new();
        for i in pending {
            let mut urls = vec![tasks[i].url.clone()];
            if let Some(alt) = &tasks[i].alt_url {
                if *alt != tasks[i].url {
                    urls.push(alt.clone());
                }
            }
            futs.push(async move { (i, super::probe_size(&urls).await) });
        }
        while let Some((i, n)) = futs.next().await {
            if n > 0 {
                tasks[i].size = n;
            }
        }
    }
    // 多个下载源先实测速度，快的排前面（不能写死优先级：官方和 BMCLAPI 谁快会变）
    rank_sources(&mut tasks).await;
    let mut jobs: Vec<Arc<Job>> = Vec::new();
    for t in tasks {
        prog.add_total_file();
        if t.size > 0 {
            prog.add_total_bytes(t.size);
        }
        let unknown = t.size == 0;
        if !unknown && already_complete(&t) {
            prog.add_done_file();
            prog.add_bytes(t.size);
            continue;
        }
        if !unknown {
            if let Some(parent) = t.path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建目录失败：{e}"))?;
            }
            let part = part_path(&t.path);
            // v2 没有跨进程的块进度记录，旧的 .part 可信度不足，直接重来
            let _ = std::fs::remove_file(&part);
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part)
                .map_err(|e| format!("创建临时文件失败：{e}"))?;
            f.set_len(t.size)
                .map_err(|e| format!("预分配失败：{e}"))?;
        }

        let mut urls = vec![t.url.clone()];
        if let Some(alt) = &t.alt_url {
            if *alt != t.url {
                urls.push(alt.clone());
            }
        }
        let sources = urls
            .into_iter()
            .map(|url| Source {
                bmclapi: is_bmclapi(&url),
                url,
                disabled: false,
                fails: 0,
            })
            .collect();
        jobs.push(Arc::new(Job::new(t, sources, unknown)));
    }

    if jobs.is_empty() {
        prog.raise_percent(100.0);
        let _ = app;
        return Ok(());
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = Arc::new(AtomicBool::new(false));
    let baseline = prog.bytes_done.load(Ordering::Relaxed);
    let mut manager = Manager {
        jobs,
        prog: prog.clone(),
        workers,
        stop,
        active: 0,
        tx,
        rx,
        joins: JoinSet::new(),
        first_err: None,
        speed: Speed::new(baseline),
        last_bmcl: Instant::now() - BMCL_GAP,
        finished: 0,
    };
    let result = manager.run().await;
    let _ = app; // 进度由调用方的常驻 reporter 上报
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_range_takes_tail_40_percent() {
        let end = 10 * SPLIT_MIN - 1;
        let (new_end, split) = split_range(0, end).unwrap();
        assert!(split > 0 && split <= end, "拆分点必须落在段内");
        assert_eq!(new_end + 1, split, "原段与新段必须连续");
        let remain = end + 1;
        let tail = end - split + 1;
        assert!(
            tail * 10 >= remain * 3 && tail * 10 <= remain * 5,
            "新段应约占尾部 40%：tail={tail}, remain={remain}"
        );
    }

    #[test]
    fn split_range_skips_small_or_finished() {
        // 剩余不足 1 MiB 不拆
        assert!(split_range(0, SPLIT_MIN - 2).is_none());
        // 已经下到末尾不拆
        assert!(split_range(SPLIT_MIN, SPLIT_MIN - 1).is_none());
        assert!(split_range(10, 10).is_none());
    }

    #[test]
    fn restricted_hosts_are_single_thread() {
        assert!(is_restricted("https://bmclapi2.bangbang93.com/maven/a.jar"));
        assert!(is_restricted("https://raw.githubusercontent.com/x/y.jar"));
        assert!(is_restricted("https://optifine.net/downloads/x"));
        assert!(!is_restricted("https://piston-data.mojang.com/v1/objects/x"));
        assert!(!is_restricted("https://mediafilez.forgecdn.net/files/1/2/a.jar"));
    }

    #[test]
    fn content_range_start_parses() {
        assert_eq!(content_range_start("bytes 100-199/200"), Some(100));
        assert_eq!(content_range_start(" bytes 0-0/1 "), Some(0));
        assert_eq!(content_range_start("items 1-2/3"), None);
    }

    #[test]
    fn pick_source_skips_disabled_and_rotates() {
        let sources = vec![
            Source {
                url: "a".into(),
                disabled: false,
                fails: 0,
                bmclapi: false,
            },
            Source {
                url: "b".into(),
                disabled: false,
                fails: 0,
                bmclapi: false,
            },
        ];
        assert_eq!(pick_source(&sources, 0), Some(0));
        assert_eq!(pick_source(&sources, 1), Some(1));
        let mut disabled = sources;
        disabled[0].disabled = true;
        assert_eq!(pick_source(&disabled, 0), Some(1));
        disabled[1].disabled = true;
        assert_eq!(pick_source(&disabled, 0), None);
    }

    #[test]
    fn speed_limit_starts_at_floor_then_tracks_average() {
        let mut speed = Speed::new(0);
        for _ in 0..9 {
            speed.sample(0);
        }
        assert_eq!(speed.limit(), SPEED_FLOOR);
        // 连续 10 个样本后按下限均速的 85% 算
        for _ in 0..10 {
            speed.sample(speed.last_bytes + 10 * 1024 * 1024);
        }
        assert!(speed.limit() >= 8 * 1024 * 1024);
    }

    /// 单连接被限速时，调度器应当把最大的活动段尾部拆出来，用第二条连接接着下。
    #[test]
    fn v2_splits_when_slow() {
        let data: Vec<u8> = (0..1_200_000u32).map(|i| (i % 241) as u8).collect();
        let dir = crate::util::temp_test_dir("v2-split");
        let target = dir.join("big.jar");
        let size = data.len() as u64;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let starts = rt.block_on(async {
            let (port, seen) = spawn_slow_range_server(data.clone()).await;
            let task = DlTask {
                url: format!("http://127.0.0.1:{port}/big.jar"),
                alt_url: None,
                path: target.clone(),
                sha1: None,
                size,
            };
            let prog = Progress::default();
            run(None, vec![task], &prog, 2).await.unwrap();
            let starts = seen.lock().unwrap().clone();
            starts
        });

        assert_eq!(std::fs::read(&target).unwrap(), data, "拆分后内容必须一致");
        let distinct: std::collections::BTreeSet<u64> = starts.iter().copied().collect();
        assert!(
            distinct.len() >= 2,
            "限速连接应当触发拆分，实际起始点：{starts:?}"
        );
        assert!(
            distinct.iter().any(|s| *s > 0 && *s < size),
            "拆分出的新段必须落在文件中间：{starts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 每条连接都按 8 KiB / 40ms 发送，模拟被 CDN 限速的单条连接
    async fn spawn_slow_range_server(data: Vec<u8>) -> (u16, Arc<Mutex<Vec<u64>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = data.clone();
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut req = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = sock.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                    }
                    let text = String::from_utf8_lossy(&req).to_lowercase();
                    let (from, end) = text
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("range: bytes="))
                        .map(|v| {
                            let (a, b) = v.trim().split_once('-').unwrap_or((v.trim(), ""));
                            (
                                a.parse::<usize>().unwrap_or(0),
                                b.trim()
                                    .parse::<usize>()
                                    .unwrap_or(data.len().saturating_sub(1)),
                            )
                        })
                        .unwrap_or((0, data.len().saturating_sub(1)));
                    let end = end.min(data.len().saturating_sub(1));
                    if from > end {
                        return;
                    }
                    seen.lock().unwrap().push(from as u64);
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                        end + 1 - from,
                        from,
                        end,
                        data.len()
                    );
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut off = from;
                    while off <= end {
                        let next = (off + 8192).min(end + 1);
                        if sock.write_all(&data[off..next]).await.is_err() {
                            return;
                        }
                        off = next;
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                });
            }
        });
        (port, seen)
    }

    fn src(url: &str) -> Source {
        Source {
            url: url.into(),
            disabled: false,
            fails: 0,
            bmclapi: is_bmclapi(url),
        }
    }

    #[test]
    fn restricted_alt_source_does_not_block_splitting() {
        let official = "https://maven.minecraftforge.net/a.jar".to_string();
        let bmclapi = "https://bmclapi2.bangbang93.com/maven/a.jar".to_string();
        let task = DlTask {
            url: official.clone(),
            alt_url: Some(bmclapi.clone()),
            path: PathBuf::from("a.jar"),
            sha1: None,
            size: 64 * 1024 * 1024,
        };
        // 官方 + BMCLAPI 备用：额外分段可以用官方的连接，应该允许拆
        let j = Job::new(task.clone(), vec![src(&official), src(&bmclapi)], false);
        assert!(!j.no_split);
        // 只有 BMCLAPI 一个受限源：不能拆，避免被限流
        let j = Job::new(task.clone(), vec![src(&bmclapi)], false);
        assert!(j.no_split);
        // BMCLAPI 主源 + 官方备用：主源本来就该单连接跑，不要把段拆到慢的备用源上
        let j = Job::new(task.clone(), vec![src(&bmclapi), src(&official)], false);
        assert!(j.no_split);
        // 大小未知仍然只走单连接
        let mut unknown = task;
        unknown.size = 0;
        let j = Job::new(unknown, vec![src(&official)], true);
        assert!(j.no_split);
    }

    #[test]
    fn parallel_source_skips_restricted() {
        let sources = vec![
            src("https://bmclapi2.bangbang93.com/maven/a.jar"),
            src("https://maven.minecraftforge.net/a.jar"),
        ];
        // 首条连接按顺序可以选中 BMCLAPI
        assert_eq!(pick_source(&sources, 0), Some(0));
        // 额外分段跳过受限源，只在官方上开
        assert_eq!(pick_parallel_source(&sources, 0), Some(1));
        // 官方被禁用后没有可并行的源，而不是把额外分段叠到 BMCLAPI 上
        let mut disabled = sources;
        disabled[1].disabled = true;
        assert_eq!(pick_parallel_source(&disabled, 0), None);
    }

    #[test]
    fn rank_sources_puts_faster_host_first() {
        let task = || DlTask {
            url: "https://a.example/a.jar".into(),
            alt_url: Some("https://b.example/a.jar".into()),
            path: PathBuf::from("a.jar"),
            sha1: None,
            size: 100,
        };
        // b 比 a 快：实测结果在缓存里，rank_sources 应把主备地址对调
        speed_cache().lock().unwrap().insert(
            "a.example|b.example".into(),
            (vec!["b.example".into(), "a.example".into()], Instant::now()),
        );
        let mut tasks = vec![task()];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(rank_sources(&mut tasks));
        assert_eq!(tasks[0].url, "https://b.example/a.jar");
        assert_eq!(tasks[0].alt_url.as_deref(), Some("https://a.example/a.jar"));

        // a 比 b 快：保持原顺序不动
        speed_cache().lock().unwrap().insert(
            "a.example|b.example".into(),
            (vec!["a.example".into(), "b.example".into()], Instant::now()),
        );
        let mut tasks = vec![task()];
        rt.block_on(rank_sources(&mut tasks));
        assert_eq!(tasks[0].url, "https://a.example/a.jar");
        assert_eq!(tasks[0].alt_url.as_deref(), Some("https://b.example/a.jar"));
        speed_cache().lock().unwrap().remove("a.example|b.example");
    }

    #[test]
    fn host_key_ignores_order() {
        assert_eq!(
            host_key("https://maven.minecraftforge.net/a.jar", "https://bmclapi2.bangbang93.com/maven/a.jar"),
            host_key("https://bmclapi2.bangbang93.com/maven/a.jar", "https://maven.minecraftforge.net/a.jar")
        );
    }
}
