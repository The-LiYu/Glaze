use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use crate::report::Emitter;

use crate::net::Progress;
use crate::paths;
use crate::settings::{Account, Settings};

use super::install;
use super::install::servers::{DirectMode, ServerAddress, SupportProof};
use super::install::shortcut::ShortcutTarget;
use super::model::*;

const LAUNCHER_NAME: &str = "Glaze";
/// 版本号只认 Cargo.toml，避免升版本时漏改
const LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize, Clone)]
pub struct GameLog {
    pub line: String,
}

/// 当前由启动器拉起的游戏进程
#[derive(Serialize, Clone, Default)]
pub struct GameRunInfo {
    pub pid: u32,
    pub version: String,
    stopped: bool,
}

static GAME: Mutex<Option<GameRunInfo>> = Mutex::new(None);

/// 内部启动代次：等待线程只清理自己这一代，避免 PID 复用误清新进程。
struct RunToken {
    pid: u32,
    generation: u64,
}

static NEXT_RUN_GENERATION: AtomicU64 = AtomicU64::new(1);
static RUN_TOKEN: Mutex<Option<RunToken>> = Mutex::new(None);

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct GameExit {
    pub code: i64,
    pub stopped: bool,
}

impl GameExit {
    pub fn is_crash(&self) -> bool {
        self.code != 0 && !self.stopped
    }
}

fn apply_finish_checked(
    game: &mut Option<GameRunInfo>,
    token: &mut Option<RunToken>,
    pid: u32,
    generation: Option<u64>,
    code: i64,
) -> (bool, GameExit) {
    let matched = match generation {
        Some(gen) => {
            token
                .as_ref()
                .is_some_and(|t| t.pid == pid && t.generation == gen)
                && game.as_ref().is_some_and(|info| info.pid == pid)
        }
        None => game.as_ref().is_some_and(|info| info.pid == pid),
    };
    let stopped = if matched {
        let token_same = match (generation, token.as_ref()) {
            (Some(gen), Some(t)) => t.pid == pid && t.generation == gen,
            (None, Some(t)) => t.pid == pid,
            (_, None) => false,
        };
        if token_same {
            *token = None;
        }
        game.take().is_some_and(|info| info.stopped)
    } else {
        false
    };
    (matched, GameExit { code, stopped })
}

#[cfg(test)]
fn apply_finish(
    game: &mut Option<GameRunInfo>,
    token: &mut Option<RunToken>,
    pid: u32,
    generation: Option<u64>,
    code: i64,
) -> GameExit {
    apply_finish_checked(game, token, pid, generation, code).1
}

fn register_game_run(pid: u32, version: &str) -> u64 {
    let generation = NEXT_RUN_GENERATION.fetch_add(1, Ordering::Relaxed);
    let mut game = GAME.lock().unwrap_or_else(|e| e.into_inner());
    let mut token = RUN_TOKEN.lock().unwrap_or_else(|e| e.into_inner());
    *game = Some(GameRunInfo {
        pid,
        version: version.to_string(),
        stopped: false,
    });
    *token = Some(RunToken { pid, generation });
    generation
}

#[cfg(test)]
fn finish_game(pid: u32, code: i64) -> GameExit {
    let mut game = GAME.lock().unwrap_or_else(|e| e.into_inner());
    let mut token = RUN_TOKEN.lock().unwrap_or_else(|e| e.into_inner());
    apply_finish(&mut game, &mut token, pid, None, code)
}

fn finish_game_generation(pid: u32, generation: u64, code: i64) -> Option<GameExit> {
    let mut game = GAME.lock().unwrap_or_else(|e| e.into_inner());
    let mut token = RUN_TOKEN.lock().unwrap_or_else(|e| e.into_inner());
    let (matched, exit) = apply_finish_checked(&mut game, &mut token, pid, Some(generation), code);
    matched.then_some(exit)
}

/// 实际 wait 结束后只在代次匹配时记录并投递退出事件；旧代次不污染新会话。
fn publish_game_exit(
    app: Option<&Emitter>,
    pid: u32,
    generation: u64,
    status: &std::io::Result<std::process::ExitStatus>,
) -> Option<GameExit> {
    let code = match status {
        Ok(s) => s.code().unwrap_or(-1),
        Err(_) => -1,
    };
    let exit = finish_game_generation(pid, generation, i64::from(code))?;
    if exit.stopped {
        crate::log_info!("游戏已主动结束：pid={pid} code={code}");
    } else if exit.is_crash() {
        crate::log_warn!("游戏异常退出：pid={pid} code={code}");
    } else {
        crate::log_info!("游戏退出：pid={pid} code={code}");
    }
    if let Some(a) = app {
        a.emit("game-exit", &exit);
    }
    Some(exit)
}

/// 最近一次启动实际用的游戏目录（版本隔离时是 versions/<版本名>），崩溃定位得找这里
static LAST_DIR: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// 最近一次启动的游戏目录：崩溃定位据此找 logs / crash-reports
pub fn last_game_dir() -> Option<std::path::PathBuf> {
    LAST_DIR.lock().ok().and_then(|d| d.clone())
}

pub fn game_info() -> Option<GameRunInfo> {
    GAME.lock().ok().and_then(|g| g.clone())
}

/// 结束游戏进程（含子进程树）。
/// 直接在进程内调用 Win32，不创建子进程，所以不会弹控制台、也不会阻塞界面线程。
pub fn stop_game() -> Result<(), String> {
    let mut game = GAME.lock().map_err(|e| format!("读取游戏状态失败：{e}"))?;
    let Some(info) = game.as_mut() else {
        return Err("当前没有由启动器启动的游戏".to_string());
    };
    if !info.stopped {
        // 与退出处理共用锁，确保进程退出事件读取到成功终止的标记。
        stop_pid_tree(info.pid)?;
        info.stopped = true;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn stop_pid_tree(root: u32) -> Result<(), String> {
    let mut targets = descendant_pids(root);
    targets.reverse();
    // 先终止主进程，避免它因子进程先退出而被误判为主动结束失败。
    terminate_pid(root)?;
    for pid in targets {
        let _ = terminate_pid(pid);
    }
    Ok(())
}

#[cfg(windows)]
fn terminate_pid(pid: u32) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return Err(format!("无法结束进程 {pid}（可能已退出或权限不足）"));
        }
        let ok = TerminateProcess(h, 1);
        CloseHandle(h);
        if ok == 0 {
            return Err(format!("结束进程 {pid} 失败"));
        }
    }
    Ok(())
}

/// 取某个进程的所有子孙进程（Minecraft 一般没有子进程，这里只是保证等价于 taskkill /T）
#[cfg(windows)]
pub(crate) fn descendant_pids(root: u32) -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                pairs.push((pe.th32ProcessID, pe.th32ParentProcessID));
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    let mut out: Vec<u32> = Vec::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        for (pid, ppid) in &pairs {
            if *ppid == p && *pid != p && !out.contains(pid) {
                out.push(*pid);
                stack.push(*pid);
            }
        }
    }
    out
}

#[cfg(not(windows))]
pub(crate) fn stop_pid_tree(pid: u32) -> Result<(), String> {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .map_err(|e| format!("无法结束游戏进程 {pid}：{e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("无法结束游戏进程 {pid}（可能已退出或权限不足）"))
    }
}

/// group:artifact:version[:classifier] → group:artifact[:classifier]
/// 用于 classpath 去重：同一个依赖只保留最后出现的那份。
pub(crate) fn dep_key(name: &str) -> String {
    let p: Vec<&str> = name.split(':').collect();
    match p.len() {
        0 | 1 => name.to_string(),
        2 | 3 => format!("{}:{}", p[0], p[1]),
        _ => format!("{}:{}:{}", p[0], p[1], p[3..].join(":")),
    }
}

/// 启动时实际使用的 features 集合，供健康检查复用同一规则。
pub(crate) fn launch_features(
    window_mode: &str,
    width: u32,
    height: u32,
) -> HashMap<String, bool> {
    let windowed = window_mode == "window";
    let mut m = HashMap::new();
    m.insert(
        "has_custom_resolution".to_string(),
        windowed && width > 0 && height > 0,
    );
    m.insert("is_demo_user".to_string(), false);
    m.insert("has_quick_plays_support".to_string(), false);
    m.insert("is_quick_play_singleplayer".to_string(), false);
    m.insert("is_quick_play_multiplayer".to_string(), false);
    m.insert("is_quick_play_realms".to_string(), false);
    m
}

fn substitute(arg: &str, map: &HashMap<&str, String>) -> String {
    let mut out = arg.to_string();
    for (k, v) in map {
        if out.contains("${") {
            out = out.replace(&format!("${{{k}}}"), v);
        }
    }
    out
}

fn split_args(raw: &str) -> Vec<String> {
    install::servers::split_raw_args(raw)
}

fn asset_root(assets_id: &str) -> PathBuf {
    if install::validate_asset_index_id(assets_id).is_err() {
        return paths::assets_dir();
    }
    let index = paths::assets_dir().join("indexes").join(format!("{assets_id}.json"));
    if let Ok(text) = std::fs::read_to_string(&index) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if v.get("virtual").and_then(|x| x.as_bool()).unwrap_or(false) {
                return paths::assets_dir().join("virtual").join(assets_id);
            }
        }
    }
    paths::assets_dir()
}

