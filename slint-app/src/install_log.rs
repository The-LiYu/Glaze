//! 安装任务日志：每次安装一个文件，记录阶段、Java、下载、安装器状态与自动诊断。
//!
//! 同一时间只跑一个安装任务（`DownloadSlot::Install`），所以全局只保留一个当前任务。
//! 资源下载、整合包与基准测试也会经过下载层，没有安装任务时所有函数都是空操作。
//! 所有文本落盘前都过一遍 `logging::scrub`。

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::logging;
use crate::paths;
use crate::util;

/// 最近错误环形缓冲的容量。
const ERR_RING: usize = 8;

static SEQ: AtomicU32 = AtomicU32::new(1);

struct InstallerInfo {
    state: String,
    pid: u32,
}

struct TaskLog {
    id: String,
    path: PathBuf,
    file: std::fs::File,
    started: Instant,
    stage: String,
    stage_started: Instant,
    last_progress: Instant,
    last_log_at: Instant,
    ring: VecDeque<String>,
    installer: Option<InstallerInfo>,
    cancelled: bool,
    finished: bool,
}

fn slot() -> &'static Mutex<Option<TaskLog>> {
    static CURRENT: OnceLock<Mutex<Option<TaskLog>>> = OnceLock::new();
    CURRENT.get_or_init(|| Mutex::new(None))
}

fn has_current() -> bool {
    slot()
        .lock()
        .ok()
        .is_some_and(|guard| guard.as_ref().is_some())
}

impl TaskLog {
    fn write(&mut self, level: &'static str, msg: &str, track: bool) {
        let text = logging::scrub(msg);
        let line = format!(
            "[{}] [{:<5}] task={} {}\n",
            logging::now_text(),
            level,
            self.id,
            text
        );
        let _ = self.file.write_all(line.as_bytes());
        let _ = self.file.flush();
        self.last_log_at = Instant::now();
        if track && matches!(level, "WARN" | "ERROR") {
            if self.ring.len() == ERR_RING {
                self.ring.pop_front();
            }
            self.ring.push_back(format!("[{level}] {text}"));
        }
    }
}

fn with_log<R>(default: R, f: impl FnOnce(&mut TaskLog) -> R) -> R {
    let Ok(mut guard) = slot().lock() else {
        return default;
    };
    match guard.as_mut() {
        Some(task) if !task.finished => f(task),
        _ => default,
    }
}

fn fmt_duration(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

fn start_in(dir: &Path, mc: &str, loader: &str, loader_ver: &str, instance: &str, link_session: bool) -> String {
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("创建安装日志目录失败：{e}");
    }
    let id = format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let stamp = logging::file_stamp();
    let mut path = dir.join(format!("install-{stamp}-{id}.log"));
    let mut extra = 1;
    while path.exists() {
        path = dir.join(format!("install-{stamp}-{id}-{extra}.log"));
        extra += 1;
    }
    let file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("创建安装日志失败：{e}");
            let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
            return id;
        }
    };
    {
        let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = guard.take() {
            if !old.finished {
                old.write("WARN", "上一个安装任务未正常结束，开始新任务时自动关闭", true);
                old.finished = true;
            }
        }
        let now = Instant::now();
        *guard = Some(TaskLog {
            id: id.clone(),
            path: path.clone(),
            file,
            started: now,
            stage: String::new(),
            stage_started: now,
            last_progress: now,
            last_log_at: now,
            ring: VecDeque::new(),
            installer: None,
            cancelled: false,
            finished: false,
        });
    }
    if link_session {
        logging::write_line(
            logging::Level::Info,
            &format!("安装任务日志：{}", path.display()),
        );
    }
    info(&format!(
        "安装任务开始：任务={id} Minecraft={mc} 加载器={loader} 加载器版本={loader_ver} 实例={instance}"
    ));
    id
}

/// 开始一个安装任务，返回任务 id。调用方必须在结束（成功/失败/取消）时调用 `finish`。
pub(crate) fn begin(mc: &str, loader: &str, loader_ver: &str, instance: &str) -> String {
    start_in(&paths::logs_dir(), mc, loader, loader_ver, instance, true)
}

