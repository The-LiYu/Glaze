//! 启动器会话日志：分级、每次启动一个文件、旧日志自动清理、敏感信息打码。
//!
//! 参考 PCL 的日志模型：Info / Warn / Error 落盘，Trace 留给排障细节；
//! 日志文件放到 `logs/launcher-<时间>.log`，只保留最近若干份。
//! 这里刻意不依赖额外 crate：时间走 Win32 的本地时间，其他平台退回 UTC。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::paths;

/// 保留最近多少份会话日志（含本次）。
const KEEP_LOGS: usize = 10;
/// 单个会话日志的写入上限，防止死循环刷爆磁盘。
const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
/// crash.log 超过这个大小就先滚成 crash.old.log。
const MAX_CRASH_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Trace,
    Info,
    Warn,
    Error,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Trace => "TRACE",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

struct Sink {
    file: std::fs::File,
    written: u64,
    capped: bool,
}

struct Logger {
    sink: Mutex<Sink>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();
/// 本次会话日志的路径。错误报告导出要原样带上这份文件。
static CURRENT: OnceLock<PathBuf> = OnceLock::new();

/// 启动时调用一次，位置在 `paths::init()` 与游戏目录设置之后。
pub(crate) fn init(settings: &crate::settings::Settings) {
    if LOGGER.get().is_some() {
        return;
    }
    let dir = paths::logs_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("创建日志目录失败：{e}");
        return;
    }
    rotate_logs(&dir, KEEP_LOGS.saturating_sub(1));
    rotate_crash(&dir);

    let stamp = clock().1;
    let mut path = dir.join(format!("launcher-{stamp}.log"));
    let mut seq = 1;
    while path.exists() {
        path = dir.join(format!("launcher-{stamp}-{seq}.log"));
        seq += 1;
    }
    let file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("创建会话日志失败：{e}");
            return;
        }
    };
    let logger = Logger {
        sink: Mutex::new(Sink { file, written: 0, capped: false }),
    };
    if LOGGER.set(logger).is_err() {
        return;
    }
    let _ = CURRENT.set(path.clone());

    write_line(Level::Info, &format!("===== Glaze {} 启动 =====", env!("CARGO_PKG_VERSION")));
    write_line(Level::Info, &format!("会话日志：{}", path.display()));
    write_line(
        Level::Info,
        &format!("系统：{} / {}", std::env::consts::OS, std::env::consts::ARCH),
    );
    if let Ok(exe) = std::env::current_exe() {
        write_line(Level::Info, &format!("进程：{}", exe.display()));
    }
    write_line(Level::Info, &format!("根目录：{}", paths::root().display()));
    write_line(Level::Info, &format!("游戏目录：{}", paths::game_dir().display()));
    write_line(Level::Info, &format!("缓存目录：{}", paths::cache_dir().display()));
    write_line(
        Level::Info,
        &format!(
            "下载：引擎={} 线程={} 源={} 代理={}",
            if settings.download_engine.is_empty() { "v2" } else { settings.download_engine.as_str() },
            settings.download_threads,
            if settings.mirror.is_empty() { "official" } else { settings.mirror.as_str() },
            if !settings.proxy_enabled {
                "关闭"
            } else if settings.proxy_mode == "custom" {
                "手动"
            } else {
                "自动跟随"
            }
        ),
    );
    write_line(Level::Info, &format!("账号：{} 个", settings.accounts.len()));
    if !settings.java_path.trim().is_empty() {
        write_line(Level::Info, &format!("Java：{}", settings.java_path.trim()));
    }
}

/// 本次会话日志文件；初始化失败时为 None。
pub(crate) fn current_path() -> Option<PathBuf> {
    CURRENT.get().cloned()
}

/// 给人看的完整时间（报告正文用）。
pub(crate) fn now_text() -> String {
    clock().0
}

/// 文件名用的紧凑时间（导出报告默认名用）。
pub(crate) fn file_stamp() -> String {
    clock().1
}

pub(crate) fn write_line(level: Level, msg: &str) {
    let Some(logger) = LOGGER.get() else {
        // 初始化失败或测试环境：至少让警告/错误可见
        if level >= Level::Warn {
            eprintln!("[{}] {}", level.label(), scrub(msg));
        }
        return;
    };
    let Ok(mut sink) = logger.sink.lock() else {
        return;
    };
    if sink.capped {
        return;
    }
    let thread = std::thread::current().name().unwrap_or("main").to_string();
    let line = format!(
        "[{}] [{:<5}] [{}] {}\n",
        clock().0,
        level.label(),
        thread,
        scrub(msg)
    );
    let len = line.len() as u64;
    if sink.written.saturating_add(len) > MAX_LOG_BYTES {
        let note = format!(
            "[{}] [WARN ] 日志超过 {} MiB，后续内容不再写入\n",
            clock().0,
            MAX_LOG_BYTES / 1024 / 1024
        );
        let _ = sink.file.write_all(note.as_bytes());
        let _ = sink.file.flush();
        sink.capped = true;
        return;
    }
    if sink.file.write_all(line.as_bytes()).is_ok() {
        sink.written = sink.written.saturating_add(len);
    }
    // 逐行刷盘：崩溃前最后几行最关键，这点开销可以接受
    let _ = sink.file.flush();
}