#[derive(Serialize, Clone)]
pub struct LaunchResult {
    pub pid: u32,
    pub command: String,
}

/// 启动前把窗口模式和首次启动语言写入 options.txt；已有语言设置保持不变。
fn apply_window_mode(game_dir: &Path, settings: &Settings) {
    let (fullscreen, ow, oh) = match settings.window_mode.as_str() {
        "fullscreen" => (true, 0, 0),
        "maximized" => (false, 0, 0),
        _ => (false, settings.width, settings.height),
    };
    let path = game_dir.join("options.txt");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    let (mut has_fs, mut has_w, mut has_h, mut has_lang) = (false, false, false, false);
    for line in text.lines() {
        let key = line.split(':').next().unwrap_or("").trim();
        match key {
            "fullscreen" => {
                out.push(format!("fullscreen:{fullscreen}"));
                has_fs = true;
            }
            "overrideWidth" => {
                out.push(format!("overrideWidth:{ow}"));
                has_w = true;
            }
            "overrideHeight" => {
                out.push(format!("overrideHeight:{oh}"));
                has_h = true;
            }
            "lang" => {
                out.push(line.to_string());
                has_lang = true;
            }
            _ => out.push(line.to_string()),
        }
    }
    // 文件不存在或老版本没这几项：补在末尾
    if !has_fs {
        out.push(format!("fullscreen:{fullscreen}"));
    }
    if !has_w {
        out.push(format!("overrideWidth:{ow}"));
    }
    if !has_h {
        out.push(format!("overrideHeight:{oh}"));
    }
    if !has_lang {
        out.push("lang:zh_cn".into());
    }
    let body = if out.is_empty() { String::new() } else { out.join("\n") + "\n" };
    // 原子替换，避免 options.txt 为符号链接时改写其指向文件。
    let _ = install::safe_fs::write_atomic(&path, body.as_bytes());
}

/// “最大化”不是游戏支持的命令行参数：等游戏窗口真正出现后，再对它发 SW_MAXIMIZE。
#[cfg(windows)]
fn spawn_maximize(pid: u32) {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, ShowWindow, SW_MAXIMIZE,
    };

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let target = lparam as u32;
        let mut owner = 0u32;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner == target && IsWindowVisible(hwnd) != 0 && GetWindowTextLengthW(hwnd) > 0 {
            ShowWindow(hwnd, SW_MAXIMIZE);
            return 0; // 找到了，停止枚举
        }
        1
    }

    std::thread::spawn(move || {
        // 最多等 2 分钟：窗口还没画出来之前一直找
        for _ in 0..400 {
            let ok = unsafe { EnumWindows(Some(cb), pid as LPARAM) };
            if ok == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    });
}

#[cfg(not(windows))]
fn spawn_maximize(_pid: u32) {}

/// 进度上报任务的停止句柄：无论从哪条路径离开作用域，都会把常驻的 220ms 上报任务停掉，
/// 否则出错提前返回时会留下一个永远在发事件的循环。
struct StopGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 本次启动固定的游戏目录与实例身份目录。
/// 版本身份始终取 `<游戏根>/versions/<版本名>`，与版本隔离设置无关。
fn launch_paths(game_root: &Path, version: &str, isolated: bool) -> (PathBuf, PathBuf) {
    (
        paths::instance_dir_at(game_root, version, isolated),
        game_root.join("versions").join(version),
    )
}

/// 只在 wait 成功时消费一次会话；wait 失败直接丢弃，不结算。
fn consume_session_on_wait<T>(
    wait_ok: bool,
    session: Option<T>,
    ended: Instant,
    finish: impl FnOnce(T, Instant) -> Result<(), String>,
) -> Result<(), String> {
    if wait_ok {
        match session {
            Some(session) => finish(session, ended),
            None => Ok(()),
        }
    } else {
        Ok(())
    }
}

fn redact_game_args(args: &[String]) -> Vec<String> {
    let mut redact_next = false;
    args.iter()
        .map(|arg| {
            if redact_next {
                redact_next = false;
                return "<redacted>".to_string();
            }

            let (key, value) = arg
                .split_once('=')
                .map(|(key, value)| (key, Some(value)))
                .unwrap_or((arg.as_str(), None));
            if matches!(key, "--accessToken" | "--session") {
                return match value {
                    Some(_) => format!("{key}=<redacted>"),
                    None => {
                        redact_next = true;
                        arg.clone()
                    }
                };
            }
            arg.clone()
        })
        .collect()
}

/// 元数据里可能出现任意名字的占位符参数；按本次实际凭据值做二次脱敏。
fn redact_secret_values(args: &mut [String], secrets: &[String]) {
    for secret in secrets {
        // 离线账号的占位令牌是单字符 "0"，过短的值不能做全局替换以免破坏正常参数。
        if secret.len() < 4 {
            continue;
        }
        for arg in args.iter_mut() {
            if arg.contains(secret.as_str()) {
                *arg = arg.replace(secret.as_str(), "<redacted>");
            }
        }
    }
}

/// 构造脱敏后的启动命令摘要（供 `latest-command.txt`、`LaunchResult.command` 与会话日志共用）。
/// 先按参数位与凭据值做定向脱敏，再统一经过 `logging::scrub` 清理用户目录与常见凭据字段。
fn format_command_summary(
    java_exe: &Path,
    jvm: &[String],
    main_class: &str,
    game: &[String],
    secrets: &[String],
) -> (String, String, Vec<String>) {
    let mut display: Vec<String> = jvm
        .iter()
        .take(6)
        .cloned()
        .chain(std::iter::once(main_class.to_string()))
        .collect();
    redact_secret_values(&mut display, secrets);
    let display_summary = crate::logging::scrub(&display.join(" "));

    let mut logged_game = redact_game_args(game);
    redact_secret_values(&mut logged_game, secrets);
    let logged_game: Vec<String> = logged_game
        .into_iter()
        .map(|arg| crate::logging::scrub(&arg))
        .collect();

    let raw_command_text = format!(
        "{}\n{}\n{}",
        java_exe.display(),
        display_summary,
        logged_game.join(" ")
    );
    let command_text = crate::logging::scrub(&raw_command_text);
    (display_summary, command_text, logged_game)
}

/// 校验版本元数据里的 mainClass，拒绝会被 JVM 当成额外选项/参数文件的写法。
fn validate_main_class(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Ok("net.minecraft.client.main.Main".to_string());
    }
    if raw.trim() != raw
        || raw.starts_with(['-', '@'])
        || raw.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | ':' | ';')
        })
    {
        return Err(format!("版本元数据中的 mainClass 无效：{raw}"));
    }
    Ok(raw.to_string())
}

/// 当前生效的全局游戏根是否仍指向本次启动固定的根目录。
fn active_root_matches(expected_canonical: &Path) -> bool {
    let active = paths::game_dir();
    let Ok(canonical) = std::fs::canonicalize(&active) else {
        return false;
    };
    #[cfg(windows)]
    {
        canonical
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected_canonical.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        canonical.as_path() == expected_canonical
    }
}

/// 真正 spawn 前对直连状态做最终复核；普通启动（无直连参数/证明/模式）直接放行。
fn check_direct_before_spawn(
    game_root: &Path,
    version: &str,
    direct: Option<&ServerAddress>,
    proof: Option<&install::servers::SupportProof>,
    planned_mode: Option<DirectMode>,
    root_matches: bool,
) -> Result<Option<DirectMode>, String> {
    match (direct, proof) {
        (None, None) => {
            if planned_mode.is_some() {
                return Err("普通启动的直连状态无效，已取消启动".into());
            }
            Ok(None)
        }
        (Some(_), Some(proof)) => {
            if planned_mode.is_none() {
                return Err("直连启动缺少已生成的直连模式，已取消启动".into());
            }
            if !root_matches {
                return Err("游戏目录已切换，已取消直连启动".into());
            }
            let current_mode =
                install::servers::verify_support_unchanged(game_root, version, proof)
                    .map_err(|e| format!("直连目标最终复核失败，已取消启动：{e}"))?;
            if current_mode != proof.mode() {
                return Err("直连支持模式已变化，已取消直连启动".into());
            }
            if planned_mode != Some(current_mode) {
                return Err("直连参数与当前支持模式不一致，已取消直连启动".into());
            }
            Ok(Some(current_mode))
        }
        _ => Err("直连启动证明状态不完整，已取消启动".into()),
    }
}

fn verify_direct_before_spawn(
    game_root: &Path,
    version: &str,
    direct: Option<&ServerAddress>,
    proof: Option<&install::servers::SupportProof>,
    planned_mode: Option<DirectMode>,
) -> Result<Option<DirectMode>, String> {
    let root_matches = match (direct, proof) {
        (Some(_), Some(proof)) => active_root_matches(proof.root_canonical()),
        _ => false,
    };
    check_direct_before_spawn(
        game_root,
        version,
        direct,
        proof,
        planned_mode,
        root_matches,
    )
}

fn check_launch_modes(direct: bool, shortcut: bool) -> Result<(), String> {
    if direct && shortcut {
        return Err("不能同时使用服务器直连与实例快捷启动，已取消启动".into());
    }
    Ok(())
}

