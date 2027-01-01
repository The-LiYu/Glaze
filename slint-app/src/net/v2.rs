//! v2 下载引擎：按 PCL 的调度模型实现。
//!
//! 与旧的「固定连接数 + 每块一次 Range 请求」不同，这里的核心是：
//! - 一条连接领到一段连续区间后一直下到段尾，不反复发请求；
//! - 先给每个文件一条连接，实测速度低于动态下限时才把最大的活动段尾部拆出来；
//! - 每个文件记住各下载源的连续失败次数，坏源单独禁用，不牵连整批任务；
//! - 多源任务先实测各源速度，快的当主源（官方和 BMCLAPI 谁快谁上），不写死优先级；
//! - 服务端不认 Range 时，先停掉该文件所有分段并等它们退出，再独占走单连接，
//!   避免多个写入者同时改同一个 `.part`；
//! - BMCLAPI / GitHub 等源按 PCL 的经验不给多连接，避免 403 / 429；
//! - 持续低速不是 1 KB/s 停滞。确认另一源或会话高水位明显更快后才换源；
//!   拼接前核对已同步尾部，对不上或核不成就整份重下，不把未验证字节接上去。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::task::JoinSet;

use crate::report::Emitter;

use super::{
    download_client, download_one_inner, host_of, part_path, read_timeout, rename_with_retry,
    DlTask, Progress,
};
use super::health;

/// 整批下载共用的连接上限，不随文件数放大。
const WORKERS_MAX: usize = 64;
/// 调度节拍：够快跟上速度变化，又不会把 CPU 吃满。
const TICK: Duration = Duration::from_millis(100);
/// 拆分出来的新段至少要有这么大，避免为几 KB 再开一条连接。
const SPLIT_MIN: u64 = 1024 * 1024;
const SMALL_FILE_MAX: u64 = 256 * 1024;
/// 新连接拿走原段尾部的比例（PCL 取 40%）。
const SPLIT_TAIL: f64 = 0.4;
/// 同一段最多发几次请求，超过就整份改单连接。
const SEG_ATTEMPTS: u32 = 6;
/// 一个源连续失败多少次后，在本文件内禁用。
const SOURCE_FAILS: u32 = 5;
/// 动态拆分阈值：实测速度低于它才加连接（PCL 的初始下限）。
const SPEED_FLOOR: u64 = 256 * 1024;
/// BMCLAPI 的请求间隔，避免高频请求被 403 / 429。
const BMCL_GAP: Duration = super::BMCL_REQUEST_GAP;

fn process_slots() -> &'static tokio::sync::Semaphore {
    static SLOTS: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| tokio::sync::Semaphore::new(WORKERS_MAX))
}

fn disk_write_latency() -> &'static AtomicU64 {
    static LATENCY: AtomicU64 = AtomicU64::new(0);
    &LATENCY
}

fn record_disk_write(elapsed: Duration) {
    let sample = elapsed.as_millis().min(1000) as u64;
    let latency = disk_write_latency();
    let mut previous = latency.load(Ordering::Relaxed);
    loop {
        match latency.compare_exchange_weak(previous, (previous * 7 + sample) / 8, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => previous = actual,
        }
    }
}

fn verify_slots() -> &'static tokio::sync::Semaphore {
    static SLOTS: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| tokio::sync::Semaphore::new(4))
}

fn host_slots(url: &str) -> Arc<tokio::sync::Semaphore> {
    type HostSlots = Mutex<HashMap<String, std::sync::Weak<tokio::sync::Semaphore>>>;
    static HOSTS: OnceLock<HostSlots> = OnceLock::new();
    let mut hosts = HOSTS.get_or_init(Default::default).lock().unwrap();
    hosts.retain(|_, slots| slots.strong_count() > 0);
    let host = url_host(url);
    if let Some(slots) = hosts.get(&host).and_then(std::sync::Weak::upgrade) {
        return slots;
    }
    // 小文件实测在 16 个连接时吞吐显著下降。允许单源占满默认的 32 槽。
    let slots = Arc::new(tokio::sync::Semaphore::new(32));
    hosts.insert(host, Arc::downgrade(&slots));
    slots
}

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

fn host_throttles() -> &'static Mutex<HashMap<String, Instant>> {
    static HOSTS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

fn host_available(url: &str) -> bool {
    let mut hosts = host_throttles().lock().unwrap();
    hosts.retain(|_, until| *until > Instant::now());
    hosts.is_empty() || !hosts.contains_key(&url_host(url))
}

fn throttle_host(url: &str, delay: Duration) {
    let now = Instant::now();
    if let Some(until) = now.checked_add(delay) {
        let mut hosts = host_throttles().lock().unwrap();
        let entry = hosts.entry(url_host(url)).or_insert(until);
        *entry = (*entry).max(until);
    }
}

async fn wait_for_host(url: &str) {
    loop {
        let until = {
            let hosts = host_throttles().lock().unwrap();
            if hosts.is_empty() {
                return;
            }
            hosts.get(&url_host(url)).copied()
        };
        match until {
            Some(until) if until > Instant::now() => tokio::time::sleep_until(until.into()).await,
            _ => break,
        }
    }
}

// 预分配文件的长度不代表有效字节数，不能让 v1 当成连续断点使用。
fn v2_part_path(path: &std::path::Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".v2.part");
    PathBuf::from(name)
}

fn resume_path(path: &std::path::Path) -> PathBuf {
    let mut name = v2_part_path(path).into_os_string();
    name.push(".meta");
    PathBuf::from(name)
}

#[derive(Serialize, Deserialize)]
struct ResumeState {
    version: u32,
    size: u64,
    digest: String,
    ranges: Vec<(u64, u64, u64)>,
}

fn load_resume(task: &DlTask) -> Option<Vec<Seg>> {
    let digest = task.digest_identity()?;
    let file = v2_part_path(&task.path);
    let meta = std::fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || crate::mc::install::resource_target::is_reparse(&meta) || meta.len() != task.size {
        return None;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    const LIMIT: u64 = 1024 * 1024;
    std::fs::File::open(resume_path(&task.path)).ok()?.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    let state: ResumeState = serde_json::from_slice(&bytes).ok()?;
    if state.version != 1 || state.size != task.size || !state.digest.eq_ignore_ascii_case(&digest)
        || state.ranges.is_empty()
    {
        return None;
    }
    let mut next = 0;
    let mut segs = Vec::new();
    for (start, end, pos) in state.ranges {
        if start != next || end < start || end >= task.size || pos < start || pos > end + 1 {
            return None;
        }
        segs.push(Seg::new(start, end, pos));
        next = end + 1;
    }
    (next == task.size).then_some(segs)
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

struct HostStat {
    /// 有真实传输后才有值。探测速度另存在 `probe_rates`，不写进这里冒充实测。
    rate: Option<f64>,
    at: Instant,
    /// 302 落点 host。只记归属和日志，不加入下载源。
    final_host: Option<String>,
    /// 请求发出到响应头返回。reqwest 不拆 DNS / TCP / TLS。
    ttfb: Option<Duration>,
    timeouts: u32,
    retries: u32,
    successes: u32,
}

impl HostStat {
    fn new() -> Self {
        Self {
            rate: None,
            at: Instant::now(),
            final_host: None,
            ttfb: None,
            timeouts: 0,
            retries: 0,
            successes: 0,
        }
    }
}

type TransferRates = Mutex<HashMap<String, HostStat>>;

fn transfer_rates() -> &'static TransferRates {
    static RATES: OnceLock<TransferRates> = OnceLock::new();
    RATES.get_or_init(Default::default)
}

type ProbeRates = Mutex<HashMap<String, (f64, Instant)>>;

fn probe_rates() -> &'static ProbeRates {
    static RATES: OnceLock<ProbeRates> = OnceLock::new();
    RATES.get_or_init(Default::default)
}

fn remember_probe(host: &str, bps: f64) {
    if bps <= 0.0 {
        return;
    }
    let Ok(mut rates) = probe_rates().lock() else { return };
    rates.retain(|_, (_, at)| at.elapsed() < SPEED_TTL);
    rates.insert(host.to_string(), (bps, Instant::now()));
}

fn effective_rate(stat: &HostStat) -> f64 {
    let rate = stat.rate.unwrap_or(0.0);
    let penalty = 1.0 + f64::from(stat.timeouts.saturating_add(stat.retries));
    rate / penalty
}

/// 近期真实传输优先于 512 KiB / 1.2 秒探测。都没有则 `None`。
fn host_speed_bps(host: &str) -> Option<u64> {
    if let Ok(rates) = transfer_rates().lock() {
        if let Some(stat) = rates.get(host) {
            if stat.at.elapsed() < SPEED_TTL {
                if let Some(rate) = stat.rate {
                    if rate > 0.0 {
                        return Some(effective_rate(stat) as u64);
                    }
                }
            }
        }
    }
    if let Ok(probes) = probe_rates().lock() {
        if let Some((bps, at)) = probes.get(host) {
            if at.elapsed() < SPEED_TTL && *bps > 0.0 {
                return Some(*bps as u64);
            }
        }
    }
    None
}

/// 下载源与连接统计摘要，最多 16 行；只读缓存，不改调度状态。
pub(crate) fn stats_summary() -> String {
    let mut transfers: Vec<(String, String)> = Vec::new();
    if let Ok(rates) = transfer_rates().lock() {
        for (host, stat) in rates.iter() {
            let rate = stat
                .rate
                .map(|r| format!("{r:.0}B/s"))
                .unwrap_or_else(|| "未知".to_string());
            let final_host = stat.final_host.clone().unwrap_or_else(|| "未知".to_string());
            let ttfb = stat
                .ttfb
                .map(|d| format!("{:.2}s", d.as_secs_f64()))
                .unwrap_or_else(|| "未知".to_string());
            let age = stat.at.elapsed().as_secs_f64();
            transfers.push((
                host.clone(),
                format!(
                    "源 host={host} 平滑速度={rate} 成功={} 超时={} 重试={} 最终主机={final_host} ttfb={ttfb} 距今={age:.0}s",
                    stat.successes, stat.timeouts, stat.retries
                ),
            ));
        }
    }
    transfers.sort_by(|a, b| a.0.cmp(&b.0));
    let mut probes: Vec<(String, String)> = Vec::new();
    if let Ok(rates) = probe_rates().lock() {
        for (host, (bps, at)) in rates.iter() {
            let age = at.elapsed().as_secs_f64();
            probes.push((
                host.clone(),
                format!("探测 host={host} 速度={bps:.0}B/s 距今={age:.0}s"),
            ));
        }
    }
    probes.sort_by(|a, b| a.0.cmp(&b.0));
    let total = transfers.len() + probes.len();
    if total == 0 {
        return String::new();
    }
    const MAX_LINES: usize = 16;
    let limit = if total > MAX_LINES { MAX_LINES - 1 } else { MAX_LINES };
    let mut lines: Vec<String> = Vec::new();
    for (_, line) in transfers.into_iter().chain(probes).take(limit) {
        lines.push(line);
    }
    if total > lines.len() {
        lines.push(format!("另有 {} 条未显示", total - lines.len()));
    }
    lines.join("\n")
}

fn record_transfer(url: &str, bytes: u64, elapsed: Duration) {
    record_transfer_sample(url, bytes, elapsed, None, None);
}

fn record_transfer_sample(
    url: &str,
    bytes: u64,
    elapsed: Duration,
    final_url: Option<&str>,
    ttfb: Option<Duration>,
) {
    if bytes < 64 * 1024 || elapsed < Duration::from_millis(20) {
        return;
    }
    let Ok(mut rates) = transfer_rates().lock() else { return };
    rates.retain(|_, stat| stat.at.elapsed() < SPEED_TTL);
    let host = url_host(url);
    if rates.len() >= 128 && !rates.contains_key(&host) {
        if let Some(key) = rates.iter().min_by_key(|(_, stat)| stat.at).map(|(key, _)| key.clone()) {
            rates.remove(&key);
        }
    }
    let measured = bytes as f64 / elapsed.as_secs_f64();
    let final_host = final_url.and_then(host_of).filter(|h| h != &host);
    let stat = rates.entry(host.clone()).or_insert_with(HostStat::new);
    let rate = stat.rate.map_or(measured, |old| old * 0.75 + measured * 0.25);
    let log_redirect = final_host.is_some() && stat.final_host != final_host;
    stat.rate = Some(rate);
    stat.at = Instant::now();
    if stat.ttfb.is_none() {
        stat.ttfb = ttfb;
    }
    if log_redirect {
        if let Some(final_host) = final_host.as_deref() {
            crate::log_info!(
                "[download] 重定向落点 {host} → {final_host}（只记归属，不加入下载源）"
            );
        }
        stat.final_host = final_host;
    }
}

enum SourceOutcome {
    Success,
    Timeout,
    Retry,
}

fn note_source_outcome(url: &str, kind: SourceOutcome) {
    let Ok(mut rates) = transfer_rates().lock() else { return };
    let stat = rates.entry(url_host(url)).or_insert_with(HostStat::new);
    match kind {
        SourceOutcome::Success => stat.successes = stat.successes.saturating_add(1),
        SourceOutcome::Timeout => stat.timeouts = stat.timeouts.saturating_add(1),
        SourceOutcome::Retry => stat.retries = stat.retries.saturating_add(1),
    }
}

fn note_response_meta(url: &str, final_url: &str, ttfb: Duration) {
    let Ok(mut rates) = transfer_rates().lock() else { return };
    let host = url_host(url);
    let final_host = host_of(final_url).filter(|item| item != &host);
    let stat = rates.entry(host.clone()).or_insert_with(HostStat::new);
    if stat.ttfb.is_none() {
        stat.ttfb = Some(ttfb);
    }
    if final_host.is_some() && stat.final_host != final_host {
        if let Some(final_host) = final_host.as_deref() {
            crate::log_info!(
                "[download] 重定向落点 {host} → {final_host}（只记归属，不加入下载源）"
            );
        }
        stat.final_host = final_host;
    }
}

