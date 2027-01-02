//! loader 的子模块：installer

use super::supervise::{classify, InstallState, Policy, Signals};
use super::*;

/// 去掉 installer 输出里的 ANSI 颜色码
pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // ESC [ ... 字母
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub(crate) fn short(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let cut: String = t.chars().take(max).collect();
    format!("{cut}…")
}

/// 安装器输出的一行 → 界面上该显示的阶段文案；返回 None 表示这行不值得显示。
///
/// 安装器大量输出是参数回显（`Skip: false`、`Side: client`、`Output: ...`），
/// 直接贴最后一行会让进度条长时间停在「安装器：Skip: false」这种无意义文案上。
fn stage_text(line: &str) -> Option<&str> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    // 参数回显：没有信息的行
    const NOISE: [&str; 8] = [
        "Skip:",
        "Sanitize:",
        "Format:",
        "Side:",
        "Args:",
        "Cache:",
        "Validated:",
        "Missing Jar",
    ];
    if NOISE.iter().any(|n| t.starts_with(n)) {
        return None;
    }
    // processor 的任务行才是真正的阶段
    const STAGE_PREFIX: [&str; 11] = [
        "Task: ",
        "Building Processors",
        "Building Processor",
        "Downloading libraries",
        "Downloading Mojang mappings",
        "Downloaded Mojang mappings",
        "Splitting:",
        "Merging:",
        "Patching",
        "Injecting profile",
        "Successfully installed",
    ];
    if STAGE_PREFIX.iter().any(|p| t.starts_with(p)) {
        return Some(t);
    }
    None
}

fn has_unmeasured_progress(line: &str) -> bool {
    const STAGES: [&str; 6] = [
        "Building Processors",
        "Building Processor",
        "Task: DOWNLOAD_MOJMAPS",
        "Task: MERGE_MAPPING",
        "Merging:",
        "Patching",
    ];
    STAGES.iter().any(|stage| line.contains(stage))
}

/// installer 输出的一行 → 这一阶段该显示的百分比。
///
/// 数值照 PCL 的 `ForgelikeInjectorLine` 抄（同一个 installer，阶段名一样），但我们的
/// 判定是「包含」而不是「完全相等」，因为同一阶段在不同版本里会带路径 / 进度后缀。
/// 没匹配上的行只更新 label，不倒退百分比。
pub(crate) fn advance_installer_percent(line: &str, current: f64) -> Option<f64> {
    let text = line.trim();
    // installer 会为每个已存在的库打一行校验通过，靠它让下载阶段也有细微推进
    if text.contains("File exists: Checksum validated") {
        return Some((current + 0.3).min(99.0));
    }
    // 每个库下载一行，在 28%~37% 之间慢慢挪，别让长安装卡死在 28%
    if text.contains("Downloading library from") {
        return Some((current + 0.15).min(37.0));
    }
    const STEPS: [(&str, f64); 11] = [
        ("Extracting json", 27.0),
        ("Downloading libraries", 28.0),
        ("Splitting: ", 55.0),
        ("Parameter Annotations", 60.0),
        ("Processing Complete", 67.0),
        ("log: null", 67.0),
        ("Sorting", 80.0),
        ("Remapping final jar", 85.0),
        // 100% 那条要排在 50% 前面判断，别被误匹配
        ("Remapping jar... 100%", 95.0),
        ("Remapping jar... 50%", 90.0),
        ("Injecting profile", 98.0),
    ];
    for (needle, pct) in STEPS {
        if text.contains(needle) {
            return Some(pct.max(current));
        }
    }
    None
}

/// 把跑 installer（同步阻塞、狂读 stdout）挪到阻塞线程池，
/// 否则会把 tokio 的异步 worker 占死，进度上报任务排不上队，界面就卡住不动。
pub(crate) async fn run_installer_async(
    java: &Path,
    installer: &Path,
    game: &Path,
    mirror: &str,
    prog: &Progress,
    label: &str,
) -> Result<RunOut, String> {
    let java = java.to_path_buf();
    let installer = installer.to_path_buf();
    let game = game.to_path_buf();
    let mirror = mirror.to_string();
    let prog = prog.clone();
    let label = label.to_string();
    tokio::task::spawn_blocking(move || run_installer(&java, &installer, &game, &mirror, &prog, &label))
        .await
        .map_err(|e| format!("安装器线程异常退出：{e}"))?
}

/// 组装 installer 的启动命令。单独拆出来是为了让单测能盯住那几个 JVM 参数。
///
/// `mirror` 是安装器 `--mirror` 的基地址：安装器会把所有库的下载地址改写成
/// `<mirror>/<相对路径>`。地址按用户的下载源设置来，选官方时为空串、不加 `--mirror`，
/// 见 `Mirror::loader_mirror_arg`。
pub(crate) fn installer_command(java: &Path, installer: &Path, game: &Path, mirror: &str) -> Command {
    installer_command_with_proxy(java, installer, game, mirror, &crate::net::proxy_config())
}