/// 时间：`(完整时间, 文件名用的紧凑时间)`。
#[cfg(windows)]
fn clock() -> (String, String) {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    let full = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let compact = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    (full, compact)
}

#[cfg(not(windows))]
fn clock() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    (
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}.000 UTC"),
        format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}"),
    )
}

/// Howard Hinnant 的 civil_from_days（公历，1970-01-01 起）
#[cfg(not(windows))]
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

/// 清掉多余的历史会话日志，只留最新的 `keep` 份。
fn rotate_logs(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("launcher-") && n.ends_with(".log"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    let excess = files.len().saturating_sub(keep);
    for p in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(p);
    }
}

/// crash.log 太大时滚成 crash.old.log，避免无限增长。
fn rotate_crash(dir: &Path) {
    let path = dir.join("crash.log");
    let too_big = std::fs::metadata(&path)
        .map(|m| m.len() > MAX_CRASH_BYTES)
        .unwrap_or(false);
    if !too_big {
        return;
    }
    let old = dir.join("crash.old.log");
    let _ = std::fs::remove_file(&old);
    let _ = std::fs::rename(&path, &old);
}

/// 日志里不该出现令牌与用户名。PCL 在落盘前同样会做打码。
pub(crate) fn scrub(text: &str) -> String {
    let mut s = text.to_string();
    for marker in ["\\Users\\", "/Users/", "/home/"] {
        s = mask_after_marker(&s, marker);
    }
    mask_credentials(&s)
}

/// `C:\Users\alice\...` → `C:\Users\***\...`
fn mask_after_marker(text: &str, marker: &str) -> String {
    let marker_lower = marker.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.to_ascii_lowercase().find(&marker_lower) {
        let cut = pos + marker.len();
        let (before, after) = rest.split_at(cut);
        out.push_str(before);
        // JSON 里的 Windows 路径会写成 `C:\\Users\\alice`，标记后多一个分隔符转义，
        // 消费掉它再遮用户名，避免用户名原样残留。
        let after = after.strip_prefix(['\\', '/']).unwrap_or(after);
        let end = after
            .find(['\\', '/', '"', '\'', ' ', '\t', '\n', '\r', ')', '）', ',', '，', ';', '；'])
            .unwrap_or(after.len());
        out.push_str("***");
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// 同时处理 JSON、查询字符串、HTTP 头和游戏参数。只在 ASCII 分隔符处切片。
fn mask_credentials(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-')) {
            i += 1;
        }
        let key = &lower[start..i];
        let flag = lower[..start].ends_with("--");
        match key {
            "access_token" | "accesstoken" | "access-token"
            | "refresh_token" | "refreshtoken" | "refresh-token"
            | "identitytoken" | "idtoken" | "rpsticket"
            | "client_secret" | "clientsecret" | "client_token" | "clienttoken"
            | "device_code" | "devicecode" | "authorization" | "bearer"
            | "token" | "auth_session" | "curseforge_key" | "curseforgekey"
            | "x-api-key" | "api_key" | "apikey"
            | "password" | "passwd" | "pwd" | "passphrase" | "proxypassword" => {}
            _ if key.ends_with("_access_token")
                || key.ends_with("_refresh_token")
                || key.ends_with("_token")
                || key.ends_with("-token")
                || key.ends_with("_password")
                || key.ends_with("_secret")
                || key.ends_with("-secret") => {}
            "session" if flag => {}
            _ => continue,
        }

        let rest = &lower[i..];
        let after_key = rest.strip_prefix(['"', '\'']).unwrap_or(rest);
        let sep = after_key.trim_start_matches([' ', '\t']);
        let value = if let Some(v) = sep.strip_prefix([':', '=']) {
            v.trim_start_matches([' ', '\t'])
        } else if flag && sep.starts_with(',') {
            sep[1..].trim_start_matches([' ', '\t'])
        } else if (flag || key == "bearer") && sep.len() < after_key.len() {
            sep
        } else {
            continue;
        };

        let mut quoted = value.as_bytes().first().copied().filter(|c| matches!(c, b'"' | b'\''));
        i = text.len() - value.len() + usize::from(quoted.is_some());
        if key == "authorization" && quoted.is_none() {
            for scheme in ["bearer", "basic"] {
                if let Some(rest) = lower[i..].strip_prefix(scheme) {
                    if rest.starts_with([' ', '\t']) {
                        let value = rest.trim_start_matches([' ', '\t']);
                        quoted = value.as_bytes().first().copied().filter(|c| matches!(c, b'"' | b'\''));
                        i = text.len() - value.len() + usize::from(quoted.is_some());
                    }
                    break;
                }
            }
        }
        let value_start = i;
        while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
            if let Some(quote) = quoted {
                if bytes[i] == quote {
                    break;
                }
                if bytes[i] == b'\\' && matches!(bytes.get(i + 1), Some(b'"' | b'\'' | b'\\')) {
                    i += 1;
                }
            } else if matches!(bytes[i], b'&' | b'"' | b'\'' | b' ' | b'\t' | b',' | b'}' | b']') {
                break;
            }
            i += 1;
        }
        if i > value_start {
            out.push_str(&text[last..value_start]);
            out.push_str("***");
            last = i;
        }
    }
    out.push_str(&text[last..]);
    out
}

