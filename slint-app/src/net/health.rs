//! 连接健康分类。纯逻辑，不发请求、不碰文件。
//!
//! DNS、TCP、TLS 耗时不在这里。reqwest 不暴露这三段，本阶段不加新 connector。
//! 能记的只有请求发出到首个响应字节的时间，由调度器另存，不进这个类型。

use std::time::Duration;

/// 滑动窗口。单次取样不能单独决定换源。
pub(super) const DEFAULT_WINDOW: Duration = Duration::from_secs(8);
/// 低于下限持续这么久才是持续低速。
pub(super) const DEFAULT_SUSTAIN: Duration = Duration::from_secs(12);
/// 短于这点的下探是波动，不换源。
pub(super) const DEFAULT_DIP: Duration = Duration::from_secs(3);
/// 大文件绝对下限。72 KiB/s 高于它；只有另一源或会话高水位明显更快时，才把 72 KiB/s 判成持续低速。
pub(super) const DEFAULT_LARGE_FLOOR: u64 = 64 * 1024;
/// 与 `v2::SMALL_FILE_MAX` 相同。小文件不因短沉默换源或拼接。
pub(super) const DEFAULT_SMALL_FILE_MAX: u64 = 256 * 1024;
pub(super) const DEFAULT_SMALL_MIN_ELAPSED: Duration = Duration::from_secs(8);
pub(super) const DEFAULT_SLOW_SWITCH_CAP: u32 = 2;
/// 已有停滞判定：间隔大于 5 秒，且字节数小于等待毫秒数（约 1 KB/s）。
pub(super) const STALL_GAP: Duration = Duration::from_secs(5);
/// 有摘要时，已同步字节少于此值就不做重叠核对，整份换源。
pub(super) const OVERLAP_MIN_CONFIRMED: u64 = 4096;
/// 重叠核对取已确认区间的尾部，最多这么多。
pub(super) const OVERLAP_TAIL: u64 = 64 * 1024;
/// 「明显更快」：备用源或会话高水位至少是当前连接的 2 倍。差一点不算证据，均匀慢网不换。
pub(super) const CLEARLY_FASTER: u64 = 2;

#[derive(Clone, Debug)]
pub(super) struct HealthConfig {
    pub window: Duration,
    pub sustain: Duration,
    pub dip: Duration,
    pub large_floor: u64,
    pub small_file_max: u64,
    pub small_min_elapsed: Duration,
    pub slow_switch_cap: u32,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            window: DEFAULT_WINDOW,
            sustain: DEFAULT_SUSTAIN,
            dip: DEFAULT_DIP,
            large_floor: DEFAULT_LARGE_FLOOR,
            small_file_max: DEFAULT_SMALL_FILE_MAX,
            small_min_elapsed: DEFAULT_SMALL_MIN_ELAPSED,
            slow_switch_cap: DEFAULT_SLOW_SWITCH_CAP,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Health {
    Normal,
    Fluctuating,
    SustainedSlow,
    Stalled,
    Timeout,
    Disconnected,
    SourceError,
}

/// 调度器已经观察到的硬故障。速度窗口不覆盖这些。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signal {
    None,
    Stalled,
    Timeout,
    Disconnected,
    SourceError,
}

/// `at` 是本次请求开始后的时间，`bytes` 是这次请求已收到的累计字节。
#[derive(Clone, Copy, Debug)]
pub(super) struct Obs {
    pub at: Duration,
    pub bytes: u64,
}

pub(super) struct HealthInput<'a> {
    pub cfg: &'a HealthConfig,
    pub file_size: u64,
    pub samples: &'a [Obs],
    pub signal: Signal,
    /// 另一个 host 的近期实测或探测速度。没有数字证据就是 `None`。
    pub alternate_bps: Option<u64>,
    /// 本次运行见过的良好吞吐。只升不降，不能拿慢尾自己的速度充数。
    pub high_water: u64,
    pub slow_switches: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HealthVerdict {
    pub health: Health,
    /// 允许走换源。小文件、未持续、没有更快证据、或已到上限时为 false。
    pub switch_allowed: bool,
    /// 小文件在最短耗时之后才标记低速，只给日志，不拼接。
    pub log_only: bool,
}