fn current_game_root_matches(game_root: &Path) -> bool {
    std::fs::canonicalize(game_root)
        .map(|canonical| active_root_matches(&canonical))
        .unwrap_or(false)
}

/// 快捷启动必须在入口与 spawn 前核对当前配置选择、根目录与实例目录身份；
/// 普通启动（None）直接通过，不改变原有行为。
fn check_shortcut_before_spawn(
    settings: &Settings,
    game_root: &Path,
    version: &str,
    shortcut: Option<&ShortcutTarget>,
    root_matches: bool,
) -> Result<(), String> {
    let Some(target) = shortcut else {
        return Ok(());
    };
    if !root_matches {
        return Err("当前游戏目录已切换，已取消快捷启动".into());
    }
    target
        .verify_selected(settings, game_root, version)
        .map_err(|e| format!("快捷启动目标复核失败，已取消启动：{e}"))?;
    Ok(())
}

fn verify_shortcut_current_account(current: &Settings, account: &Account) -> Result<(), String> {
    if current.load_error.is_some() {
        return Err("启动准备期间配置无法读取，已取消快捷启动".into());
    }
    let Some(selected) = current.current_account() else {
        return Err("启动准备期间账号已移除，已取消快捷启动".into());
    };
    if selected.uuid != account.uuid || selected.kind != account.kind
        || selected.name != account.name || selected.auth_server != account.auth_server
        || selected.access_token != account.access_token
    {
        return Err("启动准备期间账号已变化，已取消快捷启动".into());
    }
    Ok(())
}

/// quickPlayMultiplayer 参数只允许由版本元数据生成一次，值必须已替换为规范化地址。
fn apply_quick_play_args(game: &mut [String], canonical: &str) -> Result<(), String> {
    let mut flag_indices = Vec::new();
    for (i, arg) in game.iter().enumerate() {
        if arg.as_str() == "--quickPlayMultiplayer" {
            flag_indices.push(i);
        } else if arg.starts_with("--quickPlayMultiplayer=") {
            return Err("版本元数据中的 quickPlayMultiplayer 参数格式不受支持".into());
        }
    }
    if flag_indices.len() != 1 {
        return Err("版本元数据未生成唯一的 quickPlayMultiplayer 参数".into());
    }
    let idx = flag_indices[0];
    if idx + 1 >= game.len() {
        return Err("quickPlayMultiplayer 参数缺少服务器地址".into());
    }
    if game[idx + 1].as_str() != canonical {
        return Err("quickPlayMultiplayer 参数值无效".into());
    }
    if game.iter().any(|arg| arg.contains("${quickPlayMultiplayer}")) {
        return Err("存在未解析的 quickPlayMultiplayer 占位符".into());
    }
    Ok(())
}

/// 旧版 --server/--port：兼容元数据已有占位符或参数，但最终保证各只出现一次且独立传递。
fn apply_legacy_args(game: &mut Vec<String>, host: &str, port: u16) -> Result<(), String> {
    let mut cleaned = Vec::with_capacity(game.len() + 4);
    let mut i = 0;
    while i < game.len() {
        let arg = game[i].as_str();
        if arg == "--server" || arg == "--port" {
            if i + 1 >= game.len() || game[i + 1].starts_with("--") {
                return Err(format!("版本元数据中的 {arg} 参数不完整"));
            }
            i += 2;
            continue;
        }
        if arg.starts_with("--server=") || arg.starts_with("--port=") {
            i += 1;
            continue;
        }
        cleaned.push(game[i].clone());
        i += 1;
    }
    if cleaned
        .iter()
        .any(|arg| arg.contains("${server}") || arg.contains("${port}"))
    {
        return Err("存在未解析的服务器占位符".into());
    }
    cleaned.push("--server".into());
    cleaned.push(host.to_string());
    cleaned.push("--port".into());
    cleaned.push(port.to_string());
    *game = cleaned;
    Ok(())
}

fn apply_direct_game_args(
    game: &mut Vec<String>,
    mode: DirectMode,
    address: &ServerAddress,
) -> Result<(), String> {
    match mode {
        DirectMode::QuickPlay => apply_quick_play_args(game, &address.canonical()),
        DirectMode::Legacy => apply_legacy_args(game, &address.host(), address.port()),
    }
}