#[cfg(test)]
pub(crate) fn begin_at(dir: &Path, mc: &str, loader: &str, loader_ver: &str, instance: &str) -> String {
    start_in(dir, mc, loader, loader_ver, instance, false)
}

/// 当前或最近一次任务的日志路径，供界面「查看日志」使用。
pub(crate) fn current_path() -> Option<PathBuf> {
    slot()
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|task| task.path.clone()))
}

pub(crate) fn java(path: &str, version: &str) {
    let now = Instant::now();
    with_log((), |task| {
        task.write(
            "INFO",
            &format!("Java：路径={path} 版本={version}"),
            false,
        );
        task.last_progress = now;
    });
}

pub(crate) fn stage(name: &str) {
    with_log((), |task| {
        if task.stage == name {
            return;
        }
        let now = Instant::now();
        if !task.stage.is_empty() {
            let old = task.stage.clone();
            let elapsed = now.saturating_duration_since(task.stage_started);
            task.write(
                "INFO",
                &format!("阶段结束：{old} 耗时={}", fmt_duration(elapsed)),
                false,
            );
        }
        task.stage = name.to_string();
        task.stage_started = now;
        task.last_progress = now;
        task.write("INFO", &format!("阶段开始：{name}"), false);
    });
}

pub(crate) fn info(msg: &str) {
    with_log((), |task| task.write("INFO", msg, false));
}

pub(crate) fn warn(msg: &str) {
    with_log((), |task| task.write("WARN", msg, true));
}

pub(crate) fn error(msg: &str) {
    with_log((), |task| task.write("ERROR", msg, true));
}

pub(crate) fn download_file(
    file: &str,
    source: &str,
    bytes: u64,
    elapsed: Duration,
    retries: u32,
) {
    let speed = if elapsed.as_secs_f64() > 0.0 {
        util::human_speed((bytes as f64 / elapsed.as_secs_f64()) as u64)
    } else {
        "未知".to_string()
    };
    let source = if source.trim().is_empty() { "未知" } else { source };
    let file = if file.trim().is_empty() { "未知" } else { file };
    let now = Instant::now();
    with_log((), |task| {
        task.write(
            "INFO",
            &format!(
                "下载文件：文件={file} 源={source} 字节={bytes} 耗时={} 速度={speed} 重试={retries}",
                fmt_duration(elapsed)
            ),
            false,
        );
        task.last_progress = now;
    });
}

pub(crate) fn installer_state(
    state: &str,
    pid: u32,
    elapsed: Duration,
    since_progress: Duration,
    stage: &str,
) {
    let shown = if stage.trim().is_empty() { "无" } else { stage };
    with_log((), |task| {
        task.write(
            "INFO",
            &format!(
                "安装器状态：state={state} pid={pid} 已用={} 最后进展={} 阶段={shown}",
                util::fmt_elapsed(elapsed.as_secs()),
                util::fmt_elapsed(since_progress.as_secs())
            ),
            false,
        );
        task.installer = Some(InstallerInfo {
            state: state.to_string(),
            pid,
        });
        // 状态切换（例如 Active -> Idle -> SuspectedHang）不是有效进展，不更新 last_progress。
    });
}

pub(crate) fn installer_exit(code: Option<i32>, ok: bool) {
    let code_text = code.map(|c| c.to_string()).unwrap_or_else(|| "未知".to_string());
    let result = if ok { "成功" } else { "失败" };
    let level = if ok { "INFO" } else { "WARN" };
    with_log((), |task| {
        task.write(
            level,
            &format!("安装器退出：退出码={code_text} 结果={result}"),
            !ok,
        );
    });
}

pub(crate) fn mark_cancelled() {
    with_log((), |task| {
        if task.cancelled {
            return;
        }
        task.cancelled = true;
        task.write("INFO", "收到取消请求", false);
    });
}

pub(crate) fn finish(ok: bool) {
    with_log((), |task| {
        let now = Instant::now();
        if !task.stage.is_empty() {
            let old = task.stage.clone();
            let elapsed = now.saturating_duration_since(task.stage_started);
            task.write(
                "INFO",
                &format!("阶段结束：{old} 耗时={}", fmt_duration(elapsed)),
                false,
            );
            task.stage.clear();
        }
        let result = if task.cancelled {
            "取消"
        } else if ok {
            "成功"
        } else {
            "失败"
        };
        let total = now.saturating_duration_since(task.started);
        task.write(
            "INFO",
            &format!("安装任务结束：结果={result} 总耗时={}", fmt_duration(total)),
            false,
        );
        task.finished = true;
    });
}