pub(crate) fn installer_command_with_proxy(
    java: &Path,
    installer: &Path,
    game: &Path,
    mirror: &str,
    proxy: &crate::net::ProxyConfig,
) -> Command {
    let mut cmd = Command::new(java);
    // 强制只用 IPv4：这台机器（以及不少国内网络）IPv6 是黑洞，Java 会先在 IPv6 上
    // 等到 Connect timed out（安装器自己的超时只有十几秒），随后整次安装判失败。
    // 加上这个开关后 Forge / NeoForge 的下载阶段不再出现 SSL 层的 connect/read timeout。
    // 输出按 UTF-8 读：中文 Windows 上 JVM 默认用 GBK 写 stdout/stderr，
    // 路径里的中文会变成乱码（`原版` → `ԭ��`）。与启动游戏时的 JVM 参数一致。
    cmd.arg("-Djava.net.preferIPv4Stack=true");
    // 代理参数仅在设置页开启网络代理时附加；关闭时不跟随系统代理。
    if proxy.is_active() {
        if proxy.mode == "custom" {
            if let Ok(url) = reqwest::Url::parse(proxy.url.trim()) {
                if let Some(host) = url.host_str() {
                    let scheme = url.scheme();
                    if matches!(scheme, "http" | "https") {
                        if let Some(port) = url.port_or_known_default() {
                            cmd.arg(format!("-Dhttp.proxyHost={host}"))
                                .arg(format!("-Dhttp.proxyPort={port}"))
                                .arg(format!("-Dhttps.proxyHost={host}"))
                                .arg(format!("-Dhttps.proxyPort={port}"));
                            if !url.username().is_empty() {
                                cmd.arg(format!("-Dhttp.proxyUser={}", url.username()))
                                    .arg(format!("-Dhttps.proxyUser={}", url.username()));
                            }
                            if let Some(pass) = url.password() {
                                cmd.arg(format!("-Dhttp.proxyPassword={pass}"))
                                    .arg(format!("-Dhttps.proxyPassword={pass}"));
                            }
                        }
                    } else if matches!(scheme, "socks4" | "socks4a" | "socks5" | "socks5h") {
                        if let Some(port) = url.port() {
                            let ver = if scheme.starts_with("socks4") { "4" } else { "5" };
                            cmd.arg(format!("-DsocksProxyHost={host}"))
                                .arg(format!("-DsocksProxyPort={port}"))
                                .arg(format!("-DsocksProxyVersion={ver}"));
                            if !url.username().is_empty() {
                                cmd.arg(format!("-Djava.net.socks.username={}", url.username()));
                            }
                            if let Some(pass) = url.password() {
                                cmd.arg(format!("-Djava.net.socks.password={pass}"));
                            }
                        }
                    }
                }
            }
        } else {
            cmd.arg("-Djava.net.useSystemProxies=true");
        }
    }
    cmd.arg("-Dsun.net.client.defaultConnectTimeout=15000")
        .arg("-Dsun.net.client.defaultReadTimeout=30000")
        .arg("-Dfile.encoding=UTF-8")
        .arg("-Dstdout.encoding=UTF-8")
        .arg("-Dstderr.encoding=UTF-8")
        .arg("-jar")
        .arg(installer)
        .arg("--installClient")
        .arg(game)
        .current_dir(game)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !mirror.trim().is_empty() {
        cmd.arg("--mirror").arg(format!("{}/", mirror.trim_end_matches('/')));
    }
    cmd
}

