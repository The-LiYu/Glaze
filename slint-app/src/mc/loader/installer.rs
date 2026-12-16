//! loader 的子模块：installer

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
    let mut cmd = Command::new(java);
    // 强制只用 IPv4：这台机器（以及不少国内网络）IPv6 是黑洞，Java 会先在 IPv6 上
    // 等到 Connect timed out（安装器自己的超时只有十几秒），随后整次安装判失败。
    // 加上这个开关后 Forge / NeoForge 的下载阶段不再出现 SSL 层的 connect/read timeout。
    cmd.arg("-Djava.net.preferIPv4Stack=true")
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

    let stderr = child.stderr.take();
    let err_thread = stderr.map(|st| {
        std::thread::spawn(move || {
            let mut lines: Vec<String> = Vec::new();
            for line in BufReader::new(st).lines().map_while(Result::ok) {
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
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(strip_ansi(&line)).is_err() {
                    break;
                }
            }
        })
    });
    drop(tx);

    let mut tail: VecDeque<String> = VecDeque::new();
    let mut pct = prog.percent().unwrap_or(0.0);
    // 安装器某些阶段（MOJMAPS、MERGE_MAPPING、patch）几十秒不出新行。
    // 阶段名只认真正的阶段行；没有新阶段时，把「当前阶段 + 已用时」写进 label，
    // 让用户知道还在干活，而不是卡在一句参数回显上。
    let started = std::time::Instant::now();
    let mut stage = String::new();
    let mut label_at = std::time::Instant::now();

    let refresh = |stage: &str, prog: &Progress| {
        let elapsed = crate::util::fmt_elapsed(started.elapsed().as_secs());
        let shown = if stage.is_empty() { "处理中" } else { stage };
        prog.set_label(&format!("{label} 安装器：{shown}（已用 {elapsed}）"));
    };

    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(150)) {
            Ok(text) => {
                if text.trim().is_empty() {
                    continue;
                }
                // 取消后别再刷新阶段名，否则「正在取消…」会被安装器输出盖掉
                if prog.cancelled() {
                    break;
                }
                if let Some(s) = stage_text(&text) {
                    stage = short(s, 40);
                }
                refresh(&stage, prog);
                label_at = std::time::Instant::now();
                if has_unmeasured_progress(&text) {
                    prog.clear_percent();
                } else if let Some(next) = advance_installer_percent(&text, pct) {
                    if next > pct {
                        pct = next;
                        prog.raise_percent(pct);
                    }
                }
                tail.push_back(text);
                if tail.len() > 20 {
                    tail.pop_front();
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if prog.cancelled() {
                    break;
                }
                // 安装器长时间没输出：每 5 秒刷新一次已用时
                if label_at.elapsed() >= std::time::Duration::from_secs(5) {
                    refresh(&stage, prog);
                    label_at = std::time::Instant::now();
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    if prog.cancelled() {
        // installer 内部的下载线程挂在它的进程里，杀进程等于一并停掉
        let _ = child.kill();
        prog.set_label("正在取消安装…");
        let _ = child.wait();
        if let Some(h) = out_thread {
            let _ = h.join();
        }
        if let Some(h) = err_thread {
            let _ = h.join();
        }
        return Err("已取消".into());
    }

    let status = child.wait().map_err(|e| format!("等待安装器结束失败：{e}"))?;
    if let Some(h) = out_thread {
        let _ = h.join();
    }
    let mut errs = err_thread
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    for line in errs.drain(..) {
        if !line.trim().is_empty() {
            tail.push_back(line);
            if tail.len() > 20 {
                tail.pop_front();
            }
        }
    }

    let success_line = tail
        .iter()
        .any(|l| l.contains("Successfully installed"));
    Ok(RunOut {
        ok: status.success() && success_line,
        tail: tail.into_iter().collect(),
    })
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
    let libs = paths::libraries_dir();
    let mut removed = 0;
    for path in inputs_from_log(&text) {
        let p = Path::new(&path);
        if p.is_file() && p.starts_with(&libs) && std::fs::remove_file(p).is_ok() {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn installer_command_pins_ipv4() {
        let cmd = installer_command(
            Path::new("java.exe"),
            Path::new("forge-installer.jar"),
            Path::new("C:/mc"),
            "https://bmclapi2.bangbang93.com/maven",
        );
        let dbg = format!("{cmd:?}");
        assert!(
            dbg.contains("-Djava.net.preferIPv4Stack=true"),
            "安装器必须强制 IPv4，否则国内网络会在 IPv6 上白等到超时：{dbg}"
        );
        assert!(dbg.contains("--installClient"), "{dbg}");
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
}