pub(super) fn classify(input: &HealthInput<'_>) -> HealthVerdict {
    if let Some(health) = health_from_signal(input.signal) {
        return HealthVerdict { health, switch_allowed: false, log_only: false };
    }
    let small = input.file_size < input.cfg.small_file_max;
    let elapsed = input.samples.last().map(|s| s.at).unwrap_or_default();
    let (floor, clearly) = slow_floor(
        window_rate(input.samples, input.cfg.window).unwrap_or(0),
        input.alternate_bps,
        input.high_water,
        input.cfg.large_floor,
    );
    let streak = slow_streak(input.samples, floor);
    let span = sample_span(input.samples);
    let window = window_rate(input.samples, input.cfg.window);
    let sustained = streak >= input.cfg.sustain
        && span >= input.cfg.sustain
        && window.is_some_and(|rate| rate < floor);
    // `dip` 比 `sustain` 短。没过观察期的下探不能升成持续低速。
    let health = if sustained && streak >= input.cfg.dip {
        Health::SustainedSlow
    } else if streak > Duration::ZERO {
        Health::Fluctuating
    } else {
        Health::Normal
    };
    // 小文件在 8 秒之前的沉默或下探不标持续低速，更不能换源。
    if small && elapsed < input.cfg.small_min_elapsed {
        return HealthVerdict {
            health: if health == Health::SustainedSlow { Health::Fluctuating } else { health },
            switch_allowed: false,
            log_only: false,
        };
    }
    let log_only = small && health == Health::SustainedSlow;
    let switch_allowed = health == Health::SustainedSlow
        && !small
        && clearly
        && input.slow_switches < input.cfg.slow_switch_cap;
    HealthVerdict { health, switch_allowed, log_only }
}

fn health_from_signal(signal: Signal) -> Option<Health> {
    match signal {
        Signal::None => None,
        Signal::Stalled => Some(Health::Stalled),
        Signal::Timeout => Some(Health::Timeout),
        Signal::Disconnected => Some(Health::Disconnected),
        Signal::SourceError => Some(Health::SourceError),
    }
}

/// 绝对下限，或「明显更快」参照的一半，取高者。没有明显更快的参照时，只用绝对下限。
fn slow_floor(window_rate: u64, alternate: Option<u64>, high_water: u64, absolute: u64) -> (u64, bool) {
    let reference = alternate.unwrap_or(0).max(high_water);
    let clearly = window_rate > 0 && reference >= window_rate.saturating_mul(CLEARLY_FASTER);
    let floor = if clearly { absolute.max(reference / CLEARLY_FASTER) } else { absolute };
    (floor, clearly)
}

fn sample_span(samples: &[Obs]) -> Duration {
    match (samples.first(), samples.last()) {
        (Some(a), Some(b)) => b.at.saturating_sub(a.at),
        _ => Duration::ZERO,
    }
}

fn window_rate(samples: &[Obs], window: Duration) -> Option<u64> {
    if samples.len() < 2 {
        return None;
    }
    let end = samples.last()?.at;
    let start_at = end.saturating_sub(window);
    let mut idx = 0;
    for (i, sample) in samples.iter().enumerate() {
        if sample.at <= start_at {
            idx = i;
        } else {
            break;
        }
    }
    let span = end.saturating_sub(samples[idx].at);
    if span < Duration::from_millis(200) {
        return None;
    }
    let bytes = samples.last()?.bytes.saturating_sub(samples[idx].bytes);
    Some((bytes as f64 / span.as_secs_f64()) as u64)
}

fn slow_streak(samples: &[Obs], floor: u64) -> Duration {
    let mut streak = Duration::ZERO;
    for pair in samples.windows(2) {
        let dt = pair[1].at.saturating_sub(pair[0].at);
        if dt.is_zero() {
            continue;
        }
        let rate = (pair[1].bytes.saturating_sub(pair[0].bytes) as f64 / dt.as_secs_f64()) as u64;
        if rate < floor {
            streak = streak.saturating_add(dt);
        } else {
            streak = Duration::ZERO;
        }
    }
    streak
}