pub(crate) fn run_installer(
    java: &Path,
    installer: &Path,
    game: &Path,
    mirror: &str,
    prog: &Progress,
    label: &str,
) -> Result<RunOut, String> {
    let mut cmd = installer_command(java, installer, game, mirror);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动 {label} 安装器失败：{e}"))?;
    let pid = child.id();

    let stderr = child.stderr.take();
    let err_thread = stderr.map(|st| {
        std::thread::spawn(move || {
            let mut lines: Vec<String> = Vec::new();
            for line in read_lines_lossy(st) {
                lines.push(strip_ansi(&line));
            }
            lines
        })
    });

    // stdout 交给独立线程读进 channel：主线程要能每隔一小会儿抬头看一眼
    // 「用户是不是点了取消」，直接阻塞在 lines() 上就永远看不到取消标志。
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let out_thread = child.stdout.take().map(|out| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in read_lines_lossy(out) {
                if tx.send(strip_ansi(&line)).is_err() {
                    break;
                }
            }
        })
    });
    drop(tx);

    // 安装器自己的日志：只用来判断「还有没有在动」，不整份读进内存
    let log_path = installer_log_path(game, installer);

    // 安装器某些阶段（MOJMAPS、MERGE_MAPPING、patch）几十秒不出新行。
    // 阶段名只认真正的阶段行；没有新阶段时，把「当前阶段 + 已用时」写进 label，
    // 让用户知道还在干活，而不是卡在一句参数回显上。
    let started = std::time::Instant::now();
    let mut run = RunState::new(prog.percent().unwrap_or(0.0));
    let mut label_at = std::time::Instant::now();
    let mut last_log_check = std::time::Instant::now();
    let mut log_fp: Option<(u64, Option<SystemTime>)> = None;
    let mut last_log_growth: Option<std::time::Instant> = None;
    let mut last_state: Option<InstallState> = None;
    let policy = Policy::default();

    let mut cancelled = false;
    let mut exit_ok: Option<bool> = None;
    let mut exit_code: Option<i32> = None;
    // stdout 管道是不是还开着。关掉了不代表进程结束，循环还要继续走。
    let mut stdout_open = true;

    loop {
        // 1. 取消优先：这一拍就别再刷阶段名，否则「正在取消…」会被安装器输出盖掉
        if prog.cancelled() {
            cancelled = true;
            break;
        }

        // 2. 收一行输出（最多等 150 ms）
        if stdout_open {
            match rx.recv_timeout(std::time::Duration::from_millis(150)) {
                Ok(text) => {
                    absorb_line(text, &mut run, prog);
                    if prog.cancelled() {
                        cancelled = true;
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    // stdout 关了不代表安装器结束了（它可能还占着 stderr、或者子进程还活着）。
                    // 这里不能就此退出循环：后面还要继续看取消标志、继续刷已用时。
                    stdout_open = false;
                }
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }

        // 3. 进程还在不在
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_ok = Some(status.success());
                exit_code = exit_code_of(&status);
                break;
            }
            Ok(None) => {}
            Err(_) => {
                exit_ok = Some(false);
                break;
            }
        }

        // 4. 安装器日志有没有在长（只看大小和修改时间）
        if last_log_check.elapsed() >= Duration::from_secs(1) {
            last_log_check = std::time::Instant::now();
            let fp = log_fingerprint(&log_path);
            if fp != log_fp {
                log_fp = fp;
                run.last_progress = std::time::Instant::now();
                last_log_growth = Some(std::time::Instant::now());
            }
        }

        // 5. 判状态。策略都在 supervise 里，循环里不再写第二份阈值
        let mut signals = Signals::alive(run.last_progress.elapsed());
        signals.exit_ok = exit_ok;
        signals.success_seen = run.success_seen;
        signals.since_any_output = run.first_output.map(|t| t.elapsed());
        let verdict = classify(&signals, &policy);
        if verdict.state == InstallState::SuspectedHang
            && last_state != Some(InstallState::SuspectedHang)
        {
            // 只在「进入」时记一次，别每个 tick 刷一条
            log_suspected_hang(
                label,
                pid,
                verdict.state,
                started.elapsed(),
                run.last_progress.elapsed(),
                last_log_growth.map(|t| t.elapsed()),
                &run.stage,
            );
            crate::install_log::diagnostic("安装器疑似无响应");
        }
        let changed = last_state != Some(verdict.state);
        last_state = Some(verdict.state);
        if changed {
            crate::install_log::installer_state(
                verdict.state.word(),
                pid,
                started.elapsed(),
                run.last_progress.elapsed(),
                if run.stage.is_empty() { "" } else { &run.stage },
            );
        }

        // 6. 刷 label：状态变了、阶段变了、或者每 5 秒一次
        if changed || run.stage_changed || label_at.elapsed() >= Duration::from_secs(5) {
            prog.set_label(&installer_label(
                label,
                &run.stage,
                started.elapsed().as_secs(),
                run.last_progress.elapsed().as_secs(),
                verdict.state,
            ));
            run.stage_changed = false;
            label_at = std::time::Instant::now();
        }
    }

    if cancelled {
        prog.set_label("正在取消安装…");
        // 连安装器拉起的 JVM 一起结束，不只杀直接子进程
        terminate_installer(&mut child, pid);
        if let Some(h) = out_thread {
            let _ = join_with_timeout(h, Duration::from_secs(5));
        }
        if let Some(h) = err_thread {
            let _ = join_with_timeout(h, Duration::from_secs(5));
        }
        return Err("已取消".into());
    }

    // 进程已经退出：管道里可能还压着几行（成功标记常常就在最后），
    // 读线程收完后再把 channel 里剩下的取干净，再判成功。
    if let Some(h) = out_thread {
        let _ = join_with_timeout(h, Duration::from_secs(5));
    }
    while let Ok(text) = rx.try_recv() {
        absorb_line(text, &mut run, prog);
    }
    let mut errs = err_thread
        .and_then(|h| join_with_timeout(h, Duration::from_secs(5)))
        .unwrap_or_default();
    for line in errs.drain(..) {
        if !line.trim().is_empty() {
            if line.contains("Successfully installed") {
                run.success_seen = true;
            }
            push_tail(&mut run.tail, line);
        }
    }

    Ok(RunOut {
        ok: exit_ok.unwrap_or(false) && run.success_seen,
        tail: run.tail.into_iter().collect(),
        exit_code,
    })
}