pub(crate) fn diagnostic(reason: &str) {
    diagnostic_with_detail(reason, None);
}

fn with_log_any<R>(default: R, f: impl FnOnce(&mut TaskLog) -> R) -> R {
    let Ok(mut guard) = slot().lock() else {
        return default;
    };
    match guard.as_mut() {
        Some(task) => f(task),
        None => default,
    }
}

/// 自动诊断块：WARN 起头，缩进 INFO 字段，最后「诊断结束」。
pub(crate) fn diagnostic_with_detail(reason: &str, detail: Option<&str>) {
    if !has_current() {
        return;
    }
    let stats = crate::net::download_stats_summary();
    let memory = match crate::error_report::memory_text() {
        value if value.trim().is_empty() || value == "未知" => "不可获取".to_string(),
        value => value,
    };
    let disk = match util::free_space(&paths::root()) {
        Some(bytes) => util::human_size(bytes),
        None => "不可获取".to_string(),
    };
    let detail = detail.map(str::trim).filter(|s| !s.is_empty());
    with_log_any((), |task| {
        task.write(
            "WARN",
            &format!("诊断开始 reason={reason}"),
            false,
        );
        let now = Instant::now();
        let stage = if task.stage.is_empty() { "无" } else { task.stage.as_str() };
        let stage_age = now.saturating_duration_since(task.stage_started);
        task.write(
            "INFO",
            &format!(
                "  当前阶段={stage} 阶段已运行={}",
                util::fmt_elapsed(stage_age.as_secs())
            ),
            false,
        );
        let state = if task.cancelled {
            "取消请求"
        } else if task.finished {
            "无活动任务"
        } else {
            "进行中"
        };
        task.write("INFO", &format!("  任务状态={state}"), false);
        task.write(
            "INFO",
            &format!(
                "  最后一次有效进展距今={}",
                util::fmt_elapsed(now.saturating_duration_since(task.last_progress).as_secs())
            ),
            false,
        );
        task.write(
            "INFO",
            &format!(
                "  最后一次日志距今={}",
                util::fmt_elapsed(now.saturating_duration_since(task.last_log_at).as_secs())
            ),
            false,
        );
        let process = match &task.installer {
            Some(info) => format!("state={} pid={}", info.state, info.pid),
            None => "无安装器进程".to_string(),
        };
        task.write("INFO", &format!("  进程状态={process}"), false);
        let errors = if task.ring.is_empty() {
            "无".to_string()
        } else {
            task.ring.iter().cloned().collect::<Vec<_>>().join(" || ")
        };
        task.write("INFO", &format!("  最近错误={errors}"), false);
        if detail.is_none() && stats.trim().is_empty() {
            task.write("INFO", "  下载源与连接统计=无", false);
        } else {
            task.write("INFO", "  下载源与连接统计=", false);
            if let Some(line) = detail {
                task.write("INFO", &format!("    {line}"), false);
            }
            for line in stats.lines().filter(|line| !line.trim().is_empty()) {
                task.write("INFO", &format!("    {line}"), false);
            }
        }
        task.write(
            "INFO",
            &format!("  系统资源=进程可用内存 {memory} / 磁盘剩余 {disk}"),
            false,
        );
        task.write("INFO", "诊断结束", false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn task_log_records_header_levels_stages_download_and_diagnostic() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = util::temp_test_dir("install-log");
        let id = begin_at(&dir, "1.21.7", "Forge", "57.0.3", "1.21.7-Forge_57.0.3");
        assert!(!id.is_empty());
        java(r"C:\Users\alice\jdk\bin\java.exe", "21");
        stage("原版底座");
        stage("准备 Java");
        info("普通信息");
        warn("警告 access_token=secret123");
        error("出错 refresh_token=anothersecret");
        download_file(
            "libraries/a.jar",
            "https://bmclapi2.bangbang93.com/a.jar",
            1048576,
            Duration::from_secs(2),
            3,
        );
        installer_state(
            "Active",
            4242,
            Duration::from_secs(5),
            Duration::from_secs(1),
            "Downloading libraries",
        );
        installer_exit(Some(0), true);
        diagnostic("持续低速");
        let path = current_path().expect("当前任务日志路径");
        assert_eq!(path.parent(), Some(dir.as_path()));
        finish(true);
        let text = read(&path);
        assert!(text.contains("Minecraft=1.21.7"), "{text}");
        assert!(text.contains("加载器=Forge"), "{text}");
        assert!(text.contains("加载器版本=57.0.3"), "{text}");
        assert!(text.contains("实例=1.21.7-Forge_57.0.3"), "{text}");
        assert!(text.contains("[INFO"), "{text}");
        assert!(text.contains("[WARN"), "{text}");
        assert!(text.contains("[ERROR"), "{text}");
        assert!(text.contains("阶段开始：原版底座"), "{text}");
        assert!(text.contains("阶段结束：原版底座"), "{text}");
        assert!(text.contains("耗时="), "{text}");
        assert!(text.contains("阶段开始：准备 Java"), "{text}");
        assert!(text.contains("文件=libraries/a.jar"), "{text}");
        assert!(text.contains("源=https://bmclapi2.bangbang93.com/a.jar"), "{text}");
        assert!(text.contains("字节=1048576"), "{text}");
        assert!(text.contains("速度=512 KB/s"), "{text}");
        assert!(text.contains("重试=3"), "{text}");
        assert!(text.contains("state=Active pid=4242"), "{text}");
        assert!(text.contains("退出码=0"), "{text}");
        assert!(text.contains("诊断开始 reason=持续低速"), "{text}");
        assert!(text.contains("当前阶段="), "{text}");
        assert!(text.contains("阶段已运行="), "{text}");
        assert!(text.contains("任务状态=进行中"), "{text}");
        assert!(text.contains("最后一次有效进展距今="), "{text}");
        assert!(text.contains("最后一次日志距今="), "{text}");
        assert!(text.contains("进程状态=state=Active pid=4242"), "{text}");
        assert!(text.contains("最近错误="), "{text}");
        assert!(text.contains("下载源与连接统计="), "{text}");
        assert!(text.contains("系统资源="), "{text}");
        assert!(text.contains("诊断结束"), "{text}");
        // 打码：用户名与令牌不能落盘
        assert!(!text.contains("alice"), "{text}");
        assert!(text.contains(r"C:\Users\***\"), "{text}");
        assert!(!text.contains("secret123"), "{text}");
        assert!(!text.contains("anothersecret"), "{text}");
        assert!(text.contains("access_token=***"), "{text}");
        assert!(text.contains("安装任务结束：结果=成功"), "{text}");
        // finish 之后的调用不再写入
        info("结束后不应写入");
        let after = read(&path);
        assert!(!after.contains("结束后不应写入"), "{after}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_begin_closes_stale_task_with_warn() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir1 = util::temp_test_dir("install-log-stale-a");
        let dir2 = util::temp_test_dir("install-log-stale-b");
        begin_at(&dir1, "1.21.7", "Forge", "57.0.3", "实例一");
        let first = current_path().expect("第一个任务路径");
        begin_at(&dir2, "1.20.1", "Fabric", "0.16.9", "实例二");
        let second = current_path().expect("第二个任务路径");
        assert_ne!(first, second);
        let text = read(&first);
        assert!(text.contains("[WARN"), "{text}");
        assert!(text.contains("上一个安装任务未正常结束"), "{text}");
        finish(true);
        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn diagnostic_after_finish_reports_no_active_task() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = util::temp_test_dir("install-log-noop");
        begin_at(&dir, "1.21.7", "Forge", "57.0.3", "实例");
        finish(true);
        diagnostic("下载失败");
        let path = current_path().expect("已结束任务仍保留路径");
        let text = read(&path);
        assert!(text.contains("诊断开始 reason=下载失败"), "{text}");
        assert!(text.contains("任务状态=无活动任务"), "{text}");
        assert!(text.contains("诊断结束"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