/// 现有停滞判定，约 1 KB/s 且间隔大于 5 秒。首包不算。
pub(super) fn is_stalled(first_chunk: bool, waited: Duration, bytes: u64) -> bool {
    !first_chunk && waited > STALL_GAP && bytes < waited.as_millis() as u64
}

/// 尾部拆段阈值。高水位只升不降，所以不会掉成慢尾自身的 85%。
pub(super) fn tail_split_threshold(high_water: u64, speed_floor: u64) -> u64 {
    speed_floor.max(high_water / 2)
}

pub(super) fn raise_high_water(current: u64, sample: u64) -> u64 {
    current.max(sample)
}

pub(super) fn overlap_tail_len(confirmed_bytes: u64) -> Option<u64> {
    (confirmed_bytes >= OVERLAP_MIN_CONFIRMED).then_some(confirmed_bytes.min(OVERLAP_TAIL))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum OverlapFault {
    Timeout,
    Transport,
    NoRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverlapVerdict {
    /// 尾部一致。续传点是已确认偏移，不是未刷盘的 `pos`。
    Match { resume_at: u64 },
    /// 内容不同。拒绝拼接。
    Mismatch,
    /// 对方明确返回整文件，不能拼接，但可以重新下载并核验摘要。
    WholeFileOnly,
    /// 超时、传输失败或无法验证响应区间。不是内容不一致。
    Unverified,
}

pub(super) fn overlap_verdict(confirmed: u64, local_tail: &[u8], remote: Result<&[u8], OverlapFault>) -> OverlapVerdict {
    match remote {
        Err(_) => OverlapVerdict::Unverified,
        Ok(remote) if !local_tail.is_empty() && remote == local_tail => {
            OverlapVerdict::Match { resume_at: confirmed }
        }
        Ok(_) => OverlapVerdict::Mismatch,
    }
}

/// 重试/超时文案映射。只用于计数和分类，不决定拼接。
pub(super) fn signal_from_failure(msg: &str) -> Signal {
    let lower = msg.to_ascii_lowercase();
    if msg.contains("连接过慢") {
        Signal::Stalled
    } else if msg.contains("无数据") || lower.contains("timed out") || lower.contains("timeout") {
        Signal::Timeout
    } else if msg.starts_with("HTTP") {
        Signal::SourceError
    } else {
        Signal::Disconnected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steady(rate: u64, secs: u64) -> Vec<Obs> {
        let mut samples = vec![Obs { at: Duration::ZERO, bytes: 0 }];
        let mut bytes = 0u64;
        for sec in 1..=secs {
            bytes = bytes.saturating_add(rate);
            samples.push(Obs { at: Duration::from_secs(sec), bytes });
        }
        samples
    }

    fn verdict(file_size: u64, samples: &[Obs], alternate: Option<u64>, high_water: u64, switches: u32) -> HealthVerdict {
        classify(&HealthInput {
            cfg: &HealthConfig::default(),
            file_size,
            samples,
            signal: Signal::None,
            alternate_bps: alternate,
            high_water,
            slow_switches: switches,
        })
    }

    #[test]
    fn sustained_slow_72kib_with_faster_alternate_allows_switch() {
        let samples = steady(72 * 1024, 12);
        let v = verdict(16 * 1024 * 1024, &samples, Some(2 * 1024 * 1024), 0, 0);
        assert_eq!(v.health, Health::SustainedSlow);
        assert!(v.switch_allowed);
        assert!(!v.log_only);
    }

    #[test]
    fn two_second_dip_is_fluctuating_and_does_not_switch() {
        let mut samples = steady(2 * 1024 * 1024, 10);
        let bytes = samples.last().unwrap().bytes + 8 * 1024;
        samples.push(Obs { at: Duration::from_secs(12), bytes });
        let v = verdict(16 * 1024 * 1024, &samples, Some(2 * 1024 * 1024), 2 * 1024 * 1024, 0);
        assert_eq!(v.health, Health::Fluctuating);
        assert!(!v.switch_allowed);
    }

    #[test]
    fn small_file_short_silence_does_not_switch() {
        let samples = [
            Obs { at: Duration::ZERO, bytes: 0 },
            Obs { at: Duration::from_secs(1), bytes: 40 * 1024 },
            Obs { at: Duration::from_secs(3), bytes: 40 * 1024 },
        ];
        let v = verdict(100 * 1024, &samples, Some(2 * 1024 * 1024), 2 * 1024 * 1024, 0);
        assert!(!v.switch_allowed);
        assert_ne!(v.health, Health::SustainedSlow);
        assert!(!v.log_only);
    }

    #[test]
    fn uniform_slow_without_faster_sample_does_not_switch() {
        let samples = steady(72 * 1024, 12);
        let v = verdict(16 * 1024 * 1024, &samples, None, 72 * 1024, 0);
        assert!(!v.switch_allowed);
        assert_ne!(v.health, Health::SustainedSlow);
    }

    #[test]
    fn overlap_mismatch_refuses_splice() {
        let verdict = overlap_verdict(8192, b"same-tail", Ok(b"other-tail"));
        assert_eq!(verdict, OverlapVerdict::Mismatch);
    }

    #[test]
    fn overlap_match_resumes_at_confirmed_offset() {
        let confirmed = 8192u64;
        let unflushed_pos = 9000u64;
        let verdict = overlap_verdict(confirmed, b"same-tail", Ok(b"same-tail"));
        assert_eq!(verdict, OverlapVerdict::Match { resume_at: confirmed });
        assert_ne!(confirmed, unflushed_pos);
    }

    #[test]
    fn overlap_transport_failure_is_not_mismatch() {
        for fault in [OverlapFault::Timeout, OverlapFault::Transport, OverlapFault::NoRange] {
            let verdict = overlap_verdict(8192, b"same-tail", Err(fault));
            assert_eq!(verdict, OverlapVerdict::Unverified);
            assert_ne!(verdict, OverlapVerdict::Mismatch);
        }
    }

    #[test]
    fn slow_switch_cap_stops_further_switches() {
        let samples = steady(72 * 1024, 12);
        let capped = verdict(16 * 1024 * 1024, &samples, Some(2 * 1024 * 1024), 0, DEFAULT_SLOW_SWITCH_CAP);
        assert_eq!(capped.health, Health::SustainedSlow);
        assert!(!capped.switch_allowed);
        let open = verdict(16 * 1024 * 1024, &samples, Some(2 * 1024 * 1024), 0, DEFAULT_SLOW_SWITCH_CAP - 1);
        assert!(open.switch_allowed);
    }

    #[test]
    fn high_water_split_threshold_does_not_collapse_to_slow_tail() {
        let mut high_water = raise_high_water(0, 2_000_000);
        for _ in 0..30 {
            high_water = raise_high_water(high_water, 72 * 1024);
        }
        assert_eq!(high_water, 2_000_000);
        let speed_floor = 256 * 1024;
        let threshold = tail_split_threshold(high_water, speed_floor);
        let decayed = (72 * 1024) * 85 / 100;
        assert!(threshold > decayed, "threshold {threshold} collapsed toward the 72 KiB/s tail");
        assert_eq!(threshold, speed_floor.max(high_water / 2));
        let from_tail_alone = tail_split_threshold(72 * 1024, speed_floor);
        assert_ne!(from_tail_alone, decayed);
        assert!(from_tail_alone >= speed_floor);
    }

    #[test]
    fn stall_predicate_is_about_1kb_per_sec_over_5s() {
        let waited = Duration::from_secs(5) + Duration::from_millis(1);
        let limit = waited.as_millis() as u64;
        assert!(is_stalled(false, waited, limit - 1));
        assert!(!is_stalled(false, waited, limit));
        assert!(!is_stalled(false, STALL_GAP, 0), "gap must be greater than 5s");
        assert!(!is_stalled(true, Duration::from_secs(30), 1), "first chunk is not a stall");
        // 5 秒收到约 1 KB/s 以下才停滞；72 KiB/s 远高于此。
        assert!(!is_stalled(false, waited, 72 * 1024));
    }
}