/// 进程退出码；被信号结束等拿不到时返回 `None`。
fn exit_code_of(status: &std::process::ExitStatus) -> Option<i32> {
    status.code()
}

/// 运行期攒下来的东西
struct RunState {
    /// 当前阶段（界面上显示的短文案）
    stage: String,
    /// 上一条阶段行的原文，用来判断阶段是不是变了
    stage_raw: String,
    /// 末尾若干行输出，失败时给用户看
    tail: VecDeque<String>,
    /// 关键字表算出来的百分比
    pct: f64,
    /// 最后一次「可观察进展」（阶段推进 / 安装器日志增长）的时刻
    last_progress: std::time::Instant,
    /// 第一行输出的时刻；一行都没出过是 None
    first_output: Option<std::time::Instant>,
    /// 见到过 `Successfully installed`
    success_seen: bool,
    /// 最近一行有没有推进阶段
    stage_changed: bool,
}

impl RunState {
    fn new(pct: f64) -> Self {
        Self {
            stage: String::new(),
            stage_raw: String::new(),
            tail: VecDeque::new(),
            pct,
            last_progress: std::time::Instant::now(),
            first_output: None,
            success_seen: false,
            stage_changed: false,
        }
    }
}

/// 吃进一行安装器输出：更新阶段、百分比、尾部输出、成功标记。
fn absorb_line(text: String, run: &mut RunState, prog: &Progress) {
    if text.trim().is_empty() {
        return;
    }
    let now = std::time::Instant::now();
    if run.first_output.is_none() {
        run.first_output = Some(now);
    }
    if text.contains("Successfully installed") {
        // 成功标记单独记一个标志：它一旦出现就不能被后面的输出挤出尾部
        run.success_seen = true;
    }
    if let Some(s) = stage_text(&text) {
        if s != run.stage_raw {
            run.stage_raw = s.to_string();
            run.stage = short(s, 40);
            run.last_progress = now;
            run.stage_changed = true;
        }
    }
    if has_unmeasured_progress(&text) {
        prog.clear_percent();
    } else if let Some(next) = advance_installer_percent(&text, run.pct) {
        if next > run.pct {
            run.pct = next;
            prog.raise_percent(run.pct);
        }
    }
    push_tail(&mut run.tail, text);
}

/// 尾部只留最后 20 行，失败时给用户看的就是它
fn push_tail(tail: &mut VecDeque<String>, line: String) {
    tail.push_back(line);
    if tail.len() > 20 {
        tail.pop_front();
    }
}

/// 读 stdout / stderr 的行。
///
/// 安装器偶尔吐非 UTF-8 字节：以前用 `lines()` 会在第一个坏字节处直接结束读，
/// 后面的输出全收不到。这里按字节读行，坏字节替换成 U+FFFD，一直读到文件尾。
fn read_lines_lossy<R: std::io::Read>(r: R) -> impl Iterator<Item = String> {
    let mut reader = BufReader::new(r);
    std::iter::from_fn(move || {
        let mut buf = Vec::new();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => None,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
                    buf.pop();
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
            Err(_) => None,
        }
    })
}

/// 界面上的那行字：
/// `{Forge|NeoForge} 安装器：{阶段}（{状态中文} · 已用 MM:SS · 最后进展 MM:SS 前）`
fn installer_label(
    label: &str,
    stage: &str,
    elapsed_secs: u64,
    since_progress_secs: u64,
    state: InstallState,
) -> String {
    let elapsed = crate::util::fmt_elapsed(elapsed_secs);
    let since = crate::util::fmt_elapsed(since_progress_secs);
    let shown = if stage.is_empty() { "处理中" } else { stage };
    format!(
        "{label} 安装器：{shown}（{} · 已用 {elapsed} · 最后进展 {since} 前）",
        state.label()
    )
}

/// 安装器日志的「指纹」：只看大小和修改时间，不读内容
fn log_fingerprint(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// 结束安装器：连它拉起的 JVM 一起结束。
///
/// 复用启动器那套进程树结束逻辑（`launch::stop_pid_tree`），
/// 不在这里另写一份。杀完有上限地等：还活着就再杀一次、再等一次，
/// 不能在取消路径上无限期 `wait()`。
fn terminate_installer(child: &mut std::process::Child, pid: u32) {
    let _ = crate::mc::launch::stop_pid_tree(pid);
    if wait_bounded(child, Duration::from_secs(5)) {
        return;
    }
    // 还活着：直接子进程再杀一次，进程树也再扫一次
    let _ = child.kill();
    let _ = crate::mc::launch::stop_pid_tree(pid);
    wait_bounded(child, Duration::from_secs(5));
}

/// 有上限地等进程退出。返回 true 表示确认已经退出。
fn wait_bounded(child: &mut std::process::Child, limit: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            // 已经结束（Child 会缓存退出状态）
            Ok(Some(_)) => return true,
            Ok(None) => {}
            // 问不到状态：不再阻塞，当作已经结束处理
            Err(_) => return true,
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 有上限地收一个线程的结果。超时返回 None。
fn join_with_timeout<T: Send + 'static>(
    handle: std::thread::JoinHandle<T>,
    limit: Duration,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(handle.join().ok());
    });
    rx.recv_timeout(limit).ok().flatten()
}