#[macro_export]
macro_rules! log_trace {
    ($($arg:tt)*) => {
        $crate::logging::write_line($crate::logging::Level::Trace, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::write_line($crate::logging::Level::Info, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::logging::write_line($crate::logging::Level::Warn, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::logging::write_line($crate::logging::Level::Error, &format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_masks_tokens() {
        let text = "url?access_token=abc123&refresh_token=def456 Authorization: Bearer xyz.789";
        let out = scrub(text);
        assert!(!out.contains("abc123"), "{out}");
        assert!(!out.contains("def456"), "{out}");
        assert!(!out.contains("xyz.789"), "{out}");
        assert!(out.contains("access_token=***"));
        assert!(out.contains("refresh_token=***"));
    }

    #[test]
    fn scrub_covers_game_credentials_and_keeps_context() {
        for sample in [
            r#"{"accessToken":"mock-a","refreshToken":"mock-b","clientToken":"mock-c"}"#,
            "access_token=mock-a&refresh_token=mock-b&client_secret=mock-c",
            "ms_refresh_token=mock-a AUTH_ACCESS_TOKEN=mock-b deviceCode: mock-c",
            "--accessToken mock-a --session=token:mock-b:uuid",
            r#"["--accessToken", "mock-a", "--session", "token:mock-b:id"]"#,
            "--accessToken='mock-a' --session \"mock-b\"",
            "token:mock-a:uuid Bearer\tmock-b",
            "Authorization: BeArEr   mock-a\nAuthorization:\tBasic mock-b",
            "Authorization: Bearer \"mock-a\" X-API-Key: mock-b",
            "curseforge_key=mock-a apiKey: mock-b",
            r#"{"clientSecret":"mock-a \"mock-b\" mock-c"}"#,
        ] {
            let out = scrub(&format!("前文 {sample} 后文"));
            assert!(!out.contains("mock-"), "{out}");
            assert!(out.starts_with("前文 ") && out.ends_with(" 后文"), "{out}");
            assert_eq!(scrub(&out), out);
        }
        let normal = "session started, token count=12, curseforge_key_mode=personal --gameDir 世界";
        assert_eq!(scrub(normal), normal);
    }

    #[test]
    fn scrub_masks_user_names_in_paths() {
        let text = r"C:\Users\alice\.minecraft /home/bob/.minecraft /Users/carol/x";
        let out = scrub(text);
        assert!(!out.contains("alice"), "{out}");
        assert!(!out.contains("bob"), "{out}");
        assert!(!out.contains("carol"), "{out}");
        assert!(out.contains(r"C:\Users\***\"));
        assert!(out.contains("/home/***"));

        // JSON 转义后的 Windows 路径（双反斜杠）也不能残留用户名
        let escaped = r#"path":"C:\\Users\\alice\\AppData\\Local\\Glaze""#;
        let out = scrub(escaped);
        assert!(!out.contains("alice"), "{out}");
        assert!(out.contains("***"), "{out}");

        // 小写路径与中文括号包裹上下文也正确打码并保留标点
        let wrapped = r"出处（c:\users\mockuser\.minecraft）";
        let out = scrub(wrapped);
        assert_eq!(out, r"出处（c:\users\***\.minecraft）");
    }

    #[test]
    fn scrub_masks_password_and_suffix_credentials() {
        let text = "password=hunter2 passwd:abc pwd=xyz my_token=tok-123 x-secret:sec-456 -Dhttp.proxyPassword=mock-proxy identityToken=mock-id rpsTicket=mock-rps";
        let out = scrub(text);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(!out.contains("abc"), "{out}");
        assert!(!out.contains("xyz"), "{out}");
        assert!(!out.contains("tok-123"), "{out}");
        assert!(!out.contains("sec-456"), "{out}");
        assert!(!out.contains("mock-proxy"), "{out}");
        assert!(!out.contains("mock-id"), "{out}");
        assert!(!out.contains("mock-rps"), "{out}");
    }

    #[test]
    fn scrub_keeps_normal_text() {
        let text = "下载完成：120 个文件，耗时 3.2s";
        assert_eq!(scrub(text), text);
    }

    #[test]
    fn rotate_keeps_newest_files() {
        let dir = crate::util::temp_test_dir("log-rotate");
        for i in 0..5 {
            std::fs::write(dir.join(format!("launcher-2026010{i}-000000.log")), b"x").unwrap();
        }
        std::fs::write(dir.join("crash.log"), b"x").unwrap();
        rotate_logs(&dir, 2);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("launcher-"))
            .collect();
        left.sort();
        assert_eq!(left.len(), 2);
        assert!(left[0].contains("20260103"));
        assert!(left[1].contains("20260104"));
        assert!(dir.join("crash.log").exists(), "非会话日志不能被清理");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
