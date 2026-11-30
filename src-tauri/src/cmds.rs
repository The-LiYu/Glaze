use serde::Serialize;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::auth;
use crate::java::{self, JavaInfo};
use crate::mc::{install, launch};
use crate::net::{Mirror, Progress};
use crate::paths;
use crate::settings::{Account, Settings};

pub struct AppState {
    pub settings: Mutex<Settings>,
    pub install: Mutex<Option<Progress>>,
}

impl AppState {
    pub fn snapshot(&self) -> Settings {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

#[derive(Serialize)]
pub struct Bootstrap {
    pub settings: Settings,
    pub versions: Vec<install::InstalledVersion>,
    pub java: Vec<JavaInfo>,
    pub root: String,
    pub game_dir: String,
    pub app_version: String,
}

#[derive(Serialize, Clone)]
pub struct VersionLite {
    pub id: String,
    pub kind: String,
    pub release_time: String,
    pub installed: bool,
}

#[tauri::command]
pub fn bootstrap(state: State<'_, AppState>) -> Bootstrap {
    let s = state.snapshot();
    let java_list = java::detect(&s.java_path);
    Bootstrap {
        settings: s,
        versions: install::scan_installed(),
        java: java_list,
        root: paths::root().to_string_lossy().to_string(),
        game_dir: paths::game_dir().to_string_lossy().to_string(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

#[tauri::command]
pub fn update_settings(state: State<'_, AppState>, patch: serde_json::Value) -> Result<Settings, String> {
    let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
    let mut cur = serde_json::to_value(&*guard).map_err(|e| e.to_string())?;
    if let (Some(target), Some(incoming)) = (cur.as_object_mut(), patch.as_object()) {
        for (k, v) in incoming {
            target.insert(k.clone(), v.clone());
        }
    }
    let mut next: Settings = serde_json::from_value(cur).map_err(|e| format!("设置格式错误：{e}"))?;
    next.config_path = guard.config_path.clone();
    next.save()?;
    *guard = next.clone();
    Ok(next)
}

#[tauri::command]
pub fn list_versions() -> Vec<install::InstalledVersion> {
    install::scan_installed()
}

#[tauri::command]
pub async fn fetch_versions(state: State<'_, AppState>, include_snapshots: bool) -> Result<Vec<VersionLite>, String> {
    let s = state.snapshot();
    let mirror = Mirror::from_settings(&s);
    let manifest = install::fetch_manifest(&mirror, false).await?;
    let installed: Vec<String> = install::scan_installed().into_iter().map(|v| v.id).collect();
    Ok(manifest
        .versions
        .into_iter()
        .filter(|v| include_snapshots || v.kind == "release")
        .map(|v| VersionLite {
            installed: installed.contains(&v.id),
            id: v.id,
            kind: v.kind,
            release_time: v.release_time,
        })
        .collect())
}

#[tauri::command]
pub async fn refresh_manifest(state: State<'_, AppState>) -> Result<usize, String> {
    let s = state.snapshot();
    let mirror = Mirror::from_settings(&s);
    let m = install::fetch_manifest(&mirror, true).await?;
    Ok(m.versions.len())
}

#[tauri::command]
pub async fn install_version(app: AppHandle, state: State<'_, AppState>, id: String) -> Result<(), String> {
    let settings = state.snapshot();
    let prog = Progress::new("准备中");
    {
        let mut slot = state.install.lock().map_err(|e| e.to_string())?;
        *slot = Some(prog.clone());
    }
    let result = install::install(Some(&app), &settings, &id, &prog).await;
    if let Ok(mut slot) = state.install.lock() {
        *slot = None;
    }
    let _ = app.emit("install-done", serde_json::json!({ "id": id, "ok": result.is_ok(), "error": result.clone().err() }));
    result
}

#[tauri::command]
pub fn cancel_install(state: State<'_, AppState>) -> Result<(), String> {
    if let Ok(slot) = state.install.lock() {
        if let Some(p) = slot.as_ref() {
            p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn delete_version(id: String) -> Result<(), String> {
    install::delete_version(&id)
}

#[tauri::command]
pub fn version_detail(id: String) -> Result<install::VersionDetail, String> {
    install::detail(&id)
}

#[tauri::command]
pub fn detect_java(state: State<'_, AppState>) -> Vec<JavaInfo> {
    java::detect(&state.snapshot().java_path)
}

#[derive(Serialize, Clone)]
pub struct LoginEvent {
    pub status: String,
    pub message: String,
    pub account: Option<Account>,
}

#[tauri::command]
pub async fn ms_login_start(app: AppHandle, state: State<'_, AppState>) -> Result<auth::DeviceCode, String> {
    let client_id = state.snapshot().ms_client_id;
    if client_id.trim().is_empty() {
        return Err("请先在「设置 → 正版登录」里填写 Azure client_id".into());
    }
    let code = auth::start_device_code(&client_id).await?;
    let device_code = code.device_code.clone();
    let interval = code.interval;
    let expires = code.expires_in;
    let app2 = app.clone();
    tokio::spawn(async move {
        let done = async {
            let (ms, rt, exp) = auth::poll_device_token(&client_id, &device_code, interval, expires).await?;
            let profile = auth::login_with_ms(&ms, &rt, exp).await?;
            Ok::<auth::MsProfile, String>(profile)
        };
        match done.await {
            Ok(profile) => {
                let account = Account {
                    kind: "microsoft".into(),
                    name: profile.name.clone(),
                    uuid: profile.uuid.clone(),
                    access_token: profile.access_token.clone(),
                    refresh_token: profile.refresh_token.clone(),
                    expires_at: profile.expires_at,
                    xuid: profile.xuid.clone(),
                };
                if let Some(st) = app2.try_state::<AppState>() {
                    if let Ok(mut s) = st.settings.lock() {
                        if let Some(pos) = s.accounts.iter().position(|a| a.uuid == account.uuid) {
                            s.accounts[pos] = account.clone();
                            s.selected_account = pos as i64;
                        } else {
                            s.accounts.push(account.clone());
                            s.selected_account = (s.accounts.len() - 1) as i64;
                        }
                        let _ = s.save();
                    }
                }
                let _ = app2.emit(
                    "ms-login",
                    LoginEvent {
                        status: "success".into(),
                        message: format!("已登录：{}", profile.name),
                        account: Some(account),
                    },
                );
            }
            Err(e) => {
                let _ = app2.emit(
                    "ms-login",
                    LoginEvent { status: "error".into(), message: e, account: None },
                );
            }
        }
    });
    Ok(code)
}

#[tauri::command]
pub fn add_offline_account(state: State<'_, AppState>, name: String) -> Result<Settings, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("用户名不能为空".into());
    }
    if name.len() > 16 {
        return Err("用户名最长 16 个字符".into());
    }
    let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
    let account = Account::offline(name);
    if let Some(pos) = guard.accounts.iter().position(|a| a.kind == "offline" && a.name == account.name) {
        guard.selected_account = pos as i64;
    } else {
        guard.accounts.push(account);
        guard.selected_account = (guard.accounts.len() - 1) as i64;
    }
    guard.save()?;
    Ok(guard.clone())
}

#[tauri::command]
pub fn select_account(state: State<'_, AppState>, index: i64) -> Result<Settings, String> {
    let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
    if index < 0 || index as usize >= guard.accounts.len() {
        return Err("账号不存在".into());
    }
    guard.selected_account = index;
    guard.save()?;
    Ok(guard.clone())
}

#[tauri::command]
pub fn remove_account(state: State<'_, AppState>, index: i64) -> Result<Settings, String> {
    let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
    if index < 0 || index as usize >= guard.accounts.len() {
        return Err("账号不存在".into());
    }
    guard.accounts.remove(index as usize);
    if guard.selected_account as usize >= guard.accounts.len() {
        guard.selected_account = guard.accounts.len() as i64 - 1;
    }
    guard.save()?;
    Ok(guard.clone())
}

async fn ensure_fresh_account(app: &AppHandle, state: &AppState, mut account: Account) -> Result<Account, String> {
    if account.kind != "microsoft" {
        return Ok(account);
    }
    if account.expires_at > auth::now_secs() + 120 {
        return Ok(account);
    }
    let client_id = state.snapshot().ms_client_id;
    let _ = app.emit("launch-status", "正在刷新登录令牌…");
    let (ms, rt, exp) = auth::refresh_ms(&client_id, &account.refresh_token).await?;
    let profile = auth::login_with_ms(&ms, &rt, exp).await?;
    account.access_token = profile.access_token;
    account.refresh_token = profile.refresh_token;
    account.expires_at = profile.expires_at;
    account.name = profile.name;
    account.xuid = profile.xuid;
    account.uuid = profile.uuid.clone();
    if let Ok(mut s) = state.settings.lock() {
        if let Some(pos) = s.accounts.iter().position(|a| a.uuid == profile.uuid) {
            s.accounts[pos] = account.clone();
            let _ = s.save();
        }
    }
    Ok(account)
}

#[tauri::command]
pub async fn launch_game(app: AppHandle, state: State<'_, AppState>, version: String) -> Result<launch::LaunchResult, String> {
    let settings = state.snapshot();
    let account = settings.current_account().cloned().ok_or("请先登录一个账号")?;
    let account = ensure_fresh_account(&app, state.inner(), account).await?;
    let mut result = launch::launch(Some(app.clone()), &settings, &account, &version).await?;
    result.command = result.command.chars().take(400).collect();

    if let Ok(mut s) = state.settings.lock() {
        s.last_version = version.clone();
        let _ = s.save();
    }
    if settings.close_on_launch {
        let _ = app.emit("close-request", ());
    }
    Ok(result)
}

#[tauri::command]
pub fn open_path(state: State<'_, AppState>, kind: String, version: Option<String>) -> Result<(), String> {
    let s = state.snapshot();

    // 配置文件是文件不是目录：不存在就先落盘，再用 /select 定位
    if kind == "config" {
        let cfg = paths::config_path();
        if !cfg.is_file() {
            s.save()?;
        }
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", cfg.display()))
            .spawn()
            .map_err(|e| format!("打开配置文件失败：{e}"))?;
        return Ok(());
    }

    let target = match kind.as_str() {
        "game" => paths::game_dir(),
        "logs" => paths::logs_dir(),
        "root" => paths::root(),
        "version" => {
            let v = version.unwrap_or_else(|| s.last_version.clone());
            paths::instance_dir(&v, s.version_isolation)
        }
        other => return Err(format!("未知目录：{other}")),
    };
    if !target.exists() {
        let _ = std::fs::create_dir_all(&target);
    }
    std::process::Command::new("explorer")
        .arg(target.to_string_lossy().to_string())
        .spawn()
        .map_err(|e| format!("打开目录失败：{e}"))?;
    Ok(())
}

#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("只允许打开 http(s) 链接".into());
    }
    std::process::Command::new("cmd")
        .args(["/c", "start", "", &url])
        .spawn()
        .map_err(|e| format!("打开链接失败：{e}"))?;
    Ok(())
}

#[tauri::command]
pub fn read_log(lines: usize) -> String {
    let path = paths::logs_dir().join("latest-command.txt");
    let alt = paths::game_dir().join("logs").join("launcher-output.log");
    let mut out = String::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        out.push_str(&text);
    }
    if let Ok(text) = std::fs::read_to_string(&alt) {
        let tail: Vec<&str> = text.lines().rev().take(lines).collect();
        out.push_str("\n--- 游戏输出（末尾）---\n");
        for line in tail.into_iter().rev() {
            out.push_str(line);
            out.push('\n');
        }
    }
    if out.is_empty() {
        out.push_str("暂无日志");
    }
    out
}