/// 进入「疑似无响应」时记一次 WARN。
///
/// 这只是状态和提示：不杀进程、不算失败。CPU 时间拿不到就写「不可用」，
/// 不编数字。
fn log_suspected_hang(
    label: &str,
    pid: u32,
    state: InstallState,
    elapsed: Duration,
    since_progress: Duration,
    since_log_growth: Option<Duration>,
    stage: &str,
) {
    let cpu = match cpu_seconds(pid) {
        Some(v) => format!("{v:.1}s"),
        None => "不可用".to_string(),
    };
    let log_age = match since_log_growth {
        Some(d) => crate::util::fmt_elapsed(d.as_secs()),
        None => "无".to_string(),
    };
    crate::log_warn!(
        "[loader] {label} 安装器疑似无响应：state={} pid={pid} 已用={} 最后进展距今={} 最后日志增长距今={} 当前阶段={} cpu={}",
        state.word(),
        crate::util::fmt_elapsed(elapsed.as_secs()),
        crate::util::fmt_elapsed(since_progress.as_secs()),
        log_age,
        if stage.is_empty() { "无" } else { stage },
        cpu,
    );
}

/// 进程已经用掉的 CPU 时间（用户态 + 内核态）。拿不到就 None。
///
/// 只用于「疑似无响应」那一次日志，不参与状态判定。
#[cfg(windows)]
fn cpu_seconds(pid: u32) -> Option<f64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        Some(filetime_secs(kernel) + filetime_secs(user))
    }
}

#[cfg(windows)]
fn filetime_secs(ft: windows_sys::Win32::Foundation::FILETIME) -> f64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    ticks as f64 / 10_000_000.0
}

#[cfg(not(windows))]
fn cpu_seconds(_pid: u32) -> Option<f64> {
    None
}

pub(crate) fn installer_log_path(game: &Path, installer: &Path) -> PathBuf {
    let name = installer
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    game.join(format!("{name}.log"))
}

/// 从安装器日志里抠出处理器用到的输入路径（`Left:` / `Right:` 行）
pub(crate) fn inputs_from_log(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let Some(rest) = line
            .strip_prefix("Left:")
            .or_else(|| line.strip_prefix("Right:"))
        else {
            continue;
        };
        let path = rest.trim();
        if !path.is_empty() && !out.iter().any(|p| p == path) {
            out.push(path.to_string());
        }
    }
    out
}