pub async fn launch(
    app: Option<Emitter>,
    settings: &Settings,
    account: &Account,
    version: &str,
    game_root: &Path,
    direct: Option<(&ServerAddress, &SupportProof)>,
    shortcut: Option<&ShortcutTarget>,
) -> Result<LaunchResult, String> {
    install::validate_name(version).map_err(|e| format!("版本 {version}：{e}"))?;
    check_launch_modes(direct.is_some(), shortcut.is_some())?;
    if shortcut.is_some() {
        check_shortcut_before_spawn(
            settings,
            game_root,
            version,
            shortcut,
            current_game_root_matches(game_root),
        )?;
    }
    // 直连启动只接受调用方确认阶段固定并传入的证明，绝不在此重新解析并采用新身份；
    // 入口、生成参数前与 spawn 前三处复核任一失败都直接报错，不回退普通启动。
    let direct_addr: Option<ServerAddress> = direct.map(|(addr, _)| addr.clone());
    let direct_proof: Option<&SupportProof> = direct.map(|(_, proof)| proof);
    let direct_entry_mode = match (&direct_addr, direct_proof) {
        (None, None) => None,
        (Some(_), Some(proof)) => {
            if !active_root_matches(proof.root_canonical()) {
                return Err("当前游戏目录与确认的游戏根不一致，已拒绝直连启动".into());
            }
            let mode = install::servers::verify_support_unchanged(game_root, version, proof)
                .map_err(|e| format!("直连目标入口复核失败，已取消启动：{e}"))?;
            if mode != proof.mode() {
                return Err("直连支持模式已变化，已拒绝直连启动".into());
            }
            Some(mode)
        }
        _ => return Err("直连启动证明状态不完整，已取消启动".into()),
    };
    // 在任何异步准备前固定本次游戏根与版本身份（始终取非隔离的 versions/<版本名>），
    // 之后不再读取可变的全局游戏根来决定账本。
    let isolated = settings.version_isolation;
    let (game_dir, version_dir) = launch_paths(game_root, version, isolated);
    let playtime_pin = match install::playtime::pin(&version_dir) {
        Ok(pin) => Some(pin),
        Err(e) => {
            crate::log_warn!("本次游玩时长不统计：{e}");
            None
        }
    };

    // 直连必须使用 SupportProof 携带的已核实合并元数据；普通启动沿用既有全局读取路径。
    let loaded_merged: Option<VersionJson> = if direct_proof.is_none() {
        Some(install::load_merged(version)?)
    } else {
        None
    };
    let merged: &VersionJson = match direct_proof {
        Some(proof) => proof.merged(),
        None => loaded_merged
            .as_ref()
            .ok_or_else(|| "无法加载版本元数据".to_string())?,
    };
    let required = merged.required_java();
    let component = merged.java_version.as_ref().map(|j| j.component.clone()).unwrap_or_default();

    // 启动前自检：共享的 libraries / assets 被清过（或底座是从缓存里只恢复了 json+jar），
    // classpath 就会指向不存在的 jar，游戏起来直接 ClassNotFound。缺什么先补齐再启动。
    let versions = game_root.join("versions");
    if install::missing_files_in(&versions, version) > 0 {
        let fix = Progress::new("补齐缺失的游戏文件");
        let _fix_stop = StopGuard(fix.spawn_reporter(app.clone(), "launch-progress"));
        install::install(app.as_ref(), settings, version, version, &fix).await?;
    }

    // 这一路要一直报到进程起来为止：遮罩上的阶段文案得跟着走，
    // 否则「检测 Java 环境」会一直挂到游戏出来，看着像卡住。
    let prog = Progress::new("检测 Java 环境");
    let _stop = StopGuard(prog.spawn_reporter(app.clone(), "launch-progress"));
    let java_exe = crate::java::ensure(app.as_ref(), settings, required, &component, &prog).await?;

    prog.set_label("整理启动参数");

    // 生成参数前重新核实版本/目标：根目录切换、版本目录被替换或元数据变化都拒绝直连。
    let direct_mode = match (&direct_addr, direct_proof) {
        (Some(_), Some(proof)) => {
            if !active_root_matches(proof.root_canonical()) {
                return Err("游戏目录已切换，已取消直连启动".into());
            }
            let current_mode =
                install::servers::verify_support_unchanged(game_root, version, proof)
                    .map_err(|e| format!("直连目标复核失败，已取消启动：{e}"))?;
            if current_mode != proof.mode() || Some(current_mode) != direct_entry_mode {
                return Err("直连支持模式在准备期间发生变化，已取消启动".into());
            }
            Some(current_mode)
        }
        (None, None) => {
            if direct_entry_mode.is_some() {
                return Err("直连启动证明状态不完整，已取消启动".into());
            }
            None
        }
        _ => return Err("直连启动证明状态不完整，已取消启动".into()),
    };

    // 目录准备（游戏根与版本目录已在入口固定）
    for sub in ["mods", "saves", "resourcepacks", "shaderpacks", "config", "logs", "screenshots"] {
        let _ = std::fs::create_dir_all(game_dir.join(sub));
    }
    let natives = version_dir.join("natives");
    let _ = std::fs::create_dir_all(&natives);
    // 全屏 / 窗口尺寸都靠 options.txt 落地，启动前先按设置覆盖
    apply_window_mode(&game_dir, settings);
    let windowed = settings.window_mode == "window";

    // 依赖与 classpath
    let mut features = launch_features(&settings.window_mode, settings.width, settings.height);
    if direct_mode == Some(DirectMode::QuickPlay) {
        features.insert("is_quick_play_multiplayer".to_string(), true);
    }

    // classpath：同一个 group:artifact[:classifier] 只留最后出现的一份。
    // 版本 json 里经常残留旧依赖（如 asm 9.6 与 9.10.1 并存），
    // 两份同名 jar 一起塞进 classpath 会让 Fabric 直接抛
    // "duplicate ASM classes found on classpath" 秒崩。
    let mut cp_keys: Vec<String> = Vec::new();
    let mut cp_paths: Vec<String> = Vec::new();
    for lib in &merged.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        if let Some(art) = lib.artifact() {
            let rel = install::validate_library_rel_path(lib, &art)?;
            let path = paths::libraries_dir().join(&rel);
            let path = path.to_string_lossy().to_string();
            let key = dep_key(&lib.name);
            match cp_keys.iter().position(|k| *k == key) {
                Some(i) => cp_paths[i] = path,
                None => {
                    cp_keys.push(key);
                    cp_paths.push(path);
                }
            }
        }
    }
    let mut classpath_entries: Vec<String> = Vec::new();
    for p in cp_paths {
        if !classpath_entries.iter().any(|e| e.eq_ignore_ascii_case(&p)) {
            classpath_entries.push(p);
        }
    }
    let jar = install::client_jar(&versions, version)?;
    classpath_entries.push(jar.to_string_lossy().to_string());
    let cp_sep = if cfg!(windows) { ";" } else { ":" };
    let classpath = classpath_entries.join(cp_sep);

    let assets_id = if merged.assets.is_empty() { "legacy".to_string() } else { merged.assets.clone() };
    install::validate_asset_index_id(&assets_id)?;
    let assets_root = asset_root(&assets_id);

    let mut map: HashMap<&str, String> = HashMap::new();
    map.insert("auth_player_name", account.name.clone());
    map.insert("version_name", version.to_string());
    map.insert("game_directory", game_dir.to_string_lossy().to_string());
    map.insert("assets_root", assets_root.to_string_lossy().to_string());
    map.insert("game_assets", assets_root.to_string_lossy().to_string());
    map.insert("assets_index_name", assets_id.clone());
    map.insert("auth_uuid", account.uuid.replace('-', ""));
    map.insert("auth_access_token", account.access_token.clone());
    map.insert("auth_session", format!("token:{}:{}", account.access_token, account.uuid.replace('-', "")));
    map.insert("auth_xuid", account.xuid.clone());
    map.insert("clientid", String::new());
    map.insert(
        "user_type",
        match account.kind.as_str() {
            "microsoft" => "msa",
            // 外置登录按 mojang 走：injector 会截住认证请求，identity 由皮肤站签发
            "authlib" => "mojang",
            _ => "legacy",
        }
        .to_string(),
    );
    map.insert("user_properties", "{}".into());
    map.insert("user_properties_json", "{}".into());
    map.insert("version_type", if merged.kind.is_empty() { "release".into() } else { merged.kind.clone() });
    map.insert("natives_directory", natives.to_string_lossy().to_string());
    map.insert("launcher_name", LAUNCHER_NAME.to_string());
    map.insert("launcher_version", LAUNCHER_VERSION.to_string());
    map.insert("classpath", classpath.clone());
    map.insert("classpath_separator", cp_sep.to_string());
    map.insert("library_directory", paths::libraries_dir().to_string_lossy().to_string());
    map.insert("resolution_width", settings.width.to_string());
    map.insert("resolution_height", settings.height.to_string());
    if let (Some(addr), Some(mode)) = (&direct_addr, direct_mode) {
        match mode {
            DirectMode::QuickPlay => {
                map.insert("quickPlayMultiplayer", addr.canonical());
            }
            DirectMode::Legacy => {
                map.insert("server", addr.host());
                map.insert("port", addr.port().to_string());
            }
        }
    }

    // 内存：自动模式按物理内存分档，手动模式用设置值
    let mem = crate::java::resolve_memory(settings);
    let xms = (mem / 2).clamp(512, mem);
    let mut jvm: Vec<String> = vec![
        format!("-Xmx{mem}M"),
        format!("-Xms{xms}M"),
        "-Dfile.encoding=UTF-8".into(),
        "-Dstdout.encoding=UTF-8".into(),
        "-Dstderr.encoding=UTF-8".into(),
        format!("-Dminecraft.launcher.brand={LAUNCHER_NAME}"),
        format!("-Dminecraft.launcher.version={LAUNCHER_VERSION}"),
        "-Dlog4j2.formatMsgNoLookups=true".into(),
        "-Dfml.ignoreInvalidMinecraftCertificates=true".into(),
        "-Dfml.ignorePatchDiscrepancies=true".into(),
        format!("-Djava.library.path={}", natives.to_string_lossy()),
        format!("-Djna.tmpdir={}", natives.to_string_lossy()),
        format!("-Dorg.lwjgl.system.SharedLibraryExtractPath={}", natives.to_string_lossy()),
        format!("-Dio.netty.native.workdir={}", natives.to_string_lossy()),
    ];

    // 外置登录：把 authlib-injector 挂上去，认证服务器指到账号里存的那个根地址
    if account.kind == "authlib" {
        let api = crate::auth::normalize_api_root(&account.auth_server);
        if api.is_empty() {
            return Err("这个外置账号没记录认证服务器地址，请重新登录一次".into());
        }
        crate::auth::validate_yggdrasil_url(&api)?;
        let jar = crate::auth::ensure_injector(&prog).await?;
        let arg = crate::auth::authlib_jvm_arg(&api, &jar)?;
        jvm.insert(0, arg);
    }

    // 自动优化：G1 + 合理停顿目标 + 去重；参数按堆大小与 Java 版本适配，避免被新版 JVM 拒绝
    if settings.optimize_jvm {
        jvm.push("-XX:+UseG1GC".into());
        jvm.push("-XX:+ParallelRefProcEnabled".into());
        jvm.push("-XX:MaxGCPauseMillis=200".into());
        jvm.push("-XX:-OmitStackTraceInFastThrow".into());
        jvm.push("-XX:+DisableExplicitGC".into());
        let region = if mem >= 8192 {
            32
        } else if mem >= 4096 {
            16
        } else if mem >= 2048 {
            8
        } else {
            4
        };
        jvm.push(format!("-XX:G1HeapRegionSize={region}M"));
        if required >= 8 {
            jvm.push("-XX:+UseStringDeduplication".into());
        }
    }

    // 日志配置
    if let Some(logging) = &merged.logging {
        if let Some(client) = &logging.client {
            // 版本 json 的 logging.file 通常只有 id 没有 path，装的时候是按「版本名.xml」落盘的，
            // 这里必须用同一套命名；给空串会退化成 log_configs 目录本身，log4j 打开目录失败后再抛 NPE
            let name = install::validate_log_config_path(client, version)?;
            let cfg = paths::assets_dir().join("log_configs").join(&name);
            if cfg.is_file() {
                jvm.push(format!("-Dlog4j.configurationFile={}", cfg.to_string_lossy()));
            }
        }
    }

    let mut game: Vec<String> = Vec::new();
    match (&merged.arguments, &merged.minecraft_arguments) {
        (Some(args), _) => {
            let jvm_args = VersionJson::flatten_args(&args.jvm, &features);
            for a in jvm_args {
                jvm.push(substitute(&a, &map));
            }
            let game_args = VersionJson::flatten_args(&args.game, &features);
            for a in game_args {
                game.push(substitute(&a, &map));
            }
        }
        (None, Some(raw)) => {
            jvm.push("-cp".into());
            jvm.push(classpath.clone());
            for a in split_args(raw) {
                game.push(substitute(&a, &map));
            }
        }
        _ => {
            jvm.push("-cp".into());
            jvm.push(classpath.clone());
        }
    }

    // 分辨率（现代版本参数里没有 --width/--height 时补上；最大化 / 全屏不需要）
    if windowed
        && settings.width > 0
        && settings.height > 0
        && !game.iter().any(|a| a == "--width")
        && merged.arguments.is_some()
    {
        game.push("--width".into());
        game.push(settings.width.to_string());
        game.push("--height".into());
        game.push(settings.height.to_string());
    }

    // 直连参数在普通元数据参数展开与分辨率补齐之后落定；失败直接中止，不回退普通启动。
    if let (Some(addr), Some(mode)) = (&direct_addr, direct_mode) {
        apply_direct_game_args(&mut game, mode, addr)?;
    }

    // 用户自定义 JVM 参数
    for a in split_args(&settings.jvm_args) {
        jvm.push(a);
    }

    let main_class = validate_main_class(&merged.main_class)?;

    prog.set_label("启动游戏进程");

    let mut cmd = Command::new(&java_exe);
    cmd.current_dir(&game_dir);
    for a in &jvm {
        cmd.arg(a);
    }
    cmd.arg(&main_class);
    for a in &game {
        cmd.arg(a);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let auth_session = map.get("auth_session").cloned().unwrap_or_default();
    let secrets = [
        account.access_token.clone(),
        account.refresh_token.clone(),
        auth_session,
    ];
    let (display_summary, command_text, logged_game) =
        format_command_summary(&java_exe, &jvm, &main_class, &game, &secrets);
    let _ = install::safe_fs::write_atomic(
        &paths::logs_dir().join("latest-command.txt"),
        command_text.as_bytes(),
    );

    // 参数生成与 authlib 准备之后、真正 spawn 之前做最终复核：
    // 游戏根、版本身份/元数据摘要、直连模式与快捷方式目标任一变化都取消启动；
    // 普通启动直接通过。
    let _final_direct_mode = verify_direct_before_spawn(
        game_root,
        version,
        direct_addr.as_ref(),
        direct_proof,
        direct_mode,
    )?;
    if shortcut.is_some() {
        let current = Settings::load();
        verify_shortcut_current_account(&current, account)?;
        check_shortcut_before_spawn(
            &current,
            game_root,
            version,
            shortcut,
            current_game_root_matches(game_root),
        )?;
    }

    let mut child = cmd.spawn().map_err(|e| format!("启动进程失败：{e}"))?;
    let started_at = Instant::now();
    let playtime_session = playtime_pin.map(|pin| pin.start(started_at));
    let pid = child.id();
    crate::log_info!(
        "启动游戏：版本={version} pid={pid} java={} 目录={}",
        java_exe.display(),
        game_dir.display()
    );
    crate::log_trace!(
        "游戏命令：{} {}",
        java_exe.display(),
        logged_game.join(" ")
    );
    if let Ok(mut d) = LAST_DIR.lock() {
        *d = Some(game_dir.clone());
    }
    prog.set_label("游戏进程已启动");
    if settings.window_mode == "maximized" {
        spawn_maximize(pid);
    }
    let generation = register_game_run(pid, version);

    // 输出转发：logs 目录不一定存在（新建的根目录、游戏没起来就崩），先建出来再写
    let log_dir = game_dir.join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("launcher-output.log");
    // 每次启动清空，崩溃定位只认这一次的输出，别把上一次的残留当证据
    let _ = std::fs::write(&log_path, "");

    // 面板优先跟 logs/latest.log：那是纯文本（[时间] [线程/级别]: 内容），跟玩家自己打开看到的一样；
    // 游戏装了 log4j 配置后 stdout 走的是 LegacyXMLLayout，直接贴面板全是 XML 标签。
    // 只有在 latest.log 一直没出现（游戏没活到写日志就崩）时，才退回显示原始 stdout。
    let use_latest = Arc::new(AtomicBool::new(false));
    if let Some(out) = child.stdout.take() {
        let app2 = app.clone();
        let lp = log_path.clone();
        let flag = use_latest.clone();
        std::thread::spawn(move || {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&lp).ok();
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(f) = file.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
                if !flag.load(Ordering::Relaxed) {
                    if let Some(a) = &app2 {
                        a.emit("game-log", GameLog { line: line.clone() });
                    }
                }
            }
        });
    }
    if let Some(err) = child.stderr.take() {
        let app2 = app.clone();
        let lp = log_path.clone();
        let flag = use_latest.clone();
        std::thread::spawn(move || {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&lp).ok();
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(f) = file.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
                if !flag.load(Ordering::Relaxed) {
                    if let Some(a) = &app2 {
                        a.emit("game-log", GameLog { line: line.clone() });
                    }
                }
            }
        });
    }
    let tail_stop = Arc::new(AtomicBool::new(false));
    let tail_done = Arc::new(AtomicBool::new(false));
    {
        let app2 = app.clone();
        let flag = use_latest.clone();
        let latest = log_dir.join("latest.log");
        let stop = tail_stop.clone();
        let done = tail_done.clone();
        std::thread::spawn(move || tail_latest_log(&latest, app2, flag, stop, done));
    }

    let app3 = app.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        let ended_at = Instant::now();
        // wait 成功才消费一次会话；结算失败只记录，不改变退出分类、不阻塞事件
        let settlement = consume_session_on_wait(
            status.is_ok(),
            playtime_session,
            ended_at,
            install::playtime::Session::finish,
        );
        if let Err(e) = settlement {
            crate::log_warn!("游玩时长保存失败（pid={pid}）：{e}");
        }
        // 输出转发线程可能还在把最后的堆栈写进文件，等一小会儿再让 UI 去读
        std::thread::sleep(std::time::Duration::from_millis(250));
        // 先把跟日志的线程收掉，不然它会在「游戏已退出 / 崩溃定位」之后再把尾巴贴上来，
        // 结论又被顶到面板外
        tail_stop.store(true, Ordering::Relaxed);
        for _ in 0..100 {
            if tail_done.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = publish_game_exit(app3.as_ref(), pid, generation, &status);
    });

    Ok(LaunchResult { pid, command: display_summary })
}