/// 已有近期真实样本时，用它覆盖探测顺序。没有真实样本就返回 `None`，探测缓存照旧。
fn order_from_real_rates(urls: &[String], probe_order: Option<&[String]>) -> Option<Vec<String>> {
    let rates = transfer_rates().lock().ok()?;
    let any_real = urls.iter().any(|url| {
        rates.get(&url_host(url)).is_some_and(|stat| {
            stat.at.elapsed() < SPEED_TTL && stat.rate.unwrap_or(0.0) > 0.0
        })
    });
    if !any_real {
        return None;
    }
    drop(rates);
    let mut ranked: Vec<(usize, String)> = urls.iter().enumerate().map(|(i, url)| (i, url_host(url))).collect();
    ranked.sort_by(|a, b| prefer_host(&a.1, &b.1, probe_order).then(a.0.cmp(&b.0)));
    Some(ranked.into_iter().map(|(_, host)| host).collect())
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
async fn probe_speed(url: &str, prog: Option<&Progress>) -> f64 {
    let started = Instant::now();
    let Ok(Ok(resp)) = tokio::time::timeout(PROBE_TIME, async {
        download_client(url)
            .await
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header("Range", format!("bytes=0-{}", PROBE_BYTES - 1))
            .send()
            .await
    }).await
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
    if let Some(prog) = prog {
        prog.probe_bytes.fetch_add(got, Ordering::Relaxed);
    }
    got as f64 / started.elapsed().as_secs_f64().max(0.001)
}

/// 同一组源的 host 优先顺序：有近期真实传输就覆盖探测缓存，否则用没过期的缓存，再否则并发测速。
/// 速度一样（包括都失败）时保持原来的先后，即用户设置的主源在前。
async fn host_order(key: &str, urls: &[String], prog: Option<&Progress>) -> Vec<String> {
    let cached = speed_cache().lock().ok().and_then(|cache| {
        cache.get(key).filter(|(_, at)| at.elapsed() < SPEED_TTL).map(|(order, _)| order.clone())
    });
    if let Some(order) = order_from_real_rates(urls, cached.as_deref()) {
        return order;
    }
    if let Some(order) = cached {
        return order;
    }
    let mut futs = FuturesUnordered::new();
    for url in urls {
        let url = url.clone();
        futs.push(async move {
            let host = url_host(&url);
            (host, probe_speed(&url, prog).await)
        });
    }
    let mut measured: Vec<(String, f64)> = Vec::new();
    while let Some(item) = futs.next().await {
        measured.push(item);
    }
    measured.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (host, speed) in &measured {
        remember_probe(host, *speed);
    }
    let any_ok = measured.iter().any(|(_, s)| *s > 0.0);
    let order: Vec<String> = measured.into_iter().map(|(h, _)| h).collect();
    if any_ok {
        if let Ok(mut cache) = speed_cache().lock() {
            cache.retain(|_, (_, at)| at.elapsed() < SPEED_TTL);
            if cache.len() >= 128 && !cache.contains_key(key) {
                if let Some(oldest) = cache.iter().min_by_key(|(_, (_, at))| *at).map(|(key, _)| key.clone()) {
                    cache.remove(&oldest);
                }
            }
            cache.insert(key.to_string(), (order.clone(), Instant::now()));
        }
    }
    order
}

/// 给带备用源的下载任务按实测速度排个优先顺序（快的当主地址，慢的退作备用）。
/// 同一组 host 只测一次：取这组里最大的文件做代表，测速更准。
async fn rank_sources(tasks: &mut [DlTask], prog: Option<&Progress>) {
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
    let orders = futures_util::stream::iter(groups.into_iter().map(|(key, (idx, _))| {
        let t = &tasks[idx];
        let mut urls = vec![t.url.clone()];
        if let Some(alt) = &t.alt_url {
            urls.push(alt.clone());
        }
        async move {
            let order = host_order(&key, &urls, prog).await;
            (key, order)
        }
    })).buffer_unordered(4).collect::<HashMap<_, _>>().await;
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
    matches!(status.as_u16(), 401 | 403 | 404 | 410)
}

/// 解析并检查实际响应的区间及完整文件大小。
pub(super) fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (start.parse().ok()?, end.parse().ok()?, total.parse().ok()?);
    (start <= end && end < total).then_some((start, end, total))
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
    start: u64,
    end: Arc<AtomicU64>,
    pos: Arc<AtomicU64>,
    confirmed: Arc<AtomicU64>,
    got_data: Arc<AtomicBool>,
    attempts: u32,
    free: bool,
    done: bool,
    not_before: Option<Instant>,
}

impl Seg {
    fn new(start: u64, end: u64, pos: u64) -> Self {
        Self {
            start,
            end: Arc::new(AtomicU64::new(end)),
            pos: Arc::new(AtomicU64::new(pos)),
            confirmed: Arc::new(AtomicU64::new(pos)),
            got_data: Arc::new(AtomicBool::new(pos > start)),
            attempts: 0,
            free: true,
            done: pos > end,
            not_before: None,
        }
    }
}

fn active_targets() -> &'static Mutex<std::collections::HashSet<PathBuf>> {
    static TARGETS: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    TARGETS.get_or_init(Default::default)
}

struct TargetReservation(PathBuf);

impl TargetReservation {
    fn acquire(path: &std::path::Path) -> Result<Self, String> {
        let normalized: PathBuf = path.components().collect();
        #[cfg(windows)]
        let normalized = PathBuf::from(normalized.to_string_lossy().to_lowercase());
        if !active_targets().lock().unwrap().insert(normalized.clone()) {
            return Err(format!("另一个下载批次正在写入：{}", path.display()));
        }
        Ok(Self(normalized))
    }
}

impl Drop for TargetReservation {
    fn drop(&mut self) {
        active_targets().lock().unwrap().remove(&self.0);
    }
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
    stream_verified: AtomicBool,
    done: AtomicBool,
    failed: Mutex<Option<String>>,
    /// 本文件经分段写进磁盘、已计入进度的字节
    counted: AtomicU64,
    active: AtomicUsize,
    no_split: AtomicBool,
    unknown: bool,
    last_checkpoint: Mutex<(Instant, u64)>,
    reservation: Mutex<Option<Arc<TargetReservation>>>,
    /// 本文件已经因持续低速换源的次数。到上限后不再换。
    slow_switches: AtomicU32,
    suppress_slow_switch: AtomicBool,
    switching: AtomicBool,
    switch_decided: AtomicBool,
    switch_src: AtomicUsize,
    /// 在飞时不重排 `sources`，没开始的段按这份下标顺序选源。
    source_pref: Mutex<Option<Vec<usize>>>,
    slow_logged: AtomicBool,
    /// 本任务开始时间与最近一次使用的源、重试/换源计数，供安装任务日志使用。
    started_at: Instant,
    used_source: Mutex<String>,
    retries: AtomicU32,
}

impl Job {
    fn from_task(task: DlTask) -> Result<Arc<Self>, String> {
        super::check_download_size(task.size)?;
        let reservation = TargetReservation::acquire(&task.path)?;
        let unknown = task.size == 0;
        let urls = task.urls();
        let sources = urls.into_iter().map(|url| Source {
            bmclapi: is_bmclapi(&url),
            url,
            disabled: false,
            fails: 0,
        }).collect();
        let job = Self::new(task, sources, unknown);
        *job.reservation.lock().unwrap() = Some(Arc::new(reservation));
        Ok(Arc::new(job))
    }

    fn new(task: DlTask, sources: Vec<Source>, unknown: bool) -> Self {
        let size = task.size;
        let primary_restricted = sources.first().map(|s| is_restricted(&s.url)).unwrap_or(true);
        // BMCLAPI / GitHub 这种受限源当主源时不拆段（拆出来的段也没别的好源可用）；
        // 主源不限流（比如官方）时才拆，额外分段也只用不限流的源。
        let can_parallel = sources.iter().any(|s| !is_restricted(&s.url));
        let no_split = unknown || size < SPLIT_MIN || primary_restricted || !can_parallel;
        let single = unknown || size < SMALL_FILE_MAX;
        let resumed = if !unknown && size >= 8 * 1024 * 1024 && task.has_digest() {
            load_resume(&task)
        } else {
            None
        };
        let started = resumed.is_some();
        let segs = if single {
            Vec::new()
        } else if let Some(segs) = resumed {
            segs
        } else {
            vec![Seg::new(0, size.saturating_sub(1), 0)]
        };
        let counted = segs.iter().map(|s| s.pos.load(Ordering::Relaxed) - s.start).sum();
        Self {
            task,
            sources: Mutex::new(sources),
            segs: Mutex::new(segs),
            single: AtomicBool::new(single),
            single_started: AtomicBool::new(false),
            started: AtomicBool::new(started),
            finalizing: AtomicBool::new(false),
            stream_verified: AtomicBool::new(false),
            done: AtomicBool::new(false),
            failed: Mutex::new(None),
            counted: AtomicU64::new(counted),
            active: AtomicUsize::new(0),
            no_split: AtomicBool::new(no_split),
            unknown,
            last_checkpoint: Mutex::new((Instant::now(), counted)),
            reservation: Mutex::new(None),
            slow_switches: AtomicU32::new(0),
            suppress_slow_switch: AtomicBool::new(false),
            switching: AtomicBool::new(false),
            switch_decided: AtomicBool::new(false),
            switch_src: AtomicUsize::new(0),
            source_pref: Mutex::new(None),
            slow_logged: AtomicBool::new(false),
            started_at: Instant::now(),
            used_source: Mutex::new(String::new()),
            retries: AtomicU32::new(0),
        }
    }

    fn note_source(&self, url: &str) {
        if let Ok(mut used) = self.used_source.lock() {
            *used = url.to_string();
        }
    }

    fn source_for_log(&self) -> String {
        let used = self.used_source.lock().ok().map(|s| s.clone()).unwrap_or_default();
        if !used.trim().is_empty() {
            return used;
        }
        self.task.urls().into_iter().next().unwrap_or_default()
    }

    fn note_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    fn failed(&self) -> Option<String> {
        self.failed.lock().ok().and_then(|g| g.clone())
    }

    fn refresh_source_order(&self) {
        let Some(alt) = &self.task.alt_url else { return };
        let key = host_key(&self.task.url, alt);
        let probe_order = speed_cache().lock().ok().and_then(|cache| {
            cache.get(&key).filter(|(_, at)| at.elapsed() < SPEED_TTL).map(|(order, _)| order.clone())
        });
        let Ok(sources) = self.sources.lock() else { return };
        if sources.len() < 2 {
            return;
        }
        let any_measured = sources.iter().any(|source| host_speed_bps(&url_host(&source.url)).is_some());
        if !any_measured && probe_order.is_none() {
            return;
        }
        drop(sources);
        let in_flight = self.active.load(Ordering::Relaxed) > 0;
        if in_flight {
            // 在飞的段已经记下 src 下标，不能重排 sources。没开始的段用这份顺序。
            let Ok(sources) = self.sources.lock() else { return };
            let mut idx: Vec<usize> = (0..sources.len()).collect();
            idx.sort_by(|&a, &b| {
                prefer_url(&sources[a].url, &sources[b].url, probe_order.as_deref())
            });
            drop(sources);
            if let Ok(mut pref) = self.source_pref.lock() {
                *pref = Some(idx);
            }
            return;
        }
        let Ok(mut sources) = self.sources.lock() else { return };
        sources.sort_by(|a, b| prefer_url(&a.url, &b.url, probe_order.as_deref()));
        let restricted = sources.first().is_none_or(|s| is_restricted(&s.url));
        self.no_split.store(self.unknown || self.task.size < SPLIT_MIN || restricted, Ordering::Relaxed);
        drop(sources);
        if let Ok(mut pref) = self.source_pref.lock() {
            *pref = None;
        }
    }

    fn fail(&self, msg: String) {
        if let Ok(mut slot) = self.failed.lock() {
            if slot.is_none() {
                *slot = Some(msg);
            }
        }
    }