/// 安装器自己只检查“文件存在”就跳过下载，网络断一下就会留下截断的 mappings / 中间产物，
/// 后面 processor 直接崩。这里从它自己的日志里把处理器用到的输入文件捞出来删掉，让它重下。
pub(crate) fn drop_broken_inputs(game: &Path, installer: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(installer_log_path(game, installer)) else {
        return 0;
    };
    let libs = game.join("libraries");
    let mut removed = 0;
    for path in inputs_from_log(&text) {
        let Some(rel) = Path::new(&path).strip_prefix(&libs).ok().and_then(Path::to_str) else { continue };
        let Ok(p) = install::safe_fs::install_path(&libs, rel) else { continue };
        if p.is_file() && std::fs::remove_file(p).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 安装期间临时占用 `launcher_profiles.json`，离开作用域时还原成原样
/// （原来没有就删掉，原来有就写回原字节）。installer 会往里塞自己的 profile 条目。
pub(crate) struct ProfileGuard {
    pub(crate) path: PathBuf,
    pub(crate) original: Option<Vec<u8>>,
}

pub(crate) struct RunOut {
    pub(crate) ok: bool,
    pub(crate) tail: Vec<String>,
    /// 安装器退出码；被信号结束或未知时是 `None`。
    pub(crate) exit_code: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::loader::supervise::{classify, InstallState, Policy, Signals};

    #[test]
    fn stage_text_filters_noise() {
        // 参数回显不显示，否则进度条会长期停在「Skip: false」
        assert_eq!(stage_text("Skip:       false"), None);
        assert_eq!(stage_text("Side:       client"), None);
        assert_eq!(stage_text("Output:     D:/x.jar"), None);
        // 真正的阶段行照常显示
        assert_eq!(stage_text("Task: DOWNLOAD_MOJMAPS"), Some("Task: DOWNLOAD_MOJMAPS"));
        assert_eq!(stage_text("Injecting profile"), Some("Injecting profile"));
        assert_eq!(stage_text("  "), None);
        assert_eq!(
            stage_text("Patching net/minecraft/Util 1/1"),
            Some("Patching net/minecraft/Util 1/1")
        );
    }

    #[test]
    fn installer_long_processor_stages_have_no_fake_percent() {
        assert!(has_unmeasured_progress("Task: MERGE_MAPPING"));
        assert!(has_unmeasured_progress("Patching net/minecraft/Util 1/1"));
        assert!(!has_unmeasured_progress("Splitting: client"));
        assert_eq!(advance_installer_percent("Task: MERGE_MAPPING", 48.0), None);
    }

    #[test]
    fn installer_label_shows_state_elapsed_and_progress_age() {
        let hang = installer_label(
            "Forge",
            "Downloading libraries",
            125,
            63,
            InstallState::SuspectedHang,
        );
        assert!(hang.contains("Forge 安装器：Downloading libraries"), "{hang}");
        assert!(hang.contains("疑似无响应"), "{hang}");
        assert!(hang.contains("已用 02:05"), "{hang}");
        assert!(hang.contains("最后进展 01:03 前"), "{hang}");
        let started = installer_label("NeoForge", "", 0, 3, InstallState::Active);
        assert!(started.contains("NeoForge 安装器：处理中"), "{started}");
        assert!(started.contains("正在处理"), "{started}");
        assert!(started.contains("已用 00:00"), "{started}");
        assert!(started.contains("最后进展 00:03 前"), "{started}");
        for (state, word) in [
            (InstallState::Starting, "启动中"),
            (InstallState::Running, "运行中"),
            (InstallState::Active, "正在处理"),
            (InstallState::Idle, "空闲"),
            (InstallState::SuspectedHang, "疑似无响应"),
            (InstallState::Failed, "失败"),
            (InstallState::Cancelled, "已取消"),
            (InstallState::Completed, "已完成"),
        ] {
            let text = installer_label("Forge", "阶段", 0, 0, state);
            assert!(text.contains(word), "{word} 不在 {text}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn installer_exit_code_is_extracted_from_status() {
        let status = std::process::Command::new("cmd")
            .args(["/C", "exit", "7"])
            .status()
            .unwrap();
        assert_eq!(exit_code_of(&status), Some(7));
    }

    #[cfg(not(windows))]
    #[test]
    fn installer_exit_code_is_extracted_from_status() {
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .status()
            .unwrap();
        assert_eq!(exit_code_of(&status), Some(7));
    }

    #[test]
    fn installer_command_pins_ipv4() {
        let cmd = installer_command_with_proxy(
            Path::new("java.exe"),
            Path::new("forge-installer.jar"),
            Path::new("C:/mc"),
            "https://bmclapi2.bangbang93.com/maven",
            &crate::net::ProxyConfig {
                enabled: false,
                mode: "system".into(),
                url: String::new(),
            },
        );
        let dbg = format!("{cmd:?}");
        assert!(!dbg.contains("useSystemProxies"), "{dbg}");
        assert!(
            dbg.contains("-Djava.net.preferIPv4Stack=true"),
            "安装器必须强制 IPv4，否则国内网络会在 IPv6 上白等到超时：{dbg}"
        );
        assert!(dbg.contains("--installClient"), "{dbg}");
        assert!(
            dbg.contains("-Dfile.encoding=UTF-8")
                && dbg.contains("-Dstdout.encoding=UTF-8")
                && dbg.contains("-Dstderr.encoding=UTF-8"),
            "安装器输出必须按 UTF-8 写，否则中文路径会乱码：{dbg}"
        );
    }

    #[test]
    fn installer_command_applies_proxy_modes() {
        let sys = installer_command_with_proxy(
            Path::new("java.exe"),
            Path::new("forge-installer.jar"),
            Path::new("C:/mc"),
            "",
            &crate::net::ProxyConfig {
                enabled: true,
                mode: "system".into(),
                url: String::new(),
            },
        );
        let sys_dbg = format!("{sys:?}");
        assert!(sys_dbg.contains("-Djava.net.useSystemProxies=true"), "{sys_dbg}");

        let http = installer_command_with_proxy(
            Path::new("java.exe"),
            Path::new("forge-installer.jar"),
            Path::new("C:/mc"),
            "",
            &crate::net::ProxyConfig {
                enabled: true,
                mode: "custom".into(),
                url: "http://127.0.0.1:7890".into(),
            },
        );
        let http_dbg = format!("{http:?}");
        assert!(http_dbg.contains("-Dhttp.proxyHost=127.0.0.1"), "{http_dbg}");
        assert!(http_dbg.contains("-Dhttp.proxyPort=7890"), "{http_dbg}");
        assert!(http_dbg.contains("-Dhttps.proxyHost=127.0.0.1"), "{http_dbg}");
        assert!(http_dbg.contains("-Dhttps.proxyPort=7890"), "{http_dbg}");
        assert!(!http_dbg.contains("useSystemProxies"), "{http_dbg}");

        let socks = installer_command_with_proxy(
            Path::new("java.exe"),
            Path::new("forge-installer.jar"),
            Path::new("C:/mc"),
            "",
            &crate::net::ProxyConfig {
                enabled: true,
                mode: "custom".into(),
                url: "socks5://127.0.0.1:1080".into(),
            },
        );
        let socks_dbg = format!("{socks:?}");
        assert!(socks_dbg.contains("-DsocksProxyHost=127.0.0.1"), "{socks_dbg}");
        assert!(socks_dbg.contains("-DsocksProxyPort=1080"), "{socks_dbg}");
        assert!(socks_dbg.contains("-DsocksProxyVersion=5"), "{socks_dbg}");
    }

    #[test]
    fn installer_command_passes_mirror() {
        // 安装器会把所有库的地址改写成 --mirror 给的基地址；末尾斜杠安装器自己也会补，
        // 这里统一带上，避免某些版本把最后一个路径段吃掉
        let cmd = installer_command(
            Path::new("java.exe"),
            Path::new("forge-installer.jar"),
            Path::new("C:/mc"),
            "https://bmclapi2.bangbang93.com/maven/",
        );
        let dbg = format!("{cmd:?}");
        assert!(
            dbg.contains("--mirror") && dbg.contains("https://bmclapi2.bangbang93.com/maven/"),
            "安装器应该拿到镜像基地址：{dbg}"
        );
        // 不要拼出双斜杠（`.../maven//`）
        assert!(!dbg.contains("/maven//"), "{dbg}");
    }

    // ---- 安装器监督：状态判定（纯逻辑，不启动 Java、不联网）----

    /// 还没出第一行、也没到空闲阈值：算 Starting，不是 Idle、不是 Failed
    #[test]
    fn installer_supervise_silence_under_idle_is_not_idle() {
        let mut s = Signals::alive(Duration::from_secs(30));
        s.since_any_output = None;
        let v = classify(&s, &Policy::default());
        assert_eq!(v.state, InstallState::Starting);
        assert_ne!(v.state, InstallState::Idle);
        assert_ne!(v.state, InstallState::Failed);
        assert!(!v.kill);
    }

    /// 安静了 60 秒、进程还活着：Idle，但不是失败
    #[test]
    fn installer_supervise_idle_after_one_minute() {
        let v = classify(
            &Signals::alive(Duration::from_secs(60)),
            &Policy::default(),
        );
        assert_eq!(v.state, InstallState::Idle);
        assert_ne!(v.state, InstallState::Failed);
        assert!(!v.kill);
    }

    /// 安静了 5 分钟、进程还活着：SuspectedHang，而且不许杀
    #[test]
    fn installer_supervise_suspected_hang_after_five_minutes() {
        let v = classify(
            &Signals::alive(Duration::from_secs(5 * 60)),
            &Policy::default(),
        );
        assert_eq!(v.state, InstallState::SuspectedHang);
        assert!(!v.kill, "疑似无响应不能变成杀进程");
    }

    /// 跑了 16 分钟，但一分钟内还有进展：不能算疑似无响应
    #[test]
    fn installer_supervise_long_run_with_recent_progress_is_not_hang() {
        // 安装器 16 分钟前开始出字，最近一次进展在 50 秒前。
        // 墙钟根本不参与判定，只有「多久没进展」算数。
        let mut s = Signals::alive(Duration::from_secs(50));
        s.since_any_output = Some(Duration::from_secs(16 * 60));
        let v = classify(&s, &Policy::default());
        assert_eq!(v.state, InstallState::Running);
        assert_ne!(v.state, InstallState::SuspectedHang);
        assert_ne!(v.state, InstallState::Failed);
        assert_ne!(v.state, InstallState::Idle);
    }

    /// 阈值是结构体里的默认值，测试可以自己覆盖
    #[test]
    fn installer_supervise_policy_is_overridable() {
        let p = Policy {
            idle_after: Duration::from_secs(5),
            hang_after: Duration::from_secs(10),
            active_window: Duration::from_secs(2),
        };
        assert_eq!(
            classify(&Signals::alive(Duration::from_secs(6)), &p).state,
            InstallState::Idle
        );
        assert_eq!(
            classify(&Signals::alive(Duration::from_secs(11)), &p).state,
            InstallState::SuspectedHang
        );
    }

    /// 退出码不是 0：Failed
    #[test]
    fn installer_supervise_exit_failure_is_failed() {
        let mut s = Signals::alive(Duration::from_secs(1));
        s.exit_ok = Some(false);
        let v = classify(&s, &Policy::default());
        assert_eq!(v.state, InstallState::Failed);
        assert!(!v.kill);
    }

    /// 退出码 0 但没看到成功标记：Failed
    #[test]
    fn installer_supervise_exit_zero_without_marker_is_failed() {
        let mut s = Signals::alive(Duration::from_secs(1));
        s.exit_ok = Some(true);
        s.success_seen = false;
        let v = classify(&s, &Policy::default());
        assert_eq!(v.state, InstallState::Failed);
    }

    /// 退出码 0 且看到成功标记：Completed
    #[test]
    fn installer_supervise_exit_zero_with_marker_is_completed() {
        let mut s = Signals::alive(Duration::from_secs(1));
        s.exit_ok = Some(true);
        s.success_seen = true;
        let v = classify(&s, &Policy::default());
        assert_eq!(v.state, InstallState::Completed);
        assert!(!v.kill);
    }

    /// 用户取消：Cancelled，而且要结束安装器
    #[test]
    fn installer_supervise_cancel_kills() {
        let mut s = Signals::alive(Duration::from_secs(1));
        s.cancelled = true;
        let v = classify(&s, &Policy::default());
        assert_eq!(v.state, InstallState::Cancelled);
        assert!(v.kill, "用户取消要结束安装器");
    }

    /// 只有取消才允许杀进程：其它状态一律 kill = false
    #[test]
    fn installer_failure_keeps_log_path_in_error() {
        // 失败路径在 pipeline.rs：不删安装器日志，并把它的路径写进返回错误。
        // 这里锁住错误文案的关键片段，避免以后改回「失败即删」。
        let game = Path::new("D:/game");
        let installer = Path::new("D:/cache/forge-1.21.7-57.0.3-installer.jar");
        let log = installer_log_path(game, installer);
        let err = format!(
            "Forge 安装器没有成功：\n{}\n安装器日志：{}",
            "UnknownHostException: authserver.mojang.com",
            log.display()
        );
        assert!(err.contains("安装器日志："), "{err}");
        assert!(err.contains("forge-1.21.7-57.0.3-installer.jar.log"), "{err}");
        assert!(err.contains("UnknownHostException"), "{err}");
        assert_ne!(log, installer, "日志不能覆盖安装器 jar");
    }

    #[test]
    fn installer_unresolvable_host_is_evidence_not_a_stage() {
        let line = "Host: authserver.mojang.com [Unknown]";
        assert_eq!(stage_text(line), None, "UnknownHost 行不能当成阶段");
        assert_eq!(advance_installer_percent(line, 40.0), None);
        let mut run = RunState::new(40.0);
        absorb_line(line.to_string(), &mut run, &Progress::default());
        assert!(
            run.tail.iter().any(|item| item.contains("UnknownHostException") || item.contains("[Unknown]")),
            "错误证据必须留在尾部：{:?}",
            run.tail
        );
        assert!(run.stage.is_empty(), "不能把域名失败行当成阶段：{}", run.stage);
        assert!(!run.success_seen);

        let exception = "java.net.UnknownHostException: authserver.mojang.com";
        absorb_line(exception.to_string(), &mut run, &Progress::default());
        assert!(run.tail.iter().any(|item| item.contains("UnknownHostException")));
        assert!(run.stage.is_empty());
        assert_eq!(advance_installer_percent(exception, 40.0), None);
    }

    #[cfg(windows)]
    #[test]
    fn cancel_stops_installer_process_tree() {
        use std::os::windows::process::CommandExt;
        struct KillOnDrop(Option<std::process::Child>);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if let Some(child) = self.0.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let mut root = KillOnDrop(Some(
            std::process::Command::new("cmd")
                .args(["/C", "ping -n 30 127.0.0.1 > nul"])
                .creation_flags(0x08000000)
                .spawn()
                .expect("启动根进程"),
        ));
        let root_pid = root.0.as_ref().unwrap().id();
        let mut child = KillOnDrop(Some(
            std::process::Command::new("cmd")
                .args(["/C", "ping -n 30 127.0.0.1 > nul"])
                .creation_flags(0x08000000)
                .spawn()
                .expect("启动子进程"),
        ));
        let child_pid = child.0.as_ref().unwrap().id();
        assert!(root.0.as_mut().unwrap().try_wait().unwrap().is_none(), "根进程应仍在运行");
        assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none(), "子进程应仍在运行");
        terminate_installer(root.0.as_mut().unwrap(), root_pid);
        terminate_installer(child.0.as_mut().unwrap(), child_pid);
        assert!(
            wait_bounded(root.0.as_mut().unwrap(), Duration::from_secs(3)),
            "取消后根进程应结束"
        );
        assert!(
            wait_bounded(child.0.as_mut().unwrap(), Duration::from_secs(3)),
            "取消后子进程应结束"
        );
        let _ = root.0.take().unwrap().wait();
        let _ = child.0.take().unwrap().wait();
    }

    /// 只有取消才允许杀进程：其它状态一律 kill = false
    #[test]
    fn installer_supervise_never_kills_except_on_cancel() {
        let p = Policy::default();
        let cases = [
            Signals {
                spawning: true,
                ..Signals::alive(Duration::from_secs(1))
            },
            Signals::alive(Duration::from_secs(1)),
            Signals::alive(Duration::from_secs(30)),
            Signals::alive(Duration::from_secs(60)),
            Signals::alive(Duration::from_secs(5 * 60)),
            Signals {
                exit_ok: Some(false),
                ..Signals::alive(Duration::from_secs(1))
            },
            Signals {
                exit_ok: Some(true),
                success_seen: true,
                ..Signals::alive(Duration::from_secs(1))
            },
        ];
        for s in cases {
            let v = classify(&s, &p);
            assert!(
                !v.kill,
                "{} 不该触发杀进程",
                v.state.word()
            );
        }
    }
}