/// 跟着 logs/latest.log 读：文件一出现就切到它，游戏退出后把最后几行读完再收工。
/// latest.log 是纯文本，面板显示它比显示 stdout 的 XML 干净得多。
fn tail_latest_log(
    path: &Path,
    app: Option<Emitter>,
    flag: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
) {
    // 最多等 8 秒；等不到就说明游戏没活到写日志，继续用 stdout 那条链路
    for _ in 0..32 {
        if path.is_file() {
            break;
        }
        if stop.load(Ordering::Relaxed) {
            done.store(true, Ordering::Relaxed);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    if !path.is_file() {
        done.store(true, Ordering::Relaxed);
        return;
    }
    flag.store(true, Ordering::Relaxed);

    // 上一次留下的 latest.log 可能还在，先记下长度：等游戏把它截断/重建再从 0 读，
    // 免得把上一局的日志当成这一局的
    let mut pos = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut rest = String::new();
    loop {
        if let Ok(mut f) = std::fs::File::open(path) {
            if let Ok(meta) = f.metadata() {
                let len = meta.len();
                if len < pos {
                    // 文件被截断了：这一局从头开始
                    pos = 0;
                }
                if len > pos && f.seek(SeekFrom::Start(pos)).is_ok() {
                    let mut buf = Vec::new();
                    if f.read_to_end(&mut buf).is_ok() {
                        pos = len;
                        rest.push_str(&String::from_utf8_lossy(&buf));
                        while let Some(i) = rest.find('\n') {
                            let line: String = rest.drain(..=i).collect();
                            let line = line.trim_end_matches(['\n', '\r']).to_string();
                            if let Some(a) = &app {
                                a.emit("game-log", GameLog { line });
                            }
                        }
                    }
                }
            }
        }
        // 进程退出后由退出线程打招呼：把剩下的读完就收工，让结论排在最后
        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    done.store(true, Ordering::Relaxed);
}

#[allow(dead_code)]
fn _unused(_: &Path) {}






#[cfg(test)]
mod tests {
    #[test]
    fn shortcut_rechecks_current_account_and_configuration() {
        let account = crate::settings::Account::offline("Synthetic");
        let mut cfg = crate::settings::Settings {
            accounts: vec![account.clone()],
            selected_account: 0,
            ..crate::settings::Settings::default()
        };
        verify_shortcut_current_account(&cfg, &account).unwrap();
        cfg.accounts[0].access_token = "changed-fixture-token".into();
        assert!(verify_shortcut_current_account(&cfg, &account).is_err());
        cfg.accounts[0] = account.clone();
        cfg.load_error = Some("fixture corrupt".into());
        assert!(verify_shortcut_current_account(&cfg, &account).is_err());
        cfg.load_error = None;
        cfg.accounts.clear();
        assert!(verify_shortcut_current_account(&cfg, &account).is_err());
    }

    use super::*;

    #[test]
    fn launch_command_log_redacts_auth_tokens() {
        let args = [
            "--accessToken",
            "secret-access-token",
            "--session=token:secret-session",
            "--username",
            "player",
        ]
        .map(str::to_string);
        let logged = redact_game_args(&args).join(" ");

        assert!(!logged.contains("secret-access-token"));
        assert!(!logged.contains("secret-session"));
        assert!(logged.contains("--accessToken <redacted>"));
        assert!(logged.contains("--session=<redacted>"));
        assert!(logged.contains("--username player"));

        let mut args = redact_game_args(&[
            "--custom-flag".to_string(),
            "secret-token-value".to_string(),
            "--version".to_string(),
            "1.20.4".to_string(),
        ]);
        redact_secret_values(&mut args, &["secret-token-value".to_string()]);
        let logged = args.join(" ");
        assert!(!logged.contains("secret-token-value"), "{logged}");
        assert!(logged.contains("--custom-flag <redacted>"), "{logged}");
        assert!(logged.contains("--version 1.20.4"), "{logged}");
    }

    #[test]
    fn command_summary_scrubs_paths_and_credentials_while_preserving_context() {
        let java = Path::new(r"C:\Users\mockuser\jdk-21\bin\java.exe");
        let jvm = vec![
            "-Xmx4096M".to_string(),
            "-Xms2048M".to_string(),
            r"-Djava.library.path=C:\Users\mockuser\.minecraft\natives".to_string(),
            "-Dhttp.proxyPassword=mock-proxy-pass".to_string(),
        ];
        let game = vec![
            "--username".to_string(),
            "DemoPlayer".to_string(),
            "--version".to_string(),
            "1.21.4".to_string(),
            "--gameDir".to_string(),
            r"C:\Users\mockuser\.minecraft\versions\1.21.4".to_string(),
            "--accessToken".to_string(),
            "mock-access-token".to_string(),
            "--session".to_string(),
            "token:mock-session-token:0000".to_string(),
        ];
        let secrets = vec![
            "mock-access-token".to_string(),
            "token:mock-session-token:0000".to_string(),
        ];

        let (display_summary, command_text, logged_game) = format_command_summary(
            java,
            &jvm,
            "net.minecraft.client.main.Main",
            &game,
            &secrets,
        );

        for text in [&display_summary, &command_text] {
            assert!(!text.contains("mockuser"), "{text}");
            assert!(!text.contains("mock-proxy-pass"), "{text}");
            assert!(!text.contains("mock-access-token"), "{text}");
            assert!(!text.contains("mock-session-token"), "{text}");
        }
        assert!(display_summary.contains("-Xmx4096M"), "{display_summary}");
        assert!(
            display_summary.contains("net.minecraft.client.main.Main"),
            "{display_summary}"
        );
        assert!(
            command_text.contains(r"C:\Users\***\jdk-21\bin\java.exe"),
            "{command_text}"
        );
        assert!(command_text.contains("--username DemoPlayer"), "{command_text}");
        assert!(command_text.contains("--version 1.21.4"), "{command_text}");
        assert!(
            logged_game
                .iter()
                .all(|a| !a.contains("mockuser") && !a.contains("mock-access-token"))
        );
    }

    #[test]
    fn main_class_rejects_option_and_argfile_shapes() {
        assert_eq!(validate_main_class("").unwrap(), "net.minecraft.client.main.Main");
        assert_eq!(
            validate_main_class("net.fabricmc.loader.impl.launch.knot.KnotClient").unwrap(),
            "net.fabricmc.loader.impl.launch.knot.KnotClient"
        );
        for bad in [
            "-javaagent:evil.jar",
            "@argfile",
            " net.minecraft.client.main.Main",
            "net.minecraft.client.main.Main ",
            "net.minecraft.client.main.Main extra",
            "a/b",
            "a;b",
            "a:b",
            "a\nb",
        ] {
            assert!(validate_main_class(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn window_mode_writes_options() {
        let dir = crate::util::temp_test_dir("opt");
        std::fs::write(
            dir.join("options.txt"),
            "fov:0.5\nfullscreen:false\noverrideWidth:800\noverrideHeight:600\n",
        )
        .unwrap();

        let mut s = Settings {
            window_mode: "fullscreen".into(),
            ..Default::default()
        };
        apply_window_mode(&dir, &s);
        let t = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(t.contains("fullscreen:true"));
        assert!(t.contains("fov:0.5"), "其它选项必须原样保留：{t}");
        assert_eq!(t.matches("fullscreen:").count(), 1, "不能写出重复的键：{t}");

        s.window_mode = "window".into();
        s.width = 1600;
        s.height = 900;
        apply_window_mode(&dir, &s);
        let t = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(t.contains("fullscreen:false"));
        assert!(t.contains("overrideWidth:1600"));
        assert!(t.contains("overrideHeight:900"));
        assert!(!t.contains("800"), "旧尺寸应被覆盖：{t}");

        // 文件不存在时也要能新建
        let _ = std::fs::remove_file(dir.join("options.txt"));
        apply_window_mode(&dir, &s);
        let t = std::fs::read_to_string(dir.join("options.txt")).unwrap();
        assert!(t.contains("overrideWidth:1600"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_default_to_chinese_without_overriding_existing_language() {
        let dir = crate::util::temp_test_dir("lang-options");
        let settings = Settings::default();

        apply_window_mode(&dir, &settings);
        let path = dir.join("options.txt");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("lang:").count(), 1);
        assert!(text.contains("lang:zh_cn"));

        std::fs::write(&path, "lang:en_us\nfullscreen:false\n").unwrap();
        apply_window_mode(&dir, &settings);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("lang:").count(), 1);
        assert!(text.contains("lang:en_us"));
        assert!(!text.contains("lang:zh_cn"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn stop_pid_tree_kills_root_and_descendant() {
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
        fn alive(pid: u32) -> bool {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
            unsafe {
                let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if handle.is_null() {
                    return false;
                }
                CloseHandle(handle);
                true
            }
        }
        let mut root = KillOnDrop(Some(
            std::process::Command::new("cmd")
                .args(["/C", "start /b ping -n 30 127.0.0.1 > nul & ping -n 30 127.0.0.1 > nul"])
                .creation_flags(0x08000000)
                .spawn()
                .expect("启动带子孙的根进程"),
        ));
        let root_pid = root.0.as_ref().unwrap().id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut descendants = Vec::new();
        while std::time::Instant::now() < deadline {
            descendants = descendant_pids(root_pid);
            if !descendants.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert!(alive(root_pid), "根进程应仍在运行");
        assert!(
            !descendants.is_empty(),
            "cmd 拉起的 ping 应出现在进程树里，实际子孙：{descendants:?}"
        );
        stop_pid_tree(root_pid).expect("结束进程树");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline && descendants.iter().any(|pid| alive(*pid)) {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        for pid in &descendants {
            assert!(!alive(*pid), "子孙进程 {pid} 应已结束");
        }
        let root_status = root.0.as_mut().unwrap().wait();
        assert!(root_status.is_ok(), "根进程应已可回收");
        root.0.take();
    }

    static TEST_GAME_LOCK: Mutex<()> = Mutex::new(());

    struct Waited {
        pid: u32,
        status: std::io::Result<std::process::ExitStatus>,
    }

    #[test]
    fn wait_exit_worker() {
        if let Ok(code) = std::env::var("GLAZE_TEST_WAIT_EXIT_CODE") {
            std::process::exit(code.parse().unwrap());
        }
    }

    fn spawn_and_wait(code: i32) -> Waited {
        // 直接等待测试子进程，避免命令解释器初始化失败干扰退出码断言。
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "mc::launch::tests::wait_exit_worker"])
            .env("GLAZE_TEST_WAIT_EXIT_CODE", code.to_string())
            .stdout(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().expect("启动等待测试进程");
        let pid = child.id();
        let status = child.wait();
        Waited { pid, status }
    }

    type RecordedEvents = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

    fn collect_events() -> (Emitter, RecordedEvents) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let emitter = Emitter::new(move |name, value| {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((name.to_string(), value));
        });
        (emitter, events)
    }

    fn reset_global_run() {
        *GAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *RUN_TOKEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    #[test]
    fn stop_game_kills_tracked_process() {
        let _test_guard = TEST_GAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 > nul"])
            .spawn()
            .expect("spawn dummy");
        let pid = child.id();
        if let Ok(mut g) = GAME.lock() {
            *g = Some(GameRunInfo { pid, version: "test".to_string(), stopped: false });
        }
        stop_game().expect("stop ok");
        std::thread::sleep(std::time::Duration::from_millis(800));
        let status = child.try_wait().expect("try_wait").expect("进程应已结束");
        let exit = finish_game(pid, i64::from(status.code().unwrap_or(-1)));
        assert!(exit.stopped);
        assert!(!exit.is_crash());
        assert!(game_info().is_none());
        // 下一局自然异常退出时不继承主动结束标记。
        let mut child = Command::new("cmd").args(["/C", "exit 1"]).spawn().unwrap();
        let pid = child.id();
        *GAME.lock().unwrap() = Some(GameRunInfo { pid, version: "test".into(), stopped: false });
        let status = child.wait().unwrap();
        let exit = finish_game(pid, i64::from(status.code().unwrap_or(-1)));
        assert!(exit.is_crash());
        assert!(game_info().is_none());
    }

    #[test]
    fn actual_wait_emits_game_exit_only_for_matching_runs() {
        let _test_guard = TEST_GAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_global_run();
        let (emitter, events) = collect_events();

        // 正常退出
        let waited = spawn_and_wait(0);
        let generation = register_game_run(waited.pid, "normal");
        let exit = publish_game_exit(Some(&emitter), waited.pid, generation, &waited.status)
            .expect("匹配代次的正常退出应发出事件");
        assert_eq!(exit.code, 0);
        assert!(!exit.stopped);
        assert!(!exit.is_crash());
        assert!(game_info().is_none());

        // 主动结束
        let waited = spawn_and_wait(1);
        let generation = register_game_run(waited.pid, "stopped");
        if let Some(info) = GAME.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            info.stopped = true;
        }
        let exit = publish_game_exit(Some(&emitter), waited.pid, generation, &waited.status)
            .expect("匹配代次的主动结束应发出事件");
        assert!(exit.stopped);
        assert!(!exit.is_crash());
        assert!(game_info().is_none());

        // 崩溃退出
        let waited = spawn_and_wait(3);
        let generation = register_game_run(waited.pid, "crash");
        let exit = publish_game_exit(Some(&emitter), waited.pid, generation, &waited.status)
            .expect("匹配代次的崩溃退出应发出事件");
        assert_eq!(exit.code, 3);
        assert!(exit.is_crash());
        assert!(game_info().is_none());

        let recorded = events.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(recorded.len(), 3);
        assert!(recorded.iter().all(|(name, _)| name == "game-exit"));
        assert_eq!(recorded[0].1["code"], 0);
        assert_eq!(recorded[1].1["stopped"].as_bool(), Some(true));
        assert_eq!(recorded[2].1["code"], 3);
        drop(recorded);
        reset_global_run();
    }

    #[test]
    fn stale_waited_process_cannot_emit_exit_or_clear_new_run() {
        let _test_guard = TEST_GAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_global_run();
        let (emitter, events) = collect_events();
        let waited = spawn_and_wait(2);
        let stale_generation = register_game_run(waited.pid, "old");
        // 模拟 PID 复用：新会话占用同一 PID 与新代次
        let current_generation = register_game_run(waited.pid, "new");
        assert_ne!(stale_generation, current_generation);

        let stale = publish_game_exit(Some(&emitter), waited.pid, stale_generation, &waited.status);
        assert!(stale.is_none(), "代次失配不能发 game-exit");
        assert!(events.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        let info = game_info().expect("新会话必须保留");
        assert_eq!(info.pid, waited.pid);
        assert_eq!(info.version, "new");

        let exit = publish_game_exit(Some(&emitter), waited.pid, current_generation, &waited.status)
            .expect("匹配代次才发出事件");
        assert_eq!(exit.code, 2);
        assert!(game_info().is_none());
        assert_eq!(events.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);
        reset_global_run();
    }

    #[test]
    fn shared_and_isolated_use_same_version_identity_dir() {
        let root = Path::new("game-root");
        let (shared_game, shared_ver) = launch_paths(root, "1.20.4", false);
        let (isolated_game, isolated_ver) = launch_paths(root, "1.20.4", true);
        assert_eq!(shared_game.as_path(), root);
        assert_eq!(isolated_game, root.join("versions").join("1.20.4"));
        assert_eq!(shared_ver, root.join("versions").join("1.20.4"));
        assert_eq!(shared_ver, isolated_ver, "实例身份目录与隔离开关无关");
    }

    #[test]
    fn playtime_session_is_consumed_once_only_after_successful_wait() {
        struct Dummy;
        let ended = Instant::now();
        let calls = std::cell::Cell::new(0);
        let ok = consume_session_on_wait(false, Some(Dummy), ended, |_, _| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(ok.is_ok());
        assert_eq!(calls.get(), 0, "wait 错误不能结算");

        let ok = consume_session_on_wait::<Dummy>(true, None, ended, |_, _| {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert!(ok.is_ok());
        assert_eq!(calls.get(), 0, "准备或 spawn 失败没有会话可结算");

        let seen = std::cell::Cell::new(None);
        let ok = consume_session_on_wait(true, Some(Dummy), ended, |_, at| {
            calls.set(calls.get() + 1);
            seen.set(Some(at));
            Ok(())
        });
        assert!(ok.is_ok());
        assert_eq!(calls.get(), 1, "成功 wait 只结算一次");
        assert_eq!(seen.get(), Some(ended), "必须使用 wait 返回时注入的结束时间");

        let error =
            consume_session_on_wait(true, Some(Dummy), ended, |_, _| Err("disk full".into()));
        assert_eq!(error.unwrap_err(), "disk full");
    }

    #[test]
    fn stale_generation_cannot_clear_new_run_with_reused_pid() {
        let mut game = Some(GameRunInfo {
            pid: 4242,
            version: "new".into(),
            stopped: false,
        });
        let mut token = Some(RunToken {
            pid: 4242,
            generation: 2,
        });
        let stale = apply_finish(&mut game, &mut token, 4242, Some(1), 1);
        assert_eq!(stale.code, 1);
        assert!(!stale.stopped);
        assert!(game.is_some(), "旧代次不能清掉新会话");
        assert_eq!(token.as_ref().map(|t| t.generation), Some(2));

        let current = apply_finish(&mut game, &mut token, 4242, Some(2), 0);
        assert_eq!(current.code, 0);
        assert!(!current.stopped);
        assert!(game.is_none());
        assert!(token.is_none());

        let mut game = Some(GameRunInfo {
            pid: 7,
            version: "x".into(),
            stopped: true,
        });
        let mut token = Some(RunToken {
            pid: 7,
            generation: 9,
        });
        let stopped = apply_finish(&mut game, &mut token, 7, Some(9), 1);
        assert!(stopped.stopped, "主动结束分类保留");
        assert!(!stopped.is_crash());

        let mut game = None;
        let mut token = None;
        let repeated = apply_finish(&mut game, &mut token, 7, Some(9), 0);
        assert!(!repeated.stopped, "重复退出通知不再结算");
    }

    fn count_arg(args: &[String], needle: &str) -> usize {
        args.iter().filter(|arg| arg.as_str() == needle).count()
    }

    #[test]
    fn direct_quickplay_args_require_unique_substituted_value() {
        let addr = crate::mc::install::servers::parse_address("Play.Example.COM:25570").unwrap();
        let canonical = addr.canonical();
        let mut game = vec![
            "--username".into(),
            "player".into(),
            "--quickPlayMultiplayer".into(),
            canonical.clone(),
        ];
        apply_direct_game_args(&mut game, DirectMode::QuickPlay, &addr).unwrap();
        assert_eq!(count_arg(&game, "--quickPlayMultiplayer"), 1);
        let idx = game
            .iter()
            .position(|arg| arg == "--quickPlayMultiplayer")
            .unwrap();
        assert_eq!(game[idx + 1], canonical);
        assert!(!game.iter().any(|arg| arg.contains("${quickPlayMultiplayer}")));

        // 元数据展开但占位符未替换：拒绝，不能把占位符传给游戏。
        let mut unresolved = vec![
            "--quickPlayMultiplayer".into(),
            "${quickPlayMultiplayer}".into(),
        ];
        assert!(
            apply_direct_game_args(&mut unresolved, DirectMode::QuickPlay, &addr).is_err()
        );

        // 重复参数或等号形式：拒绝。
        let mut duplicate = vec![
            "--quickPlayMultiplayer".into(),
            canonical.clone(),
            "--quickPlayMultiplayer".into(),
            canonical.clone(),
        ];
        assert!(apply_direct_game_args(&mut duplicate, DirectMode::QuickPlay, &addr).is_err());

        let mut equals = vec![format!("--quickPlayMultiplayer={canonical}")];
        assert!(apply_direct_game_args(&mut equals, DirectMode::QuickPlay, &addr).is_err());

        let mut missing_value = vec!["--quickPlayMultiplayer".into()];
        assert!(
            apply_direct_game_args(&mut missing_value, DirectMode::QuickPlay, &addr).is_err()
        );

        let mut missing_flag = vec!["--username".into(), "player".into()];
        assert!(apply_direct_game_args(&mut missing_flag, DirectMode::QuickPlay, &addr).is_err());
    }

    #[test]
    fn direct_legacy_args_are_unique_and_independent() {
        let addr = crate::mc::install::servers::parse_address("Play.Example.COM:25570").unwrap();

        // 元数据已有占位符替换后的 --server/--port：保留其它参数但不重复。
        let mut existing = vec![
            "--username".into(),
            "player".into(),
            "--server".into(),
            "play.example.com".into(),
            "--port".into(),
            "25570".into(),
            "--gameDir".into(),
            "game".into(),
        ];
        apply_direct_game_args(&mut existing, DirectMode::Legacy, &addr).unwrap();
        assert_eq!(count_arg(&existing, "--username"), 1);
        assert_eq!(count_arg(&existing, "--server"), 1);
        assert_eq!(count_arg(&existing, "--port"), 1);
        let s = existing.iter().position(|arg| arg == "--server").unwrap();
        assert_eq!(existing[s + 1].as_str(), "play.example.com");
        let p = existing.iter().position(|arg| arg == "--port").unwrap();
        assert_eq!(existing[p + 1].as_str(), "25570");

        // 元数据没有直连参数：以独立参数追加一次。
        let mut fresh = vec!["--username".into(), "player".into()];
        apply_direct_game_args(&mut fresh, DirectMode::Legacy, &addr).unwrap();
        assert_eq!(count_arg(&fresh, "--server"), 1);
        assert_eq!(count_arg(&fresh, "--port"), 1);
        assert_eq!(
            fresh[fresh.len() - 4..].to_vec(),
            vec![
                "--server".to_string(),
                "play.example.com".to_string(),
                "--port".to_string(),
                "25570".to_string()
            ]
        );

        // 重复或等号形式会被规范成唯一一对。
        let mut messy = vec![
            "--server".into(),
            "old.example.com".into(),
            "--server=old2.example.com".into(),
            "--port".into(),
            "1".into(),
            "--port=2".into(),
            "--username".into(),
            "player".into(),
        ];
        apply_direct_game_args(&mut messy, DirectMode::Legacy, &addr).unwrap();
        assert_eq!(count_arg(&messy, "--server"), 1);
        assert_eq!(count_arg(&messy, "--port"), 1);
        assert_eq!(count_arg(&messy, "--username"), 1);
        assert!(!messy.iter().any(|arg| arg.starts_with("--server=")));
        assert!(!messy.iter().any(|arg| arg.starts_with("--port=")));

        // 不完整的元数据参数与未解析占位符：拒绝。
        let mut broken = vec!["--server".into()];
        assert!(apply_direct_game_args(&mut broken, DirectMode::Legacy, &addr).is_err());
        let mut broken_port = vec!["--port".into(), "--username".into()];
        assert!(apply_direct_game_args(&mut broken_port, DirectMode::Legacy, &addr).is_err());
        let mut unresolved = vec!["--gameDir".into(), "${server}".into()];
        assert!(apply_direct_game_args(&mut unresolved, DirectMode::Legacy, &addr).is_err());

        // IPv6 旧版参数使用不带方括号的主机文本，独立传递。
        let v6 = crate::mc::install::servers::parse_address("[::1]").unwrap();
        let mut v6_args = Vec::new();
        apply_direct_game_args(&mut v6_args, DirectMode::Legacy, &v6).unwrap();
        assert_eq!(
            v6_args,
            vec![
                "--server".to_string(),
                "::1".to_string(),
                "--port".to_string(),
                "25565".to_string()
            ]
        );
    }

    struct DirectFinalFixture {
        base: PathBuf,
        root: PathBuf,
    }

    impl DirectFinalFixture {
        fn new(tag: &str) -> Self {
            let base = crate::util::temp_test_dir(&format!("launch-direct-{tag}"));
            let root = base.join("game");
            std::fs::create_dir_all(root.join("versions")).unwrap();
            Self { base, root }
        }

        fn write_version(&self, id: &str, quickplay: bool) {
            let dir = self.root.join("versions").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let value = if quickplay {
                serde_json::json!({
                    "id": id,
                    "type": "release",
                    "mainClass": "net.minecraft.client.main.Main",
                    "assets": "5",
                    "arguments": {
                        "game": [
                            "--username", "${auth_player_name}",
                            "--version", "${version_name}",
                            {
                                "rules": [{"action": "allow", "features": {"is_quick_play_multiplayer": true}}],
                                "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]
                            }
                        ],
                        "jvm": []
                    }
                })
            } else {
                serde_json::json!({
                    "id": id,
                    "type": "release",
                    "mainClass": "net.minecraft.client.main.Main",
                    "assets": "1.19",
                    "arguments": {
                        "game": [
                            "--username", "${auth_player_name}",
                            "--version", "${version_name}"
                        ],
                        "jvm": []
                    }
                })
            };
            std::fs::write(
                dir.join(format!("{id}.json")),
                serde_json::to_vec_pretty(&value).unwrap(),
            )
            .unwrap();
        }
    }

    impl Drop for DirectFinalFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn final_direct_verification_before_spawn_scopes_and_inputs() {
        let fx = DirectFinalFixture::new("final");
        fx.write_version("1.20.4", true);
        let addr =
            crate::mc::install::servers::parse_address("play.example.com:25570").unwrap();
        let proof = crate::mc::install::servers::resolve_support(&fx.root, "1.20.4").unwrap();
        assert_eq!(proof.mode(), DirectMode::QuickPlay);

        // 普通启动：无直连输入，不触发根目录或元数据复核。
        assert_eq!(
            check_direct_before_spawn(&fx.root, "1.20.4", None, None, None, false).unwrap(),
            None
        );

        // 直连启动：根匹配、模式一致、元数据未变时保持证明模式。
        assert_eq!(
            check_direct_before_spawn(
                &fx.root,
                "1.20.4",
                Some(&addr),
                Some(&proof),
                Some(DirectMode::QuickPlay),
                true,
            )
            .unwrap(),
            Some(DirectMode::QuickPlay)
        );

        // 当前生效根目录已切换。
        let err = check_direct_before_spawn(
            &fx.root,
            "1.20.4",
            Some(&addr),
            Some(&proof),
            Some(DirectMode::QuickPlay),
            false,
        )
        .unwrap_err();
        assert!(err.contains("游戏目录已切换"), "{err}");

        // 已生成参数的模式与当前证明模式不一致。
        let err = check_direct_before_spawn(
            &fx.root,
            "1.20.4",
            Some(&addr),
            Some(&proof),
            Some(DirectMode::Legacy),
            true,
        )
        .unwrap_err();
        assert!(err.contains("模式不一致"), "{err}");

        // 直连输入/证明/模式缺失或不一致。
        assert!(check_direct_before_spawn(
            &fx.root,
            "1.20.4",
            Some(&addr),
            None,
            Some(DirectMode::QuickPlay),
            true,
        )
        .is_err());
        assert!(check_direct_before_spawn(
            &fx.root,
            "1.20.4",
            None,
            Some(&proof),
            None,
            true,
        )
        .is_err());
        assert!(check_direct_before_spawn(
            &fx.root,
            "1.20.4",
            None,
            None,
            Some(DirectMode::QuickPlay),
            false,
        )
        .is_err());

        // 生成参数后版本元数据被替换：最终复核必须失败。
        fx.write_version("1.20.4", false);
        let err = check_direct_before_spawn(
            &fx.root,
            "1.20.4",
            Some(&addr),
            Some(&proof),
            Some(DirectMode::QuickPlay),
            true,
        )
        .unwrap_err();
        assert!(err.contains("最终复核失败"), "{err}");
    }

    struct ShortcutFinalFixture {
        base: PathBuf,
        root: PathBuf,
        settings: Settings,
        version: String,
    }

    impl ShortcutFinalFixture {
        fn new(tag: &str) -> Self {
            let base = crate::util::temp_test_dir(&format!("launch-shortcut-{tag}"));
            let root = base.join("game 根目录");
            let version = "实例 A".to_string();
            let dir = root.join("versions").join(&version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{version}.json")), br#"{"id":"x"}"#).unwrap();
            let mut settings = Settings::default();
            settings.game_roots = vec![crate::settings::GameRoot {
                id: "r1".into(),
                name: "根".into(),
                path: root.to_string_lossy().to_string(),
            }];
            settings.active_root = "r1".into();
            Self {
                base,
                root,
                settings,
                version,
            }
        }

        fn rename_instance(&self, from: &str, to: &str) {
            let versions = self.root.join("versions");
            std::fs::rename(versions.join(from), versions.join(to)).unwrap();
            let dir = versions.join(to);
            std::fs::rename(
                dir.join(format!("{from}.json")),
                dir.join(format!("{to}.json")),
            )
            .unwrap();
        }
    }

    impl Drop for ShortcutFinalFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn launch_rejects_simultaneous_direct_and_shortcut_sources() {
        assert!(check_launch_modes(true, true).is_err());
        assert!(check_launch_modes(true, false).is_ok());
        assert!(check_launch_modes(false, true).is_ok());
        assert!(check_launch_modes(false, false).is_ok());
    }

    #[test]
    fn shortcut_target_is_reverified_at_entry_and_immediately_before_spawn() {
        let fx = ShortcutFinalFixture::new("final");
        let target =
            install::shortcut::ShortcutTarget::capture(&fx.settings, &fx.root, &fx.version)
                .unwrap();

        // 普通启动没有快捷方式目标时不受新增复核影响。
        check_shortcut_before_spawn(&fx.settings, &fx.root, &fx.version, None, false).unwrap();
        check_shortcut_before_spawn(&fx.settings, &fx.root, &fx.version, Some(&target), true)
            .unwrap();

        // 当前生效根目录已切换 / 实例名不匹配 / 配置中的当前根不是目标根。
        assert!(check_shortcut_before_spawn(
            &fx.settings,
            &fx.root,
            &fx.version,
            Some(&target),
            false
        )
        .is_err());
        assert!(check_shortcut_before_spawn(
            &fx.settings,
            &fx.root,
            "另一个实例",
            Some(&target),
            true
        )
        .is_err());
        let mut inactive = fx.settings.clone();
        inactive.active_root = "r2".into();
        assert!(check_shortcut_before_spawn(
            &inactive,
            &fx.root,
            &fx.version,
            Some(&target),
            true
        )
        .is_err());

        // 入口复核通过后实例被改名：spawn 前复核必须失败；解析后的新名称可通过。
        fx.rename_instance(&fx.version, "改名 实例");
        assert!(check_shortcut_before_spawn(
            &fx.settings,
            &fx.root,
            &fx.version,
            Some(&target),
            true
        )
        .is_err());
        check_shortcut_before_spawn(&fx.settings, &fx.root, "改名 实例", Some(&target), true)
            .unwrap();

        // 目录被同名替换后最终复核必须失败。
        let replaced = fx.root.join("versions").join("改名 实例");
        std::fs::remove_dir_all(&replaced).unwrap();
        std::fs::create_dir_all(&replaced).unwrap();
        std::fs::write(replaced.join("改名 实例.json"), b"{}").unwrap();
        assert!(check_shortcut_before_spawn(
            &fx.settings,
            &fx.root,
            "改名 实例",
            Some(&target),
            true
        )
        .is_err());
    }
}