    fn checkpoint(&self, force: bool) {
        let Some(digest) = self.task.digest_identity() else { return };
        if self.task.size < 8 * 1024 * 1024 || self.single.load(Ordering::Relaxed)
            || !self.started.load(Ordering::Relaxed) || self.finalizing.load(Ordering::Relaxed)
            || self.done.load(Ordering::Relaxed) || self.switching.load(Ordering::Relaxed)
        {
            return;
        }
        let Ok(segs) = self.segs.lock() else { return };
        let mut ranges: Vec<_> = segs.iter().map(|s| {
            let end = s.end.load(Ordering::Relaxed);
            (s.start, end, s.confirmed.load(Ordering::Acquire).min(end + 1))
        }).collect();
        ranges.sort_unstable_by_key(|r| r.0);
        let bytes: u64 = ranges.iter().map(|(s, _, p)| p - s).sum();
        let Ok(mut checkpoint) = self.last_checkpoint.lock() else { return };
        if bytes == checkpoint.1 || (!force && bytes.saturating_sub(checkpoint.1) < 8 * 1024 * 1024
            && checkpoint.0.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        let state = ResumeState { version: 1, size: self.task.size, digest, ranges };
        let path = resume_path(&self.task.path);
        let result = serde_json::to_vec(&state)
            .map_err(std::io::Error::from)
            .and_then(|bytes| crate::mc::install::safe_fs::write_atomic(&path, &bytes));
        if let Err(e) = result {
            crate::log_warn!("保存下载断点失败：{e}");
        } else {
            *checkpoint = (Instant::now(), bytes);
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
        if !sources[i].disabled && host_available(&sources[i].url) && allow(&sources[i]) {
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

fn prefer_url(a: &str, b: &str, probe_order: Option<&[String]>) -> std::cmp::Ordering {
    prefer_host(&url_host(a), &url_host(b), probe_order)
}

/// 两边都有数字时，真实传输覆盖探测。只有一边有数字时：快于 `SPEED_FLOOR` 可以压过未测主机；
/// 慢于下限的实测不能插到探测顺序更靠前、但还没有数字的主机前面。
fn prefer_host(a: &str, b: &str, probe_order: Option<&[String]>) -> std::cmp::Ordering {
    match (host_speed_bps(a), host_speed_bps(b)) {
        (Some(a_bps), Some(b_bps)) => b_bps.cmp(&a_bps),
        (None, None) => probe_pos(a, probe_order).cmp(&probe_pos(b, probe_order)),
        (Some(speed), None) => prefer_measured(speed, a, b, probe_order),
        (None, Some(speed)) => prefer_measured(speed, b, a, probe_order).reverse(),
    }
}

fn prefer_measured(speed: u64, measured: &str, other: &str, probe_order: Option<&[String]>) -> std::cmp::Ordering {
    if speed >= SPEED_FLOOR {
        return std::cmp::Ordering::Less;
    }
    if probe_pos(other, probe_order) < probe_pos(measured, probe_order) {
        return std::cmp::Ordering::Greater;
    }
    // 已经慢到 64 KiB/s 以下的主机不能继续当首选，哪怕探测顺序把它排在前面。
    // 否则官方 Forge Maven 一次突发测速之后，后续库还会钉在已经卡死的源上。
    if speed < health::DEFAULT_LARGE_FLOOR {
        return std::cmp::Ordering::Greater;
    }
    std::cmp::Ordering::Less
}

fn probe_pos(host: &str, probe_order: Option<&[String]>) -> usize {
    probe_order.and_then(|order| order.iter().position(|item| item == host)).unwrap_or(usize::MAX)
}

fn pick_pref(sources: &[Source], pref: &[usize], attempt: u32, allow: impl Fn(&Source) -> bool) -> Option<usize> {
    let n = pref.len();
    if n == 0 {
        return None;
    }
    for k in 0..n {
        let i = pref[(attempt as usize + k) % n];
        if sources.get(i).is_some_and(|s| !s.disabled && host_available(&s.url) && allow(s)) {
            return Some(i);
        }
    }
    None
}

/// 全局速度采样：加权平均，和 PCL 的显示速度一致。
struct Speed {
    last_bytes: u64,
    last_at: Instant,
    samples: VecDeque<u64>,
    rate: u64,
}

impl Speed {
    fn new(bytes: u64) -> Self {
        Self {
            last_bytes: bytes,
            last_at: Instant::now(),
            samples: VecDeque::new(),
            rate: 0,
        }
    }

    fn sample(&mut self, bytes: u64) -> u64 {
        let now = Instant::now();
        if now.duration_since(self.last_at) < TICK {
            return self.rate;
        }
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
        self.rate = sum.checked_div(div).unwrap_or(0);
        self.rate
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
    Missing(String),
    Throttled(Duration),
    Retry(String),
    /// 持续低速，且分类器允许换源。不是硬失败，不把段重试次数耗进单连接回退。
    SustainedSlow,
}

enum FinalErr {
    Hash,
    Rename(String),
}

enum Ev {
    Prepared(DlTask),
    Incoming {
        item: Option<(DlTask, bool)>,
        permit: tokio::sync::OwnedSemaphorePermit,
    },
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
    Overlap {
        job: usize,
        slow_src: usize,
        verdict: health::OverlapVerdict,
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
    confirmed: Arc<AtomicU64>,
    got_data: Arc<AtomicBool>,
    job: Arc<Job>,
    prog: Progress,
    stop: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::UnboundedSender<Ev>,
    high_water: Arc<AtomicU64>,
}

fn try_consume_switch(job: &Job) -> bool {
    let cap = health::HealthConfig::default().slow_switch_cap;
    let mut cur = job.slow_switches.load(Ordering::SeqCst);
    loop {
        if cur >= cap {
            return false;
        }
        match job.slow_switches.compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                job.note_retry();
                return true;
            }
            Err(actual) => cur = actual,
        }
    }
}

fn refund_attempt(job: &Job, seg_idx: usize) {
    let Ok(mut segs) = job.segs.lock() else { return };
    if let Some(seg) = segs.get_mut(seg_idx) {
        if seg.attempts > 0 {
            seg.attempts -= 1;
        }
    }
}

fn rewind_seg_to_confirmed(job: &Job, seg_idx: usize) {
    let Ok(mut segs) = job.segs.lock() else { return };
    if let Some(seg) = segs.get_mut(seg_idx) {
        let confirmed = seg.confirmed.load(Ordering::Acquire);
        seg.pos.store(confirmed, Ordering::SeqCst);
        let end = seg.end.load(Ordering::SeqCst);
        seg.done = confirmed > end;
    }
}

fn unflushed_bytes(job: &Job) -> u64 {
    let Ok(segs) = job.segs.lock() else { return 0 };
    segs.iter().map(|seg| {
        seg.pos.load(Ordering::SeqCst).saturating_sub(seg.confirmed.load(Ordering::Acquire))
    }).sum()
}

fn unflushed_seg_bytes(job: &Job, seg_idx: usize) -> u64 {
    let Ok(segs) = job.segs.lock() else { return 0 };
    segs.get(seg_idx).map(|seg| {
        seg.pos.load(Ordering::SeqCst).saturating_sub(seg.confirmed.load(Ordering::Acquire))
    }).unwrap_or(0)
}

/// 回退到已确认偏移前，先把未刷盘字节从进度里减掉。
/// 否则下一次从确认点重下会把同一段再计一次，`discard_bytes` 再减就可能下溢。
fn discard_counted(job: &Job, prog: &Progress, extra: u64) {
    if extra == 0 {
        return;
    }
    let counted = job.counted.load(Ordering::SeqCst);
    let take = extra.min(counted);
    if take == 0 {
        return;
    }
    job.counted.fetch_sub(take, Ordering::SeqCst);
    let done = prog.bytes_done.load(Ordering::Relaxed);
    prog.discard_bytes(take.min(done));
}

fn discard_unflushed(job: &Job, prog: &Progress) {
    discard_counted(job, prog, unflushed_bytes(job));
}

fn rewind_all_to_confirmed(job: &Job) {
    let Ok(mut segs) = job.segs.lock() else { return };
    for seg in segs.iter_mut() {
        let confirmed = seg.confirmed.load(Ordering::Acquire);
        seg.pos.store(confirmed, Ordering::SeqCst);
        seg.free = true;
        let end = seg.end.load(Ordering::SeqCst);
        seg.done = confirmed > end;
    }
}

fn confirmed_prefix(job: &Job) -> u64 {
    let Ok(segs) = job.segs.lock() else { return 0 };
    let mut ranges: Vec<(u64, u64)> = segs.iter().map(|seg| {
        let end = seg.end.load(Ordering::Relaxed);
        let confirmed = seg.confirmed.load(Ordering::Acquire).min(end.saturating_add(1));
        (seg.start, confirmed)
    }).collect();
    ranges.sort_unstable_by_key(|range| range.0);
    let mut prefix = 0u64;
    for (start, confirmed) in ranges {
        if start != prefix || confirmed < start {
            break;
        }
        prefix = confirmed;
        if confirmed == start {
            break;
        }
    }
    prefix
}

fn pick_alternate(sources: &[Source], slow_src: usize) -> Option<usize> {
    let slow_host = sources.get(slow_src).map(|s| url_host(&s.url)).unwrap_or_default();
    let mut best: Option<(usize, u64)> = None;
    for (i, source) in sources.iter().enumerate() {
        if i == slow_src || source.disabled || !host_available(&source.url) {
            continue;
        }
        if url_host(&source.url) == slow_host {
            continue;
        }
        let bps = host_speed_bps(&url_host(&source.url)).unwrap_or(0);
        if best.map(|(_, prev)| bps > prev).unwrap_or(true) {
            best = Some((i, bps));
        }
    }
    best.map(|(i, _)| i)
}

fn faster_alternate_bps(job: &Job, current_url: &str) -> Option<u64> {
    let Ok(sources) = job.sources.lock() else { return None };
    let current = url_host(current_url);
    let mut best = 0u64;
    for source in sources.iter() {
        if source.disabled {
            continue;
        }
        let host = url_host(&source.url);
        if host == current {
            continue;
        }
        if let Some(bps) = host_speed_bps(&host) {
            best = best.max(bps);
        }
    }
    (best > 0).then_some(best)
}

fn slow_switch_ready(run: &SegRun, samples: &[health::Obs]) -> bool {
    if run.job.suppress_slow_switch.load(Ordering::Relaxed)
        || run.job.switching.load(Ordering::Relaxed)
        || run.job.task.size < SMALL_FILE_MAX
    {
        return false;
    }
    let cfg = health::HealthConfig {
        small_file_max: SMALL_FILE_MAX,
        ..health::HealthConfig::default()
    };
    let verdict = health::classify(&health::HealthInput {
        cfg: &cfg,
        file_size: run.job.task.size,
        samples,
        signal: health::Signal::None,
        alternate_bps: faster_alternate_bps(&run.job, &run.url),
        high_water: run.high_water.load(Ordering::Relaxed),
        slow_switches: run.job.slow_switches.load(Ordering::Relaxed),
    });
    if verdict.health == health::Health::SustainedSlow
        && run.job.slow_logged.compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        crate::log_warn!("[download] 持续低速：{}", run.job.task.path.display());
        crate::install_log::diagnostic("持续低速");
    }
    verdict.switch_allowed
}

fn prune_health_samples(samples: &mut Vec<health::Obs>) {
    let cfg = health::HealthConfig::default();
    let Some(end) = samples.last().map(|sample| sample.at) else { return };
    let cutoff = end.saturating_sub(cfg.sustain.saturating_add(cfg.window));
    let mut drop_n = 0;
    while drop_n + 1 < samples.len() && samples[drop_n + 1].at < cutoff {
        drop_n += 1;
    }
    if drop_n > 0 {
        samples.drain(0..drop_n);
    }
}

async fn compare_overlap(
    part: PathBuf,
    alt_url: String,
    file_size: u64,
    prefix: u64,
    prog: Progress,
    stop: Arc<AtomicBool>,
    not_before: Instant,
) -> health::OverlapVerdict {
    if prog.cancelled() || stop.load(Ordering::Relaxed) {
        return health::OverlapVerdict::Unverified;
    }
    let Some(tail) = health::overlap_tail_len(prefix) else {
        return health::OverlapVerdict::Unverified;
    };
    let from = prefix - tail;
    if not_before > Instant::now() {
        tokio::time::sleep_until(not_before.into()).await;
    }
    wait_for_host(&alt_url).await;
    if prog.cancelled() || stop.load(Ordering::Relaxed) {
        return health::OverlapVerdict::Unverified;
    }
    let host = host_slots(&alt_url);
    let _host_slot = host.acquire().await.expect("主机下载连接池不会关闭");
    let _slot = process_slots().acquire().await.expect("进程下载连接池不会关闭");
    if prog.cancelled() || stop.load(Ordering::Relaxed) {
        return health::OverlapVerdict::Unverified;
    }
    let local = match read_exact_range(&part, from, tail).await {
        Ok(bytes) => bytes,
        Err(()) => return health::OverlapVerdict::Unverified,
    };
    // 重叠请求复用现有客户端。读到的字节只用来比较，不写入临时文件。
    let client = download_client(&alt_url).await;
    let request = client.get(&alt_url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header("Range", format!("bytes={from}-{}", prefix - 1));
    let resp = match tokio::time::timeout(read_timeout(0), request.send()).await {
        Ok(Ok(resp)) => resp,
        _ => return health::OverlapVerdict::Unverified,
    };
    let status = resp.status();
    // 有些镜像忽略 Range 并返回 HTTP 200 整文件。此时不拼接，
    // 但有可信摘要的任务可以直接从快速镜像整份重下，而不是退回卡住的旧源。
    if status == reqwest::StatusCode::OK && resp.content_length().is_none_or(|len| len == file_size) {
        return health::OverlapVerdict::WholeFileOnly;
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return health::OverlapVerdict::Unverified;
    }
    let actual = resp.headers().get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(content_range);
    if actual != Some((from, prefix - 1, file_size)) || resp.content_length().is_some_and(|len| len != tail) {
        return health::OverlapVerdict::Unverified;
    }
    let remote = match read_overlap_body(resp, tail, &prog, &stop).await {
        Ok(bytes) => bytes,
        Err(()) => return health::OverlapVerdict::Unverified,
    };
    health::overlap_verdict(prefix, &local, Ok(&remote))
}

async fn read_exact_range(path: &std::path::Path, from: u64, len: u64) -> Result<Vec<u8>, ()> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await.map_err(|_| ())?;
    file.seek(std::io::SeekFrom::Start(from)).await.map_err(|_| ())?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).await.map_err(|_| ())?;
    Ok(buf)
}

async fn read_overlap_body(
    resp: reqwest::Response,
    len: u64,
    prog: &Progress,
    stop: &AtomicBool,
) -> Result<Vec<u8>, ()> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::with_capacity(len as usize);
    let deadline = Instant::now() + read_timeout(0);
    while (buf.len() as u64) < len {
        if prog.cancelled() || stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let next = tokio::time::timeout(left, stream.next()).await.map_err(|_| ())?;
        let Some(chunk) = next else { return Err(()); };
        let chunk = chunk.map_err(|_| ())?;
        let need = (len as usize) - buf.len();
        let take = chunk.len().min(need);
        buf.extend_from_slice(&chunk[..take]);
    }
    Ok(buf)
}

async fn seg_worker(run: SegRun) {
    let host = host_slots(&run.url);
    let _host_slot = host.acquire().await.expect("主机下载连接池不会关闭");
    let _slot = process_slots().acquire().await.expect("进程下载连接池不会关闭");
    let mut pos = run.pos.load(Ordering::Relaxed);
    let initial = pos;
    let started = Instant::now();
    let mut got = run.got_data.load(Ordering::Relaxed);
    let result = fetch_segment(&run, &mut pos, &mut got).await;
    if matches!(result, SegResult::Done) {
        record_transfer(&run.url, pos.saturating_sub(initial), started.elapsed());
        note_source_outcome(&run.url, SourceOutcome::Success);
    } else if let SegResult::Retry(ref msg) = result {
        let kind = if health::signal_from_failure(msg) == health::Signal::Timeout {
            SourceOutcome::Timeout
        } else {
            SourceOutcome::Retry
        };
        note_source_outcome(&run.url, kind);
    } else if matches!(result, SegResult::SustainedSlow) {
        note_source_outcome(&run.url, SourceOutcome::Retry);
    }
    let _ = run.tx.send(Ev::Seg {
        job: run.job_idx,
        seg: run.seg_idx,
        src: run.src,
        pos,
        got_data: got,
        result,
    });
}

/// 小文件在已知大小的有界缓冲中接收并校验，随后一次性写入及提交。
/// 每个活跃连接最多额外占用 256 KiB，避免多个异步磁盘操作的调度开销。
async fn download_small(task: &DlTask, prog: &Progress, reservation: Option<Arc<TargetReservation>>) -> Result<(), String> {
    let urls = task.urls();
    let mut last_err = String::new();
    let mut missing_sources = std::collections::HashSet::new();
    for attempt in 0..urls.len().max(4) {
        prog.ensure_not_cancelled()?;
        let url = &urls[attempt % urls.len()];
        if missing_sources.contains(url) {
            continue;
        }
        wait_for_host(url).await;
        let response = download_client(url).await.get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send().await;
        let resp = match response {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                let status = resp.status();
                last_err = format!("HTTP {status}");
                if matches!(status.as_u16(), 404 | 410) {
                    missing_sources.insert(url.clone());
                    if missing_sources.len() == urls.len() {
                        return Err(format!("下载源均不存在：{}（{last_err}）", task.path.display()));
                    }
                    continue;
                }
                let delay = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    let delay = super::retry_after(resp.headers(), Duration::from_secs(2)).max(Duration::from_secs(1));
                    throttle_host(url, delay);
                    delay
                } else {
                    Duration::from_millis(200 * (attempt as u64 + 1))
                };
                tokio::time::sleep(delay).await;
                continue;
            }
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
                continue;
            }
        };
        if (url.starts_with("https://") && resp.url().scheme() != "https")
            || super::response_size(resp.status(), super::response_range(&resp), resp.content_length(), 0, task.size).is_none()
        {
            last_err = "响应区间或长度不符".into();
            continue;
        }
        let mut data = Vec::with_capacity(task.size as usize);
        let mut stream = resp.bytes_stream();
        let mut complete = true;
        loop {
            prog.ensure_not_cancelled()?;
            let next = tokio::time::timeout(read_timeout(attempt as u64), stream.next()).await;
            match next {
                Ok(Some(Ok(bytes))) => {
                    prog.add_network_bytes(bytes.len() as u64);
                    if attempt > 0 {
                        prog.retry_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    }
                    if data.len() as u64 + bytes.len() as u64 > task.size {
                        complete = false;
                        break;
                    }
                    data.extend_from_slice(&bytes);
                }
                Ok(None) => break,
                _ => {
                    complete = false;
                    break;
                }
            }
        }
        if !complete || data.len() as u64 != task.size {
            last_err = "下载内容大小不符".into();
            continue;
        }
        let valid = task.sha1.as_ref().is_none_or(|expected| {
            format!("{:x}", Sha1::digest(&data)).eq_ignore_ascii_case(expected)
        }) && task.sha512.as_ref().is_none_or(|expected| {
            format!("{:x}", sha2::Sha512::digest(&data)).eq_ignore_ascii_case(expected)
        });
        if !valid {
            last_err = "哈希校验失败".into();
            continue;
        }
        prog.ensure_not_cancelled()?;
        let path = task.path.clone();
        let part = v2_part_path(&path);
        let disk_started = Instant::now();
        let reservation = reservation.clone();
        let renamed = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
            let _reservation = reservation;
            if let Some(parent) = path.parent() {
                if !parent.is_dir() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            use std::io::Write;
            let mut file = super::open_part(&part, true, false)?;
            file.write_all(&data)?;
            drop(file);
            Ok(std::fs::rename(&part, &path).is_ok())
        }).await.map_err(|e| e.to_string())?
            .map_err(|e| format!("写入失败：{e}"))?;
        record_disk_write(disk_started.elapsed());
        if !renamed {
            rename_with_retry(&v2_part_path(&task.path), &task.path).await?;
        }
        prog.add_bytes(task.size);
        prog.add_done_file();
        return Ok(());
    }
    Err(format!("下载 {} 失败：{last_err}", task.path.display()))
}


fn job_has_other_source(job: &Job, current: &str) -> bool {
    let Ok(sources) = job.sources.lock() else { return false };
    let host = url_host(current);
    sources.iter().any(|source| !source.disabled && url_host(&source.url) != host)
}

async fn fetch_segment(run: &SegRun, pos: &mut u64, got: &mut bool) -> SegResult {
    use std::io::SeekFrom;
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let mut file = match super::open_part(&run.part, false, false) {
        Ok(f) => tokio::fs::File::from_std(f),
        Err(e) => return SegResult::Retry(format!("写入失败：{e}")),
    };
    let resumable = run.job.task.size >= 8 * 1024 * 1024 && run.job.task.has_digest();
    let mut last_sync = Instant::now();
    if let Err(e) = file.seek(SeekFrom::Start(*pos)).await {
        return SegResult::Retry(format!("定位失败：{e}"));
    }
    let mut file = tokio::io::BufWriter::with_capacity(super::DOWNLOAD_WRITE_BUFFER, file);
    let end = run.end.load(Ordering::Relaxed);
    if *pos > end {
        return SegResult::Done;
    }
    // 和 PCL 的首线程一样：整份文件请求不带 Range，避免不认识 Range 的源（BMCLAPI 跳转的
    // 高校镜像）回 200 后被误判成「不支持分段」再整份重下一次
    let full_range = *pos == 0 && end + 1 == run.job.task.size;
    let verify_inline = full_range && run.job.no_split.load(Ordering::Relaxed)
        && !(run.job.task.sha1.is_some() && run.job.task.sha512.is_some());
    let mut hash = (verify_inline && run.job.task.sha1.is_some()).then(Sha1::new);
    let mut hash512 = (verify_inline && run.job.task.sha1.is_none() && run.job.task.sha512.is_some())
        .then(sha2::Sha512::new);
    let req_started = Instant::now();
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
    if matches!(status.as_u16(), 404 | 410) {
        return SegResult::Missing(format!("HTTP {status}"));
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return SegResult::Throttled(super::retry_after(resp.headers(), Duration::from_secs(2)).max(Duration::from_secs(1)));
    }
    if run.url.starts_with("https://") && resp.url().scheme() != "https" {
        return SegResult::BadSource("下载地址发生 HTTPS 降级".into());
    }
    if full_range {
        if super::response_size(status, super::response_range(&resp), resp.content_length(), 0, run.job.task.size).is_none() {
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
        let actual_range = super::response_range(&resp);
        if actual_range != Some((*pos, end, run.job.task.size)) {
            return SegResult::NoRange;
        }
        // 和 PCL 一样核对返回的分段长度：Content-Length 不等于请求区间说明源没按 Range 给数据
        let want_len = end - *pos + 1;
        if let Some(len) = resp.content_length() {
            if len != want_len {
                return SegResult::NoRange;
            }
        }
    }

    // TTFB 取到响应头为止。reqwest 不把 DNS / TCP / TLS 分开，也不另给首字节时刻。
    let ttfb = req_started.elapsed();
    let final_url = resp.url().to_string();
    note_response_meta(&run.url, &final_url, ttfb);
    let origin = *pos;
    let mut samples = vec![health::Obs { at: Duration::ZERO, bytes: 0 }];
    let mut since_record = 0u64;
    let mut record_at = Instant::now();

    let outcome: SegResult = async {
        let mut stream = resp.bytes_stream();
        let mut first_chunk = true;
        loop {
            if run.stop.load(Ordering::Relaxed) {
                return SegResult::Stopped;
            }
            if run.job.single.load(Ordering::Relaxed) || run.job.switching.load(Ordering::Relaxed) {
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
            // 已经收到过数据、且还有备用源时，4 秒无字节就换。默认 15 秒会让界面一直停在「—」。
            let silence = if !first_chunk && job_has_other_source(&run.job, &run.url) {
                Duration::from_secs(4).min(read_timeout(run.attempt as u64))
            } else {
                read_timeout(run.attempt as u64)
            };
            let next = match tokio::time::timeout(silence, stream.next()).await
            {
                Ok(v) => v,
                Err(_) => {
                    return SegResult::Retry(format!(
                        "连接 {} 秒无数据",
                        silence.as_secs()
                    ))
                }
            };
            let Some(chunk) = next else { break };
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => return SegResult::Retry(e.to_string()),
            };
            run.prog.add_network_bytes(bytes.len() as u64);
            if run.attempt > 0 {
                run.prog.retry_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            }
            // 用原始请求的终点核对响应，动态拆段后仍只写当前负责的区间。
            if bytes.len() as u64 > end + 1 - *pos {
                return SegResult::BadSource("分段响应超过请求范围".into());
            }
            let remain = cur_end + 1 - *pos;
            let take = (bytes.len() as u64).min(remain) as usize;
            if take > 0 {
                let disk_started = Instant::now();
                if file.write_all(&bytes[..take]).await.is_err() {
                    return SegResult::Retry("写入失败".into());
                }
                record_disk_write(disk_started.elapsed());
                if let Some(hash) = &mut hash {
                    hash.update(&bytes[..take]);
                }
                if let Some(hash) = &mut hash512 {
                    hash.update(&bytes[..take]);
                }
                *pos += take as u64;
                run.pos.store(*pos, Ordering::Relaxed);
                // confirmed 记的是「已经写进文件、能被换源时的重叠核对读到」的字节。
                // 它不等同于断点续传（那个还要 >= 8 MiB 且写 .meta）：换源续传只要能读到
                // 同一段字节做比对，所以有摘要的文件都要推进，7.9 MB 的安装器 jar 也算。
                let need_confirm = run.job.task.has_digest()
                    && (last_sync.elapsed() >= Duration::from_secs(2)
                        || pos.saturating_sub(run.confirmed.load(Ordering::Relaxed)) >= 8 * 1024 * 1024);
                if need_confirm {
                    // flush 把 BufWriter 的缓冲写进文件；重叠核对要用另一个句柄读同一段字节，
                    // 只在 BufWriter 里还读不到，所以这里必须真的落到文件。
                    if file.flush().await.is_err() {
                        run.job.single.store(true, Ordering::SeqCst);
                        return SegResult::Retry("保存断点失败".into());
                    }
                    // 落盘只对可续传的大文件做；小文件 flush 到 OS 就够重叠核对读。
                    if resumable && file.get_mut().sync_data().await.is_err() {
                        run.job.single.store(true, Ordering::SeqCst);
                        return SegResult::Retry("保存断点失败".into());
                    }
                    run.confirmed.store(*pos, Ordering::Release);
                    last_sync = Instant::now();
                }
                if !*got {
                    *got = true;
                    run.got_data.store(true, Ordering::Relaxed);
                }
                run.prog.add_bytes(take as u64);
                run.job.counted.fetch_add(take as u64, Ordering::Relaxed);
                let received = pos.saturating_sub(origin);
                samples.push(health::Obs { at: req_started.elapsed(), bytes: received });
                prune_health_samples(&mut samples);
                since_record += take as u64;
                if since_record >= 64 * 1024 && record_at.elapsed() >= Duration::from_millis(20) {
                    record_transfer_sample(
                        &run.url,
                        since_record,
                        record_at.elapsed(),
                        Some(final_url.as_str()),
                        Some(ttfb),
                    );
                    since_record = 0;
                    record_at = Instant::now();
                }
                // PCL 的慢速判定：数据包间隔超过 5 秒，且速度低于 1 KB/s。
                // 首个数据包不计：建连 / TLS 慢不算传输过慢，否则会把慢热连接反复掐死。
                // 持续低速是另一条路径，72 KiB/s 不会走这里。
                let waited = wait_start.elapsed();
                if health::is_stalled(first_chunk, waited, take as u64) {
                    return SegResult::Retry("连接过慢".into());
                }
                if slow_switch_ready(run, &samples) {
                    return SegResult::SustainedSlow;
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
    if let Err(e) = file.flush().await {
        // 已计入进度的尾部数据未必成功写入，整份文件重新下载。
        run.job.single.store(true, Ordering::SeqCst);
        return SegResult::Retry(format!("写入失败：{e}"));
    }
    if resumable {
        if let Err(e) = file.get_mut().sync_data().await {
            run.job.single.store(true, Ordering::SeqCst);
            return SegResult::Retry(format!("同步下载文件失败：{e}"));
        }
    }
    if run.job.task.has_digest() {
        run.confirmed.store(*pos, Ordering::Release);
    }
    if matches!(outcome, SegResult::Done) && *pos == run.job.task.size {
        let valid = match (hash, hash512) {
            (Some(h), _) => run.job.task.sha1.as_ref()
                .is_some_and(|expected| format!("{:x}", h.finalize()).eq_ignore_ascii_case(expected)),
            (_, Some(h)) => run.job.task.sha512.as_ref()
                .is_some_and(|expected| format!("{:x}", h.finalize()).eq_ignore_ascii_case(expected)),
            _ => false,
        };
        if valid {
            run.job.stream_verified.store(true, Ordering::Release);
        }
    }
    outcome
}

async fn finalize(job: &Job) -> Result<(), FinalErr> {
    let part = v2_part_path(&job.task.path);
    if job.task.size > 0
        && std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) != job.task.size
    {
        let _ = std::fs::remove_file(&part);
        return Err(FinalErr::Hash);
    }
    if job.task.has_digest() && !job.stream_verified.load(Ordering::Acquire) {
        let p = part.clone();
        let task = job.task.clone();
        let permit = verify_slots().acquire().await.expect("校验线程池不会关闭");
        let ok = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            task.verify_file(&p)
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
        .map_err(FinalErr::Rename)?;
    let _ = std::fs::remove_file(resume_path(&job.task.path));
    Ok(())
}

fn already_complete(t: &DlTask, prog: &Progress) -> bool {
    let Ok(meta) = std::fs::metadata(&t.path) else {
        return false;
    };
    if t.size > 0 && meta.len() != t.size {
        return false;
    }
    if t.has_digest() {
        prog.verify_cached(t)
    } else {
        t.size > 0 && meta.len() == t.size
    }
}

struct Manager {
    jobs: Vec<Arc<Job>>,
    pending: VecDeque<usize>,
    live: Vec<usize>,
    prog: Progress,
    workers: usize,
    max_workers: usize,
    next_adjust: Instant,
    previous_rate: u64,
    low_gain: u8,
    stop: Arc<AtomicBool>,
    active: usize,
    tx: tokio::sync::mpsc::UnboundedSender<Ev>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Ev>,
    joins: JoinSet<()>,
    first_err: Option<String>,
    speed: Speed,
    /// 本次调度见过的良好吞吐。只升不降，尾部拆段用它，不跟慢尾掉到 85%。
    high_water: Arc<AtomicU64>,
    last_bmcl: Instant,
    finished: usize,
    expected: usize,
    incoming_permits: HashMap<usize, tokio::sync::OwnedSemaphorePermit>,
    streaming: bool,
    stream_failures: Vec<(PathBuf, String)>,
    delayed: std::collections::BinaryHeap<std::cmp::Reverse<(Instant, usize, usize)>>,
    previous_usage: Option<super::ProcessUsage>,
    usage_at: Instant,
}

impl Manager {
    async fn run(&mut self) -> Result<(), String> {
        loop {
            while let Some(result) = self.joins.try_join_next() {
                if let Err(e) = result {
                    self.first_err.get_or_insert_with(|| format!("下载工作线程异常退出：{e}"));
                }
            }
            if self.prog.cancelled() {
                self.stop.store(true, Ordering::Relaxed);
                self.joins.shutdown().await;
                for &i in &self.live {
                    self.jobs[i].checkpoint(true);
                }
                return Err("已取消".into());
            }
            if self.first_err.is_some() {
                break;
            }
            self.tick();
            if self.finished >= self.expected {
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
        self.joins.shutdown().await;
        if let Some(e) = self.first_err.take() {
            return Err(e);
        }
        if self.finished < self.expected {
            return Err("下载调度意外结束".into());
        }
        self.prog.raise_percent(100.0);
        Ok(())
    }

    fn tick(&mut self) {
        let bytes = self.prog.network_bytes.load(Ordering::Relaxed);
        let speed = self.speed.sample(bytes);
        let hw = self.high_water.load(Ordering::Relaxed);
        let raised = health::raise_high_water(hw, speed);
        if raised != hw {
            self.high_water.store(raised, Ordering::Relaxed);
        }
        if self.first_err.is_some() {
            return;
        }
        let now = Instant::now();
        while let Some(std::cmp::Reverse((at, job, seg))) = self.delayed.peek().copied() {
            if at > now {
                break;
            }
            self.delayed.pop();
            if let Some(job) = self.jobs.get(job) {
                if let Ok(mut segments) = job.segs.lock() {
                    if let Some(segment) = segments.get_mut(seg) {
                        if segment.not_before == Some(at) {
                            segment.not_before = None;
                        }
                    }
                }
            }
        }
        if now >= self.next_adjust {
            self.next_adjust = now + Duration::from_secs(1);
            let usage = super::process_usage();
            let elapsed = now.duration_since(self.usage_at).as_secs_f64().max(0.001);
            let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get) as f64;
            let cpu_pressure = usage.as_ref().zip(self.previous_usage.as_ref()).is_some_and(|(new, old)| {
                new.cpu_100ns.saturating_sub(old.cpu_100ns) as f64 / 10_000_000.0 / elapsed >= cores * 0.9
            });
            let memory_pressure = usage.as_ref().is_some_and(|usage| usage.memory_load.is_some_and(|load| load >= 90));
            let disk_pressure = disk_write_latency().load(Ordering::Relaxed) >= 40
                && self.previous_rate > 0 && speed < self.previous_rate.saturating_mul(105) / 100;
            self.previous_usage = usage;
            self.usage_at = now;
            if (memory_pressure || cpu_pressure || disk_pressure) && self.workers > 4 {
                self.workers = (self.workers * 3 / 4).max(4);
                self.low_gain = 0;
            } else if self.active >= self.workers && self.workers < self.max_workers {
                if self.previous_rate > 0 && speed < self.previous_rate.saturating_mul(105) / 100 {
                    self.low_gain = self.low_gain.saturating_add(1);
                } else {
                    self.low_gain = 0;
                }
                if self.low_gain < 3 {
                    self.workers = (self.workers + 4).min(self.max_workers);
                }
            }
            self.previous_rate = speed;
        }
        if self.streaming && self.expected > 0 {
            self.prog.raise_percent(self.finished as f64 * 100.0 / self.expected as f64);
        }
        self.live.retain(|&i| !self.jobs[i].done.load(Ordering::Relaxed));
        // 限定参加调度的文件数，完成的文件不再参与每轮扫描。
        while self.live.len() < self.workers * 2 {
            let Some(i) = self.pending.pop_front() else { break };
            self.live.push(i);
        }
        let live = self.live.clone();

        // 1. 只能单连接的任务：大小未知、服务端不认 Range、或哈希失败重试
        for &i in &live {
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
        for &i in &live {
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
        'fill: for &i in &live {
            loop {
                if self.active >= self.workers {
                    break 'fill;
                }
                if !self.start_any_seg(i) {
                    break;
                }
            }
        }

        // 4. 实测速度不足时才拆段，避免高速线路无谓增加连接。
        // 近窗 85% 仍驱动整批拆段。样本稳住后它会掉到慢速自身附近，这是既有行为。
        if self.active < self.workers && speed < self.speed.limit() {
            self.split_one();
        }
        // 只剩 1 到 2 个文件时，空槽用不会随慢尾塌缩的阈值再拆。
        // no_split 的慢文件不加连接；持续低速换源在分段里做，并且先核对重叠字节。
        let tail_limit = health::tail_split_threshold(self.high_water.load(Ordering::Relaxed), SPEED_FLOOR);
        if self.remaining_files() <= 2 && self.active < self.workers && speed < tail_limit {
            self.split_one();
        }

        for &i in &live {
            self.jobs[i].checkpoint(false);
            self.check_job(i);
        }
    }

    fn start_any_seg(&mut self, job_idx: usize) -> bool {
        let job = self.jobs[job_idx].clone();
        if job.unknown
            || job.single.load(Ordering::Relaxed)
            || job.switching.load(Ordering::Relaxed)
            || job.done.load(Ordering::Relaxed)
            || job.failed().is_some()
        {
            return false;
        }
        // 单线程源同时只允许一条连接
        job.refresh_source_order();
        if job.no_split.load(Ordering::Relaxed) && job.active.load(Ordering::Relaxed) > 0 {
            return false;
        }
        let (seg_idx, attempt) = {
            let Ok(segs) = job.segs.lock() else {
                return false;
            };
            let mut found = None;
            for (k, s) in segs.iter().enumerate() {
                if s.free && !s.done {
                    let ready = s.not_before.is_none();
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
            // 没有文件哈希时仍可从同一源分段，但不能拼接不同源的内容。
            // 主源不可用时改单流完整重试。
            let primary_only = !job.task.has_digest();
            let any_enabled = if primary_only {
                sources.first().is_some_and(|s| !s.disabled)
            } else {
                sources.iter().any(|s| !s.disabled)
            };
            let pref = job.source_pref.lock().ok().and_then(|slot| slot.clone());
            let picked = if primary_only {
                (any_enabled && sources.first().is_some_and(|s| host_available(&s.url))).then_some(0)
            } else if let Some(pref) = pref.as_deref() {
                let allow = |s: &Source| !parallel_only || !is_restricted(&s.url);
                pick_pref(&sources, pref, attempt, allow)
            } else if parallel_only {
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
        job.note_source(&url);
        if bmclapi && self.last_bmcl.elapsed() < BMCL_GAP {
            return false;
        }
        // 只在首段真正获得连接槽时准备临时文件，避免批量预分配阻塞首包。
        if !job.started.load(Ordering::Relaxed) {
            let prepare = || -> std::io::Result<()> {
                if let Some(parent) = job.task.path.parent() {
                    if !parent.is_dir() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                let part = v2_part_path(&job.task.path);
                if job.task.size >= 8 * 1024 * 1024 {
                    let _ = std::fs::remove_file(resume_path(&job.task.path));
                }
                let file = super::open_part(&part, true, false)?;
                if job.task.size >= SPLIT_MIN {
                    file.set_len(job.task.size)?;
                }
                Ok(())
            };
            if let Err(e) = prepare() {
                self.fail(job_idx, format!("准备下载文件失败：{e}"));
                return false;
            }
            job.started.store(true, Ordering::Relaxed);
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
                part: v2_part_path(&job.task.path),
                end: s.end.clone(),
                pos: s.pos.clone(),
                confirmed: s.confirmed.clone(),
                got_data: s.got_data.clone(),
                job: job.clone(),
                prog: self.prog.clone(),
                stop: self.stop.clone(),
                tx: self.tx.clone(),
                high_water: self.high_water.clone(),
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
        if job.switching.load(Ordering::Relaxed) {
            return;
        }
        job.refresh_source_order();
        let mut task = job.task.clone();
        if let Ok(sources) = job.sources.lock() {
            if let Some(source) = sources.iter().find(|s| !s.disabled) {
                if source.url != task.url {
                    let mut urls = task.urls();
                    urls.retain(|url| url != &source.url);
                    task.url = source.url.clone();
                    task.alt_url = urls.first().cloned();
                    task.extra_urls = urls.into_iter().skip(1).collect();
                }
            }
        }
        let bmclapi = is_bmclapi(&task.url);
        if bmclapi && self.last_bmcl.elapsed() < BMCL_GAP {
            return;
        }
        job.note_source(&task.url);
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
        if job.started.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(v2_part_path(&job.task.path));
            let _ = std::fs::remove_file(resume_path(&job.task.path));
            let _ = std::fs::remove_file(part_path(&job.task.path));
        } else if !job.task.has_digest() && (job.unknown || job.task.size >= SMALL_FILE_MAX) {
            let _ = std::fs::remove_file(part_path(&job.task.path));
        }
        job.active.fetch_add(1, Ordering::SeqCst);
        self.active += 1;
        if bmclapi {
            self.last_bmcl = Instant::now();
        }
        let prog = self.prog.clone();
        let tx = self.tx.clone();
        let reservation = job.reservation.lock().unwrap().clone();
        self.joins.spawn(async move {
            let host = host_slots(&task.url);
            let _host_slot = host.acquire().await.expect("主机下载连接池不会关闭");
            let _slot = process_slots().acquire().await.expect("进程下载连接池不会关闭");
            let started = Instant::now();
            let url = task.url.clone();
            let result = if task.size > 0 && task.size < SMALL_FILE_MAX {
                download_small(&task, &prog, reservation).await
            } else {
                download_one_inner(&task, &prog, false).await
            };
            if result.is_ok() {
                let bytes = if task.size > 0 {
                    task.size
                } else {
                    std::fs::metadata(&task.path).map(|m| m.len()).unwrap_or(0)
                };
                record_transfer(&url, bytes, started.elapsed());
            }
            let _ = tx.send(Ev::Single {
                job: job_idx,
                result,
            });
        });
    }

    fn split_one(&mut self) {
        let mut best: Option<(usize, usize, u64)> = None;
        for &i in &self.live {
            let job = &self.jobs[i];
            if job.unknown
                || job.no_split.load(Ordering::Relaxed)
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
            segs.push(Seg::new(split, end, split));
        }
        // 新段马上起连接；没有槽位就等下一次 tick
        let _ = self.start_any_seg(job_idx);
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Incoming { item, permit } => {
                match item {
                    Some((task, false)) => {
                        let outstanding = self.pending.iter().chain(self.live.iter())
                            .filter_map(|&i| self.jobs.get(i))
                            .filter(|job| !job.done.load(Ordering::Relaxed))
                            .map(|job| {
                                let allocated = std::fs::metadata(v2_part_path(&job.task.path))
                                    .map(|m| m.len()).unwrap_or(0);
                                job.task.size.saturating_sub(allocated)
                            })
                            .fold(task.size, u64::saturating_add);
                        if let Err(err) = crate::util::ensure_disk_space(&task.path, outstanding, "流式下载") {
                            self.first_err = Some(err);
                            return;
                        }
                        let index = self.jobs.len();
                        self.incoming_permits.insert(index, permit);
                        self.on_event(Ev::Prepared(task));
                    }
                    other => {
                        if let Some((task, true)) = other {
                            self.prog.add_total_bytes(task.size);
                            self.prog.add_bytes(task.size);
                        }
                        self.prog.add_done_file();
                        self.finished += 1;
                    }
                }
            }
            Ev::Prepared(task) => {
                self.prog.add_total_bytes(task.size);
                self.pending.push_back(self.jobs.len());
                let job = match Job::from_task(task) {
                    Ok(job) => job,
                    Err(err) => {
                        self.first_err = Some(err);
                        return;
                    }
                };
                self.prog.add_bytes(job.counted.load(Ordering::Relaxed));
                self.jobs.push(job);
            }
            Ev::Seg {
                job,
                seg,
                src,
                pos,
                got_data,
                result,
            } => {
                self.on_seg(job, seg, src, pos, got_data, result);
                // 所有旧连接的退出结果都必须推进换源状态机，包括超时、限流和不支持 Range。
                self.maybe_decide_switch(job);
            }
            Ev::Overlap { job, slow_src, verdict } => self.on_overlap(job, slow_src, verdict),
            Ev::Single { job, result } => {
                self.active = self.active.saturating_sub(1);
                let j = self.jobs[job].clone();
                j.active.fetch_sub(1, Ordering::SeqCst);
                match result {
                    Ok(()) => {
                        self.prog.remember_verified(&j.task);
                        self.log_file_success(&j);
                        j.done.store(true, Ordering::SeqCst);
                        j.reservation.lock().unwrap().take();
                        self.incoming_permits.remove(&job);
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
                        self.prog.remember_verified(&j.task);
                        self.log_file_success(&j);
                        self.prog.add_done_file();
                        j.done.store(true, Ordering::SeqCst);
                        j.reservation.lock().unwrap().take();
                        self.incoming_permits.remove(&job);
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
        if self.streaming && job.failed().is_some() {
            self.finish_stream_failure(job_idx);
            return;
        }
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
            SegResult::SustainedSlow => {
                job.note_retry();
                drop(sources);
                refund_attempt(&job, seg_idx);
                let began = self.begin_slow_switch(job_idx, src);
                if !began && !job.switching.load(Ordering::SeqCst) {
                    discard_counted(&job, &self.prog, unflushed_seg_bytes(&job, seg_idx));
                    rewind_seg_to_confirmed(&job, seg_idx);
                    self.retry_seg(job_idx, &job, seg_idx, false);
                }
            }
            SegResult::Throttled(delay) => {
                throttle_host(&sources[src].url, delay);
                self.workers = (self.workers / 2).max(1);
                self.next_adjust = Instant::now().checked_add(delay).unwrap_or_else(Instant::now);
                self.low_gain = 0;
                drop(sources);
                self.retry_seg(job_idx, &job, seg_idx, true);
            }
            SegResult::NoRange => {
                crate::log_warn!("[download] 下载源不支持分段，改单连接：{}", job.task.path.display());
                job.single.store(true, Ordering::SeqCst);
            }
            SegResult::Missing(msg) => {
                sources[src].disabled = true;
                let no_source = sources.iter().all(|source| source.disabled);
                drop(sources);
                if no_source {
                    self.fail(job_idx, msg);
                } else {
                    self.retry_seg(job_idx, &job, seg_idx, false);
                }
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
                    self.retry_seg(job_idx, &job, seg_idx, bmclapi);
                }
            }
            SegResult::Retry(msg) => {
                job.note_retry();
                crate::log_trace!(
                    "[download] 分段重试 {}：{msg}",
                    job.task.path.display()
                );
                // 安装器等没有哈希的文件不能跨源拼段。主源断流时直接换源整份重下，
                // 否则每个分段都要在同一个坏源上耗尽重试次数。
                if !job.task.has_digest()
                    && sources.iter().enumerate().any(|(i, s)| i != src && !s.disabled)
                    && !job.single.swap(true, Ordering::SeqCst)
                {
                    sources[src].disabled = true;
                    crate::log_warn!("[download] 分段失败，切换备用源整份下载：{}", job.task.path.display());
                    return;
                }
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
                    self.retry_seg(job_idx, &job, seg_idx, false);
                }
            }
        }
    }

    fn retry_seg(&mut self, job_idx: usize, job: &Arc<Job>, seg_idx: usize, long_backoff: bool) {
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
        let at = Instant::now() + Duration::from_millis(backoff);
        s.not_before = Some(at);
        self.delayed.push(std::cmp::Reverse((at, job_idx, seg_idx)));
    }

    fn remaining_files(&self) -> usize {
        let not_done = |i: usize| {
            self.jobs.get(i).is_some_and(|job| {
                !job.done.load(Ordering::Relaxed) && job.failed().is_none()
            })
        };
        self.live.iter().copied().filter(|&i| not_done(i)).count()
            + self.pending.iter().copied().filter(|&i| not_done(i)).count()
    }

    fn begin_slow_switch(&mut self, job_idx: usize, slow_src: usize) -> bool {
        let job = &self.jobs[job_idx];
        if job.suppress_slow_switch.load(Ordering::Relaxed) || job.single.load(Ordering::Relaxed) {
            return false;
        }
        if job.switching.swap(true, Ordering::SeqCst) {
            return false;
        }
        if !try_consume_switch(job) {
            job.switching.store(false, Ordering::SeqCst);
            return false;
        }
        job.switch_src.store(slow_src, Ordering::SeqCst);
        job.switch_decided.store(false, Ordering::SeqCst);
        true
    }

    fn maybe_decide_switch(&mut self, job_idx: usize) {
        let Some(job) = self.jobs.get(job_idx).cloned() else { return };
        if !job.switching.load(Ordering::SeqCst)
            || job.active.load(Ordering::SeqCst) != 0
            || job.done.load(Ordering::Relaxed)
            || job.failed().is_some()
            || self.first_err.is_some()
            || self.prog.cancelled()
        {
            return;
        }
        // 等待旧连接退出时可能遇到 NoRange 或重试耗尽，已转入单连接的任务不再核对重叠。
        if job.single.load(Ordering::SeqCst) {
            job.switching.store(false, Ordering::SeqCst);
            job.switch_decided.store(false, Ordering::SeqCst);
            return;
        }
        if job.switch_decided.swap(true, Ordering::SeqCst) {
            return;
        }
        self.decide_switch(job_idx);
    }

    fn decide_switch(&mut self, job_idx: usize) {
        let job = self.jobs[job_idx].clone();
        let slow_src = job.switch_src.load(Ordering::SeqCst);
        // 没有摘要就没法证明两个源的内容一致，不跨源拼接，整份重下。
        if !job.task.has_digest() {
            self.commit_full_redownload(job_idx, slow_src);
            return;
        }
        let prefix = confirmed_prefix(&job);
        if prefix >= job.task.size && job.task.size > 0 {
            if let Ok(mut segs) = job.segs.lock() {
                for seg in segs.iter_mut() {
                    seg.done = true;
                    seg.free = true;
                }
            }
            job.switching.store(false, Ordering::SeqCst);
            job.switch_decided.store(false, Ordering::SeqCst);
            return;
        }
        if prefix < health::OVERLAP_MIN_CONFIRMED {
            self.commit_full_redownload(job_idx, slow_src);
            return;
        }
        let alt_url = {
            let Ok(sources) = job.sources.lock() else {
                self.abort_switch_unverified(job_idx);
                return;
            };
            match pick_alternate(&sources, slow_src) {
                Some(i) => sources[i].url.clone(),
                None => {
                    drop(sources);
                    self.abort_switch_unverified(job_idx);
                    return;
                }
            }
        };
        let bmcl_wait = if is_bmclapi(&alt_url) {
            BMCL_GAP.saturating_sub(self.last_bmcl.elapsed())
        } else {
            Duration::ZERO
        };
        if is_bmclapi(&alt_url) {
            self.last_bmcl = Instant::now();
        }
        let not_before = Instant::now() + bmcl_wait;
        let part = v2_part_path(&job.task.path);
        let file_size = job.task.size;
        let prog = self.prog.clone();
        let stop = self.stop.clone();
        let tx = self.tx.clone();
        self.joins.spawn(async move {
            let verdict = compare_overlap(part, alt_url, file_size, prefix, prog, stop, not_before).await;
            let _ = tx.send(Ev::Overlap { job: job_idx, slow_src, verdict });
        });
    }

    fn on_overlap(&mut self, job_idx: usize, slow_src: usize, verdict: health::OverlapVerdict) {
        let Some(job) = self.jobs.get(job_idx).cloned() else { return };
        if job.done.load(Ordering::Relaxed) || job.failed().is_some() || self.prog.cancelled() {
            return;
        }
        match verdict {
            health::OverlapVerdict::Match { resume_at } => {
                let prefix = confirmed_prefix(&job);
                let at = resume_at.min(prefix);
                if at < health::OVERLAP_MIN_CONFIRMED || at != resume_at {
                    crate::log_warn!(
                        "[download] 重叠核对点与已确认偏移不一致，不拼接：{}",
                        job.task.path.display()
                    );
                    self.commit_full_redownload(job_idx, slow_src);
                    return;
                }
                if let Ok(mut sources) = job.sources.lock() {
                    if let Some(source) = sources.get_mut(slow_src) {
                        source.disabled = true;
                    }
                }
                self.rebuild_resume(&job, at);
                let _ = std::fs::remove_file(resume_path(&job.task.path));
                job.switching.store(false, Ordering::SeqCst);
                job.switch_decided.store(false, Ordering::SeqCst);
                crate::log_warn!(
                    "[download] 持续低速，重叠字节一致，从 {at} 续传：{}",
                    job.task.path.display()
                );
            }
            health::OverlapVerdict::Mismatch => {
                crate::log_warn!(
                    "[download] 重叠字节不一致，不拼接，整份换源：{}",
                    job.task.path.display()
                );
                self.commit_full_redownload(job_idx, slow_src);
            }
            health::OverlapVerdict::WholeFileOnly => {
                crate::log_warn!(
                    "[download] 备用源不支持 Range，不拼接，整份换源：{}",
                    job.task.path.display()
                );
                self.commit_full_redownload(job_idx, slow_src);
            }
            health::OverlapVerdict::Unverified => {
                crate::log_warn!(
                    "[download] 备用源重叠校验未完成，保持当前源，不拼接：{}",
                    job.task.path.display()
                );
                self.abort_switch_unverified(job_idx);
            }
        }
    }

    fn commit_full_redownload(&mut self, job_idx: usize, slow_src: usize) {
        let job = self.jobs[job_idx].clone();
        if let Ok(mut sources) = job.sources.lock() {
            if let Some(source) = sources.get_mut(slow_src) {
                source.disabled = true;
            }
        }
        let _ = std::fs::remove_file(resume_path(&job.task.path));
        let _ = std::fs::remove_file(v2_part_path(&job.task.path));
        let _ = std::fs::remove_file(part_path(&job.task.path));
        job.switching.store(false, Ordering::SeqCst);
        job.single.store(true, Ordering::SeqCst);
        job.single_started.store(false, Ordering::SeqCst);
        crate::log_warn!("[download] 持续低速，不拼接，整份换源重下：{}", job.task.path.display());
    }

    fn abort_switch_unverified(&mut self, job_idx: usize) {
        let job = self.jobs[job_idx].clone();
        let used = job.slow_switches.load(Ordering::SeqCst);
        if used > 0 {
            job.slow_switches.fetch_sub(1, Ordering::SeqCst);
        }
        job.suppress_slow_switch.store(true, Ordering::SeqCst);
        discard_unflushed(&job, &self.prog);
        rewind_all_to_confirmed(&job);
        job.switching.store(false, Ordering::SeqCst);
        job.switch_decided.store(false, Ordering::SeqCst);
    }

    fn rebuild_resume(&mut self, job: &Job, at: u64) {
        let end = job.task.size.saturating_sub(1);
        if let Ok(mut segs) = job.segs.lock() {
            *segs = vec![Seg::new(0, end, at)];
            segs[0].confirmed.store(at, Ordering::Release);
            segs[0].got_data.store(at > 0, Ordering::Relaxed);
        }
        let counted = job.counted.load(Ordering::SeqCst);
        if counted > at {
            let extra = counted - at;
            job.counted.fetch_sub(extra, Ordering::SeqCst);
            self.prog.discard_bytes(extra);
        }
    }

    fn check_job(&mut self, job_idx: usize) {
        let job = self.jobs[job_idx].clone();
        if job.unknown
            || job.single.load(Ordering::Relaxed)
            || job.switching.load(Ordering::Relaxed)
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

    fn log_file_success(&self, job: &Job) {
        let bytes = if job.task.size > 0 {
            job.task.size
        } else {
            std::fs::metadata(&job.task.path).map(|m| m.len()).unwrap_or(0)
        };
        crate::install_log::download_file(
            &job.task.path.display().to_string(),
            &job.source_for_log(),
            bytes,
            job.started_at.elapsed(),
            job.retries.load(Ordering::Relaxed),
        );
    }

    fn fail(&mut self, job_idx: usize, msg: String) {
        crate::log_error!(
            "[download] 任务失败 {}：{msg}",
            self.jobs[job_idx].task.path.display()
        );
        let job = self.jobs[job_idx].clone();
        let first_failure = job.failed().is_none();
        job.fail(msg.clone());
        if first_failure {
            let bytes = if job.task.size > 0 {
                job.task.size
            } else {
                job.counted.load(Ordering::Relaxed)
            };
            crate::install_log::download_file(
                &job.task.path.display().to_string(),
                &job.source_for_log(),
                bytes,
                job.started_at.elapsed(),
                job.retries.load(Ordering::Relaxed),
            );
            crate::install_log::error(&format!(
                "下载文件失败：{}：{msg}",
                job.task.path.display()
            ));
        }
        // 确认资源不存在时继续处理整合包其他文件；磁盘、校验提交等故障仍终止批次。
        if self.streaming && (msg.contains("HTTP 404") || msg.contains("HTTP 410")) {
            job.single.store(true, Ordering::Relaxed);
            self.finish_stream_failure(job_idx);
            return;
        }
        if self.first_err.is_none() {
            self.first_err = Some(msg);
        }
        self.stop.store(true, Ordering::Relaxed);
    }

    fn finish_stream_failure(&mut self, job_idx: usize) {
        let job = &self.jobs[job_idx];
        if job.active.load(Ordering::Relaxed) != 0 || job.done.swap(true, Ordering::Relaxed) {
            return;
        }
        let error = job.failed().unwrap_or_else(|| "下载失败".into());
        self.stream_failures.push((job.task.path.clone(), error));
        job.reservation.lock().unwrap().take();
        self.incoming_permits.remove(&job_idx);
        self.prog.add_done_file();
        self.finished += 1;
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
    let mut unique = Vec::<DlTask>::with_capacity(tasks.len());
    let mut paths = HashMap::<PathBuf, usize>::new();
    for task in tasks {
        if let Some(&index) = paths.get(&task.path) {
            let previous = &unique[index];
            if previous.size != task.size || previous.digest_identity() != task.digest_identity()
                || (!task.has_digest() && previous.url != task.url)
            {
                return Err(format!("下载目标冲突：{}", task.path.display()));
            }
        } else {
            paths.insert(task.path.clone(), unique.len());
            unique.push(task);
        }
    }
    for task in &unique {
        prog.add_total_file();
        prog.add_total_bytes(task.size);
    }
    // 先核对本地文件，避免热安装触发远端测速及大小查询。
    let checks = futures_util::stream::iter(unique)
        .chunks(64)
        .map(|tasks| async move {
            let permit = verify_slots().acquire().await.expect("校验线程池不会关闭");
            let prog = prog.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                tasks.into_iter().map(|task| {
                    let complete = already_complete(&task, &prog);
                    (task, complete)
                }).collect::<Vec<_>>()
            }).await
        })
        .buffered(4)
        .collect::<Vec<_>>();
    let result = tokio::select! {
        result = checks => result,
        _ = async {
            while !prog.cancelled() {
                tokio::time::sleep(TICK).await;
            }
        } => return Err("已取消".into()),
    };
    let mut tasks = Vec::new();
    for group in result {
        for (task, complete) in group.map_err(|e| e.to_string())? {
            if complete {
                prog.add_done_file();
                prog.add_bytes(task.size);
            } else {
                tasks.push(task);
            }
        }
    }
    // 已知文件和未知大小探测并行，后者完成一个就交给调度器。
    let mut ranking: Vec<_> = tasks.iter().filter(|t| t.alt_url.is_some()).cloned().collect();
    let (known, unknown): (Vec<_>, Vec<_>) = tasks.into_iter().partition(|t| t.size > 0);
    let jobs: Vec<_> = known.into_iter().map(Job::from_task).collect::<Result<_, _>>()?;
    for job in &jobs {
        prog.add_bytes(job.counted.load(Ordering::Relaxed));
    }
    let expected = jobs.len() + unknown.len();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = Arc::new(AtomicBool::new(false));
    let baseline = prog.network_bytes.load(Ordering::Relaxed);
    let mut manager = Manager {
        pending: (0..jobs.len()).collect(),
        live: Vec::new(),
        jobs,
        prog: prog.clone(),
        workers,
        max_workers: workers,
        next_adjust: Instant::now() + Duration::from_secs(1),
        previous_rate: 0,
        low_gain: 0,
        stop,
        active: 0,
        tx,
        rx,
        joins: JoinSet::new(),
        first_err: None,
        speed: Speed::new(baseline),
        high_water: Arc::new(AtomicU64::new(0)),
        last_bmcl: Instant::now() - BMCL_GAP,
        finished: 0,
        expected,
        incoming_permits: HashMap::new(),
        streaming: false,
        stream_failures: Vec::new(),
        delayed: Default::default(),
        previous_usage: super::process_usage(),
        usage_at: Instant::now(),
    };
    if !ranking.is_empty() {
        let progress = prog.clone();
        manager.joins.spawn(async move {
            rank_sources(&mut ranking, Some(&progress)).await;
        });
    }
    if !unknown.is_empty() {
        let tx = manager.tx.clone();
        manager.joins.spawn(async move {
            let mut probes = futures_util::stream::iter(unknown.into_iter().map(|mut task| async move {
                let urls = task.urls();
                task.size = super::probe_size(&urls).await;
                task
            })).buffer_unordered(8);
            while let Some(task) = probes.next().await {
                if tx.send(Ev::Prepared(task)).is_err() {
                    break;
                }
            }
        });
    }
    let result = manager.run().await;
    let _ = app; // 进度由调用方的常驻 reporter 上报
    result
}

/// 一批文件的元数据逐项到达时，边准备边下载；尚未完成的任务数有明确上限。
pub(super) async fn run_stream<S>(
    source: S,
    count: usize,
    prog: &Progress,
    concurrency: usize,
) -> Result<Vec<(PathBuf, String)>, String>
where
    S: futures_util::Stream<Item = Result<Option<DlTask>, String>>,
{
    prog.begin_batch();
    prog.files_total.store(count as u64, Ordering::Relaxed);
    prog.raise_percent(0.0);
    let workers = concurrency.clamp(1, WORKERS_MAX);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut manager = Manager {
        jobs: Vec::new(),
        pending: VecDeque::new(),
        live: Vec::new(),
        prog: prog.clone(),
        workers,
        max_workers: workers,
        next_adjust: Instant::now() + Duration::from_secs(1),
        previous_rate: 0,
        low_gain: 0,
        stop: Arc::new(AtomicBool::new(false)),
        active: 0,
        tx: tx.clone(),
        rx,
        joins: JoinSet::new(),
        first_err: None,
        speed: Speed::new(0),
        high_water: Arc::new(AtomicU64::new(0)),
        last_bmcl: Instant::now() - BMCL_GAP,
        finished: 0,
        expected: count,
        incoming_permits: HashMap::new(),
        streaming: true,
        stream_failures: Vec::new(),
        delayed: Default::default(),
        previous_usage: super::process_usage(),
        usage_at: Instant::now(),
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(workers * 2));
    let producer = async move {
        futures_util::pin_mut!(source);
        let mut produced = 0;
        while produced < count {
            let permit = slots.clone().acquire_owned().await.map_err(|e| e.to_string())?;
            let Some(item) = source.next().await else {
                return Err("下载任务流提前结束".to_string());
            };
            let item = if let Some(task) = item? {
                let permit = verify_slots().acquire().await.expect("校验线程池不会关闭");
                let progress = prog.clone();
                let (mut task, cached) = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let cached = already_complete(&task, &progress);
                    (task, cached)
                }).await.map_err(|e| e.to_string())?;
                if !cached && task.size == 0 {
                    let urls = task.urls();
                    task.size = super::probe_size(&urls).await;
                }
                Some((task, cached))
            } else {
                None
            };
            tx.send(Ev::Incoming { item, permit }).map_err(|_| "下载任务流已关闭".to_string())?;
            produced += 1;
        }
        Ok(())
    };
    tokio::pin!(producer);
    tokio::select! {
        result = manager.run() => result,
        result = &mut producer => {
            result?;
            manager.run().await
        }
    }?;
    Ok(manager.stream_failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competing_batch_cannot_reserve_same_target() {
        let path = crate::util::temp_test_dir("v2-target-lock").join("file.jar");
        let first = TargetReservation::acquire(&path).unwrap();
        assert!(TargetReservation::acquire(&path).is_err());
        drop(first);
        assert!(TargetReservation::acquire(&path).is_ok());
    }

    #[test]
    fn crash_resume_child() {
        let Ok(path) = std::env::var("GLAZE_CRASH_RESUME_PATH") else { return };
        let url = std::env::var("GLAZE_CRASH_RESUME_URL").unwrap();
        let size = 16 * 1024 * 1024;
        let hash = format!("{:x}", Sha1::digest(vec![42u8; size]));
        let task = DlTask::new(&super::super::Mirror::new("official", ""), &url,
            PathBuf::from(path), Some(hash), size as u64);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(run(None, vec![task], &Progress::default(), 1)).unwrap();
    }

    #[test]
    fn crash_resume_survives_process_termination() {
        use std::process::{Child, Command, Stdio};
        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = crate::util::temp_test_dir("v2-crash-resume");
        let path = dir.join("file.jar");
        let data = vec![42u8; 16 * 1024 * 1024];
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (port, seen) = spawn_rate_range_server(data.clone(), 32 * 1024, Duration::from_millis(10)).await;
            let launch = || {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command.args(["--exact", "net::v2::tests::crash_resume_child"])
                    .env("GLAZE_CRASH_RESUME_PATH", &path)
                    .env("GLAZE_CRASH_RESUME_URL", format!("http://127.0.0.1:{port}/file.jar"))
                    .stdout(Stdio::null()).stderr(Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    command.creation_flags(0x08000000);
                }
                ChildGuard(command.spawn().unwrap())
            };
            let mut first = launch();
            tokio::time::timeout(Duration::from_secs(30), async {
                while !resume_path(&path).exists() {
                    assert!(first.0.try_wait().unwrap().is_none(), "子进程提前退出");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.unwrap();
            first.0.kill().unwrap();
            first.0.wait().unwrap();
            let saved: ResumeState = serde_json::from_slice(&std::fs::read(resume_path(&path)).unwrap()).unwrap();
            assert!(saved.ranges.iter().any(|(start, _, confirmed)| confirmed > start));
            seen.lock().unwrap().clear();
            let mut resumed = launch();
            let status = tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    if let Some(status) = resumed.0.try_wait().unwrap() { break status; }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.unwrap();
            assert!(status.success());
            assert!(seen.lock().unwrap().iter().all(|offset| *offset > 0));
        });
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert!(!resume_path(&path).exists());
    }

    #[test]
    fn persistent_resume_requests_only_missing_bytes() {
        use sha1::{Digest, Sha1};
        let data = vec![42u8; 8 * 1024 * 1024];
        let size = data.len() as u64;
        let confirmed = size - 32 * 1024;
        let hash = format!("{:x}", Sha1::digest(&data));
        let dir = crate::util::temp_test_dir("v2-persistent-resume");
        let path = dir.join("file.jar");
        let mut partial = data.clone();
        partial[confirmed as usize..].fill(0);
        std::fs::write(v2_part_path(&path), partial).unwrap();
        let state = ResumeState {
            version: 1,
            size,
            digest: format!("sha1:{hash}"),
            ranges: vec![(0, size - 1, confirmed)],
        };
        std::fs::write(resume_path(&path), serde_json::to_vec(&state).unwrap()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (port, seen) = spawn_slow_range_server(data.clone()).await;
            let task = DlTask::new(&super::super::Mirror::new("official", ""),
                &format!("http://127.0.0.1:{port}/file.jar"), path.clone(), Some(hash), size);
            run(None, vec![task], &Progress::default(), 4).await.unwrap();
            assert_eq!(*seen.lock().unwrap(), vec![confirmed]);
        });
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert!(!v2_part_path(&path).exists());
        assert!(!resume_path(&path).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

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
    fn content_range_parses() {
        assert_eq!(content_range("bytes 100-199/200"), Some((100, 199, 200)));
        assert_eq!(content_range(" bytes 0-0/1 "), Some((0, 0, 1)));
        assert_eq!(content_range("items 1-2/3"), None);
        assert_eq!(content_range("bytes0-0/1"), None);
        assert_eq!(content_range("bytes 0-5/5"), None);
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
            speed.last_at -= TICK;
            speed.sample(0);
        }
        assert_eq!(speed.limit(), SPEED_FLOOR);
        // 连续 10 个样本后按下限均速的 85% 算
        for _ in 0..10 {
            speed.last_at -= TICK;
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
                sha512: None,
                extra_urls: Vec::new(),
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
        spawn_rate_range_server(data, 8192, Duration::from_millis(40)).await
    }

    async fn spawn_rate_range_server(data: Vec<u8>, chunk_size: usize, delay: Duration) -> (u16, Arc<Mutex<Vec<u64>>>) {
        let (port, tracked) = spawn_rate_range_server_tracked(data, chunk_size, delay).await;
        let offsets = Arc::new(Mutex::new(Vec::new()));
        let out = offsets.clone();
        tokio::spawn(async move {
            let mut last = 0usize;
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                let current = tracked.lock().unwrap().clone();
                if current.len() > last {
                    out.lock().unwrap().extend(current[last..].iter().map(|(_, off)| *off));
                    last = current.len();
                }
            }
        });
        (port, offsets)
    }

    async fn spawn_rate_range_server_tracked(
        data: Vec<u8>,
        chunk_size: usize,
        delay: Duration,
    ) -> (u16, Arc<Mutex<Vec<(String, u64)>>>) {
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
                    let path = text.lines().next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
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
                    seen.lock().unwrap().push((path, from as u64));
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
                        let next = (off + chunk_size).min(end + 1);
                        if sock.write_all(&data[off..next]).await.is_err() {
                            return;
                        }
                        off = next;
                        tokio::time::sleep(delay).await;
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

    #[tokio::test]
    async fn overlap_whole_file_response_allows_full_redownload() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = crate::util::temp_test_dir("v2-whole-overlap");
        let part = dir.join("file.jar.v2.part");
        let size = 2 * 1024 * 1024u64;
        let prefix = 1024 * 1024u64;
        std::fs::write(&part, vec![42u8; prefix as usize]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let mut req = Vec::new();
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0);
                req.extend_from_slice(&buf[..n]);
            }
            assert!(String::from_utf8_lossy(&req).to_ascii_lowercase().contains("range: bytes="));
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            // 只需响应头即可识别，不能将响应体写进现有分段。
        });
        let verdict = compare_overlap(
            part.clone(), format!("http://127.0.0.1:{port}/file.jar"),
            size, prefix, Progress::default(), Arc::new(AtomicBool::new(false)), Instant::now(),
        ).await;
        server.await.unwrap();
        assert_eq!(verdict, health::OverlapVerdict::WholeFileOnly);
        assert_eq!(std::fs::metadata(&part).unwrap().len(), prefix);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn slow_switch_drains_last_connection_retry_or_no_range() {
        for result in [SegResult::Retry("connection stalled".into()), SegResult::NoRange] {
            let dir = crate::util::temp_test_dir("v2-switch-drain");
            let task = DlTask {
                url: "https://slow-switch.example/file.jar".into(),
                alt_url: Some("https://fast-switch.example/file.jar".into()),
                path: dir.join("file.jar"),
                sha1: Some("abc".into()),
                sha512: None,
                extra_urls: Vec::new(),
                size: 2 * 1024 * 1024,
            };
            let job = Arc::new(Job::new(task, vec![
                src("https://slow-switch.example/file.jar"),
                src("https://fast-switch.example/file.jar"),
            ], false));
            {
                let mut segs = job.segs.lock().unwrap();
                *segs = vec![Seg::new(0, 1024 * 1024 - 1, 0),
                            Seg::new(1024 * 1024, 2 * 1024 * 1024 - 1, 1024 * 1024)];
                for seg in segs.iter_mut() {
                    seg.free = false;
                    seg.attempts = 1;
                }
            }
            job.started.store(true, Ordering::SeqCst);
            job.active.store(2, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let mut manager = Manager {
                jobs: vec![job.clone()], pending: VecDeque::new(), live: vec![0],
                prog: Progress::default(), workers: 2, max_workers: 2,
                next_adjust: Instant::now(), previous_rate: 0, low_gain: 0,
                stop: Arc::new(AtomicBool::new(false)), active: 2, tx, rx,
                joins: JoinSet::new(), first_err: None, speed: Speed::new(0),
                high_water: Arc::new(AtomicU64::new(0)),
                last_bmcl: Instant::now() - BMCL_GAP, finished: 0, expected: 1,
                incoming_permits: HashMap::new(), streaming: false,
                stream_failures: Vec::new(), delayed: Default::default(),
                previous_usage: None, usage_at: Instant::now(),
            };
            manager.on_event(Ev::Seg { job: 0, seg: 0, src: 0, pos: 0,
                got_data: false, result: SegResult::SustainedSlow });
            assert!(job.switching.load(Ordering::SeqCst));
            assert_eq!(job.active.load(Ordering::SeqCst), 1);
            manager.on_event(Ev::Seg { job: 0, seg: 1, src: 0, pos: 1024 * 1024,
                got_data: false, result });
            assert_eq!(job.active.load(Ordering::SeqCst), 0);
            assert!(!job.switching.load(Ordering::SeqCst), "换源不能一直等待已经退出的连接");
            assert!(job.single.load(Ordering::SeqCst), "无可校验前缀或不支持 Range 时整包重下");
            let _ = std::fs::remove_dir_all(&dir);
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
            sha512: None,
            extra_urls: Vec::new(),
            size: 64 * 1024 * 1024,
        };
        // 官方 + BMCLAPI 备用：额外分段可以用官方的连接，应该允许拆
        let j = Job::new(task.clone(), vec![src(&official), src(&bmclapi)], false);
        assert!(!j.no_split.load(Ordering::Relaxed));
        // 只有 BMCLAPI 一个受限源：不能拆，避免被限流
        let j = Job::new(task.clone(), vec![src(&bmclapi)], false);
        assert!(j.no_split.load(Ordering::Relaxed));
        // BMCLAPI 主源 + 官方备用：主源本来就该单连接跑，不要把段拆到慢的备用源上
        let j = Job::new(task.clone(), vec![src(&bmclapi), src(&official)], false);
        assert!(j.no_split.load(Ordering::Relaxed));
        // 大小未知仍然只走单连接
        let mut unknown = task;
        unknown.size = 0;
        let j = Job::new(unknown, vec![src(&official)], true);
        assert!(j.no_split.load(Ordering::Relaxed));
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
            sha512: None,
            extra_urls: Vec::new(),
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
        rt.block_on(rank_sources(&mut tasks, None));
        assert_eq!(tasks[0].url, "https://b.example/a.jar");
        assert_eq!(tasks[0].alt_url.as_deref(), Some("https://a.example/a.jar"));

        // a 比 b 快：保持原顺序不动
        speed_cache().lock().unwrap().insert(
            "a.example|b.example".into(),
            (vec!["a.example".into(), "b.example".into()], Instant::now()),
        );
        let mut tasks = vec![task()];
        rt.block_on(rank_sources(&mut tasks, None));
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

    #[test]
    fn real_transfer_overrides_probe_order() {
        let slow = "https://real-slow.example/a.jar";
        let fast = "https://real-fast.example/a.jar";
        let key = host_key(slow, fast);
        speed_cache().lock().unwrap().insert(
            key.clone(),
            (vec!["real-slow.example".into(), "real-fast.example".into()], Instant::now()),
        );
        record_transfer(fast, 256 * 1024, Duration::from_millis(100));
        let task = || DlTask {
            url: slow.into(),
            alt_url: Some(fast.into()),
            path: PathBuf::from("a.jar"),
            sha1: None,
            sha512: None,
            extra_urls: Vec::new(),
            size: 8 * 1024 * 1024,
        };
        let mut tasks = vec![task()];
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(rank_sources(&mut tasks, None));
        assert_eq!(tasks[0].url, fast);
        assert_eq!(tasks[0].alt_url.as_deref(), Some(slow));
        speed_cache().lock().unwrap().remove(&key);
        let mut rates = transfer_rates().lock().unwrap();
        rates.remove("real-fast.example");
        rates.remove("real-slow.example");
    }

    #[test]
    fn started_job_keeps_inflight_source_index() {
        let slow = "https://inflight-slow.example/a.jar";
        let fast = "https://inflight-fast.example/a.jar";
        let task = DlTask {
            url: slow.into(),
            alt_url: Some(fast.into()),
            path: PathBuf::from("a.jar"),
            sha1: Some("abc".into()),
            sha512: None,
            extra_urls: Vec::new(),
            size: 64 * 1024 * 1024,
        };
        let job = Job::new(task, vec![src(slow), src(fast)], false);
        job.started.store(true, Ordering::Relaxed);
        job.active.store(1, Ordering::Relaxed);
        job.segs.lock().unwrap()[0].free = false;
        record_transfer(fast, 1024 * 1024, Duration::from_millis(100));
        record_transfer(slow, 64 * 1024, Duration::from_secs(1));
        job.refresh_source_order();
        let sources = job.sources.lock().unwrap();
        assert_eq!(sources[0].url, slow, "在飞段的源下标不能被重排");
        assert_eq!(sources[1].url, fast);
        drop(sources);
        let pref = job.source_pref.lock().unwrap().clone().expect("没开始的段应有刷新后的顺序");
        assert_eq!(pref.first().copied(), Some(1));
        let mut rates = transfer_rates().lock().unwrap();
        rates.remove("inflight-fast.example");
        rates.remove("inflight-slow.example");
    }

    #[test]
    fn slow_real_sample_does_not_outrank_unmeasured_probe_leader() {
        let slow = "https://demote-slow.example/a.jar";
        let fast = "https://demote-fast.example/a.jar";
        let key = host_key(slow, fast);
        speed_cache().lock().unwrap().insert(
            key.clone(),
            (vec!["demote-fast.example".into(), "demote-slow.example".into()], Instant::now()),
        );
        record_transfer(slow, 64 * 1024, Duration::from_secs(1));
        let task = DlTask {
            url: slow.into(),
            alt_url: Some(fast.into()),
            path: PathBuf::from("a.jar"),
            sha1: Some("abc".into()),
            sha512: None,
            extra_urls: Vec::new(),
            size: 64 * 1024 * 1024,
        };
        let job = Job::new(task, vec![src(slow), src(fast)], false);
        job.started.store(true, Ordering::Relaxed);
        job.active.store(1, Ordering::Relaxed);
        job.refresh_source_order();
        let pref = job.source_pref.lock().unwrap().clone().expect("应刷新未开始段的顺序");
        assert_eq!(pref.first().copied(), Some(1), "慢实测不能压过还没有数字的探测领先源");
        assert_eq!(job.sources.lock().unwrap()[0].url, slow);
        speed_cache().lock().unwrap().remove(&key);
        let mut rates = transfer_rates().lock().unwrap();
        rates.remove("demote-slow.example");
        rates.remove("demote-fast.example");
    }

    #[test]
    fn below_floor_probe_leader_yields_to_unmeasured_alternate() {
        let slow = "https://yield-slow.example/a.jar";
        let alt = "https://yield-alt.example/a.jar";
        let key = host_key(slow, alt);
        speed_cache().lock().unwrap().insert(
            key.clone(),
            (vec!["yield-slow.example".into(), "yield-alt.example".into()], Instant::now()),
        );
        // 128 KiB / 3s ≈ 43 KiB/s，低于 64 KiB/s 的让位门槛
        record_transfer(slow, 128 * 1024, Duration::from_secs(3));
        let task = DlTask {
            url: slow.into(),
            alt_url: Some(alt.into()),
            path: PathBuf::from("yield.jar"),
            sha1: Some("abc".into()),
            sha512: None,
            extra_urls: Vec::new(),
            size: 8 * 1024 * 1024,
        };
        let job = Job::new(task, vec![src(slow), src(alt)], false);
        job.refresh_source_order();
        let first = job.sources.lock().unwrap()[0].url.clone();
        assert!(
            first.contains("yield-alt.example"),
            "32 KiB/s 的探测领先源应让给未测备用源，实际首选 {first}"
        );
        speed_cache().lock().unwrap().remove(&key);
        let mut rates = transfer_rates().lock().unwrap();
        rates.remove("yield-slow.example");
        rates.remove("yield-alt.example");
    }

    #[test]
    fn redirect_final_host_is_recorded_without_adding_source() {
        let origin = "http://redirect-origin.invalid/a.jar";
        let final_url = "https://redirect-edge.invalid/a.jar";
        let origin_host = "redirect-origin.invalid";
        let edge_host = "redirect-edge.invalid";
        transfer_rates().lock().unwrap().remove(origin_host);
        note_response_meta(origin, final_url, Duration::from_millis(120));
        record_transfer_sample(
            origin,
            128 * 1024,
            Duration::from_millis(200),
            Some(final_url),
            Some(Duration::from_millis(120)),
        );
        let summary = stats_summary();
        assert!(summary.contains(&format!("源 host={origin_host}")), "{summary}");
        assert!(summary.contains(&format!("最终主机={edge_host}")), "{summary}");
        assert!(
            !summary.contains(&format!("源 host={edge_host}")),
            "重定向落点不能变成可选下载源：{summary}"
        );
        {
            let rates = transfer_rates().lock().unwrap();
            assert!(rates.contains_key(origin_host));
            assert!(!rates.contains_key(edge_host));
        }
        transfer_rates().lock().unwrap().remove(origin_host);
    }

    #[tokio::test]
    async fn v2_302_redirect_records_final_host() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let data: Vec<u8> = (0..(1024 * 1024u32)).map(|i| (i % 241) as u8).collect();
        let hash = format!("{:x}", Sha1::digest(&data));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = data.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = served.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut req = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        if n == 0 { break; }
                        req.extend_from_slice(&buf[..n]);
                    }
                    let text = String::from_utf8_lossy(&req).to_string();
                    let path = text.lines().next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    if path == "/origin" {
                        let head = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/file\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                    } else {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                    }
                    let _ = sock.flush().await;
                });
            }
        });
        let dir = crate::util::temp_test_dir("v2-redirect-302");
        let target = dir.join("redirect.jar");
        let task = DlTask::new(
            &super::super::Mirror::new("official", ""),
            &format!("http://localhost:{port}/origin"),
            target.clone(),
            Some(hash),
            data.len() as u64,
        );
        transfer_rates().lock().unwrap().remove("localhost");
        run(None, vec![task], &Progress::default(), 2).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let summary = stats_summary();
        assert!(summary.contains("源 host=localhost"), "{summary}");
        assert!(summary.contains("最终主机=127.0.0.1"), "{summary}");
        {
            let rates = transfer_rates().lock().unwrap();
            let origin = rates.get("localhost").expect("请求 host 应有记录");
            assert_eq!(origin.final_host.as_deref(), Some("127.0.0.1"));
            assert!(
                rates.get("127.0.0.1").is_none_or(|stat| stat.final_host.is_none()),
                "最终主机不能作为重定向落点再记一层"
            );
        }
        transfer_rates().lock().unwrap().remove("localhost");
        transfer_rates().lock().unwrap().remove("127.0.0.1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v2_checksum_mismatch_fails_without_target() {
        let data = vec![55u8; 2 * 1024 * 1024];
        let expected = format!("{:x}", Sha1::digest(&data));
        let dir = crate::util::temp_test_dir("v2-bad-hash");
        let target = dir.join("bad.jar");
        let (port, _) = spawn_rate_range_server(vec![0u8; data.len()], 1024 * 1024, Duration::from_millis(0)).await;
        let task = DlTask::new(
            &super::super::Mirror::new("official", ""),
            &format!("http://127.0.0.1:{port}/bad.jar"),
            target.clone(),
            Some(expected),
            data.len() as u64,
        );
        let result = run(None, vec![task], &Progress::default(), 2).await;
        let err = result.expect_err("哈希不符不能标记成功");
        assert!(err.contains("哈希校验失败"), "{err}");
        assert!(!target.exists(), "校验失败不能留下目标文件");
        assert!(!v2_part_path(&target).exists(), "校验失败应清掉 .v2.part");
        assert!(!part_path(&target).exists(), "校验失败应清掉单连接临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unavailable_primary_uses_backup_source() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let data = vec![73u8; 2 * 1024 * 1024];
        let hash = format!("{:x}", Sha1::digest(&data));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ).await;
            }
        });
        let (backup_port, _) = spawn_rate_range_server(data.clone(), 1024 * 1024, Duration::from_millis(0)).await;
        let dir = crate::util::temp_test_dir("v2-backup-404");
        let target = dir.join("lib.jar");
        let mut task = DlTask::new(
            &super::super::Mirror::new("official", ""),
            &format!("http://127.0.0.1:{bad_port}/lib.jar"),
            target.clone(),
            Some(hash),
            data.len() as u64,
        );
        task.extra_urls.push(format!("http://127.0.0.1:{backup_port}/lib.jar"));
        run(None, vec![task], &Progress::default(), 2).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(!v2_part_path(&target).exists());
        assert!(!resume_path(&target).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v2_cancel_mid_download_releases_and_resumes() {
        let data: Vec<u8> = (0..(9 * 1024 * 1024u32)).map(|i| (i % 251) as u8).collect();
        let size = data.len() as u64;
        let hash = format!("{:x}", Sha1::digest(&data));
        let dir = crate::util::temp_test_dir("v2-cancel-resume");
        let target = dir.join("big.jar");
        let (slow_port, _) = spawn_rate_range_server(data.clone(), 16 * 1024, Duration::from_millis(15)).await;
        let task = DlTask::new(
            &super::super::Mirror::new("official", ""),
            &format!("http://127.0.0.1:{slow_port}/big.jar"),
            target.clone(),
            Some(hash.clone()),
            size,
        );
        let prog = Progress::default();
        let cancel = prog.cancel.clone();
        let meta = resume_path(&target);
        let stopper = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !meta.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(meta.exists(), "等待首份 .meta 超时");
            cancel.store(true, Ordering::SeqCst);
        });
        let result = tokio::time::timeout(Duration::from_secs(20), run(None, vec![task], &prog, 4))
            .await
            .expect("取消后调度器未能及时返回");
        assert_eq!(result.unwrap_err(), "已取消");
        stopper.await.unwrap();
        assert!(!target.exists(), "取消后不能生成目标文件");
        assert_eq!(prog.files_done.load(Ordering::Relaxed), 0, "取消后不能计为完成");
        assert_eq!(
            std::fs::metadata(v2_part_path(&target)).expect("取消后应保留 .v2.part").len(),
            size,
            "取消后 .v2.part 应保留预分配长度"
        );
        let saved: ResumeState = serde_json::from_slice(
            &std::fs::read(resume_path(&target)).expect("取消后应保留 .meta"),
        ).unwrap();
        assert_eq!(saved.version, 1);
        assert_eq!(saved.size, size);
        assert!(
            saved.ranges.iter().any(|(start, _, confirmed)| confirmed > start),
            "断点应包含已确认进度：{:?}",
            saved.ranges
        );
        assert!(saved.ranges.iter().map(|(start, _, confirmed)| confirmed - start).sum::<u64>() < size,
            "cancel fixture must leave some bytes missing");
        // 断点可用于续传：换快源从头以外已确认偏移继续，最终内容一致
        let (fast_port, seen) = spawn_rate_range_server_tracked(data.clone(), 1024 * 1024, Duration::from_millis(0)).await;
        let resume_task = DlTask::new(
            &super::super::Mirror::new("official", ""),
            &format!("http://127.0.0.1:{fast_port}/big.jar"),
            target.clone(),
            Some(hash),
            size,
        );
        run(None, vec![resume_task], &Progress::default(), 4).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert!(!v2_part_path(&target).exists());
        assert!(!resume_path(&target).exists());
        // Record requests synchronously at accept/read, not via the 20 ms polling adapter.
        let seen: Vec<u64> = seen.lock().unwrap().iter().map(|(_, offset)| *offset).collect();
        assert!(!seen.is_empty() && seen.iter().all(|offset| *offset > 0), "续传应只请求缺失字节：{seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tail_two_slow_files_fill_spare_workers() {
        let data: Vec<u8> = (0..1_300_000u32).map(|i| (i % 239) as u8).collect();
        let dir = crate::util::temp_test_dir("v2-tail-two");
        let targets = [dir.join("a.jar"), dir.join("b.jar")];
        let (port, starts) = spawn_rate_range_server_tracked(
            data.clone(),
            64 * 1024,
            Duration::from_millis(5),
        ).await;
        let mirror = super::super::Mirror::new("official", "");
        let tasks = vec![
            DlTask::new(&mirror, &format!("http://127.0.0.1:{port}/a.jar"), targets[0].clone(), None, data.len() as u64),
            DlTask::new(&mirror, &format!("http://127.0.0.1:{port}/b.jar"), targets[1].clone(), None, data.len() as u64),
        ];
        let prog = Progress::default();
        let result = tokio::time::timeout(Duration::from_secs(30), run(None, tasks, &prog, 4))
            .await
            .expect("尾部双文件下载超时");
        result.unwrap();
        assert_eq!(std::fs::read(&targets[0]).unwrap(), data);
        assert_eq!(std::fs::read(&targets[1]).unwrap(), data);
        assert_eq!(prog.files_done.load(Ordering::Relaxed), 2, "两个尾部文件都应完成");
        let starts = starts.lock().unwrap().clone();
        // 无摘要文件禁止跨源拆段，空槽不能叠到同一源上。本测试只证明两文件都完成、
        // 没有因空槽空转失败。拆段阈值本身由 health::tail_split_threshold 单测锁住。
        assert!(
            starts.iter().any(|(_, off)| *off == 0),
            "两个文件都应真正发起下载：{starts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_same_target_is_rejected_while_active() {
        let data = vec![31u8; 2 * 1024 * 1024];
        let hash = format!("{:x}", Sha1::digest(&data));
        let dir = crate::util::temp_test_dir("v2-same-target");
        let target = dir.join("same.jar");
        let (port, seen) = spawn_rate_range_server(data.clone(), 16 * 1024, Duration::from_millis(30)).await;
        let url = format!("http://127.0.0.1:{port}/same.jar");
        let mirror = super::super::Mirror::new("official", "");
        let prog = Progress::default();
        let first_task = DlTask::new(&mirror, &url, target.clone(), Some(hash.clone()), data.len() as u64);
        let first = tokio::spawn(async move { run(None, vec![first_task], &prog, 2).await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while seen.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("首个批次未开始下载");
        let second = DlTask::new(&mirror, &url, target.clone(), Some(hash), data.len() as u64);
        let err = run(None, vec![second], &Progress::default(), 2)
            .await
            .expect_err("同一目标不能并发写入");
        assert!(err.contains("另一个下载批次正在写入"), "{err}");
        first.await.unwrap().expect("首个批次应正常完成");
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn sustained_slow_switch_against_throttled_server() {
        let data: Vec<u8> = (0..(2 * 1024 * 1024u32)).map(|i| (i % 233) as u8).collect();
        let hash = format!("{:x}", Sha1::digest(&data));
        let dir = crate::util::temp_test_dir("v2-sustained-slow");
        let target = dir.join("slow.jar");
        // 慢源走 localhost，快备用源走 127.0.0.1：换源要求不同 host
        let (slow_port, _) = spawn_rate_range_server(data.clone(), 8192, Duration::from_millis(110)).await;
        let (fast_port, fast_seen) = spawn_rate_range_server(data.clone(), 1024 * 1024, Duration::from_millis(0)).await;
        let backup_url = format!("http://127.0.0.1:{fast_port}/slow.jar");
        // 备用源已有近期实测速度，满足「明显更快」条件；测试结束清理
        record_transfer(&backup_url, 4 * 1024 * 1024, Duration::from_millis(100));
        let mut task = DlTask::new(
            &super::super::Mirror::new("official", ""),
            &format!("http://localhost:{slow_port}/slow.jar"),
            target.clone(),
            Some(hash),
            data.len() as u64,
        );
        task.extra_urls.push(backup_url);
        let prog = Progress::default();
        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(45), run(None, vec![task], &prog, 2)).await;
        let elapsed = started.elapsed();
        transfer_rates().lock().unwrap().remove("127.0.0.1");
        transfer_rates().lock().unwrap().remove("localhost");
        let result = result.expect("持续低速换源超时");
        result.unwrap();
        assert!(elapsed >= Duration::from_secs(11), "应经过持续低速观察期才换源：{elapsed:?}");
        assert_eq!(std::fs::read(&target).unwrap(), data);
        let seen = fast_seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "备用源应接手下载");
        assert!(
            seen.iter().all(|offset| *offset > 0),
            "有摘要的文件换源后应从已确认偏移续传，不能整份重下：{seen:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirmed_prefix_ignores_unflushed_pos() {
        let task = DlTask {
            url: "https://prefix.example/a.jar".into(),
            alt_url: None,
            path: PathBuf::from("a.jar"),
            sha1: Some("abc".into()),
            sha512: None,
            extra_urls: Vec::new(),
            size: 16 * 1024 * 1024,
        };
        let job = Job::new(task, vec![src("https://prefix.example/a.jar")], false);
        {
            let segs = job.segs.lock().unwrap();
            segs[0].pos.store(9000, Ordering::SeqCst);
            segs[0].confirmed.store(8192, Ordering::SeqCst);
        }
        assert_eq!(confirmed_prefix(&job), 8192);
    }
}
