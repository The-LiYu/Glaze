use serde::Serialize;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::auth;
use crate::java::{self, JavaInfo};
use crate::mc::{install, launch, loader, modpack};
use crate::net::{Mirror, Progress};
use crate::paths;
use crate::instance;
use crate::settings;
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
    pub cache_dir: String,
    pub default_cache_dir: String,
    pub total_ram_mb: u64,
    pub auto_memory_mb: u32,
    pub app_version: String,
    pub game: Option<launch::GameRunInfo>,
    pub roots: Vec<RootView>,
    pub active_root: String,
}

fn root_views(s: &Settings) -> Vec<RootView> {
    s.game_roots
        .iter()
        .map(|r| {
            let count = std::fs::read_dir(std::path::Path::new(&r.path).join("versions"))
                .map(|it| {
                    it.flatten()
                        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                        .filter(|e| {
                            let n = e.file_name().to_string_lossy().to_string();
                            e.path().join(format!("{n}.json")).is_file()
                        })
                        .count()
                })
                .unwrap_or(0);
            RootView { id: r.id.clone(), name: r.name.clone(), path: r.path.clone(), count }
        })
        .collect()
}

/// 汇总一次状态快照（bootstrap / 切换目录共用）
fn snapshot_bootstrap(state: &AppState) -> Bootstrap {
    let s = state.snapshot();
    let java_list = java::detect(&s.java_path);
    let settings = s.clone();
    Bootstrap {
        settings: s,
        versions: install::scan_installed(),
        java: java_list,
        root: paths::root().to_string_lossy().to_string(),
        game_dir: paths::game_dir().to_string_lossy().to_string(),
        cache_dir: paths::cache_dir().to_string_lossy().to_string(),
        default_cache_dir: paths::default_cache_dir().to_string_lossy().to_string(),
        total_ram_mb: java::total_ram_mb(),
        auto_memory_mb: java::auto_memory_mb(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        game: launch::game_info(),
        roots: root_views(&settings),
        active_root: settings.active_root.clone(),
    }
}

/// 目录视图：给主页树形列表用，附带版本数量
#[derive(Serialize, Clone)]
pub struct RootView {
    pub id: String,
    pub name: String,
    pub path: String,
    pub count: usize,
}

#[derive(Serialize, Clone)]
pub struct VersionLite {
    pub id: String,
    pub kind: String,
    /// release | snapshot | april_fools | old
    pub category: String,
    pub release_time: String,
    pub base_id: String,
}

#[tauri::command]
pub fn bootstrap(state: State<'_, AppState>) -> Bootstrap {
    snapshot_bootstrap(state.inner())
}

#[tauri::command]
pub fn add_game_root(state: State<'_, AppState>, path: String, name: String) -> Result<Vec<settings::GameRoot>, String> {
    let raw = path.trim().to_string();
    if raw.is_empty() {
        return Err("目录不能为空".into());
    }
    let p = std::path::PathBuf::from(&raw);
    if !p.is_dir() {
        return Err("这个目录不存在".into());
    }
    let mut s = state.settings.lock().map_err(|e| e.to_string())?;
    if s.game_roots.iter().any(|r| r.path.eq_ignore_ascii_case(&raw)) {
        return Err("这个目录已经添加过了".into());
    }
    let id = format!(
        "r{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let name = if name.trim().is_empty() {
        p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "游戏目录".into())
    } else {
        name.trim().to_string()
    };
    s.game_roots.push(settings::GameRoot { id, name, path: raw });
    s.save()?;
    Ok(s.game_roots.clone())
}

#[tauri::command]
pub fn rename_game_root(state: State<'_, AppState>, id: String, name: String) -> Result<Vec<settings::GameRoot>, String> {
    let mut s = state.settings.lock().map_err(|e| e.to_string())?;
    let Some(root) = s.game_roots.iter_mut().find(|r| r.id == id) else {
        return Err("目录不存在".into());
    };
    let name = name.trim();
    if name.is_empty() {
        return Err("名字不能为空".into());
    }
    root.name = name.to_string();
    s.save()?;
    Ok(s.game_roots.clone())
}

/// 安装任务进行中时，游戏根的全局路径不能动，否则产物会串到另一个目录
fn reject_if_installing(state: &State<'_, AppState>) -> Result<(), String> {
    let busy = state.install.lock().map(|g| g.is_some()).unwrap_or(false);
    if busy {
        return Err("正在安装，等这次安装结束再改游戏目录".into());
    }
    Ok(())
}

#[tauri::command]
pub fn remove_game_root(state: State<'_, AppState>, id: String) -> Result<Vec<settings::GameRoot>, String> {
    reject_if_installing(&state)?;
    let mut s = state.settings.lock().map_err(|e| e.to_string())?;
    if s.game_roots.len() <= 1 {
        return Err("至少要保留一个游戏目录".into());
    }
    s.game_roots.retain(|r| r.id != id);
    if s.active_root == id {
        s.active_root = s.game_roots[0].id.clone();
        let path = s.active_root_path();
        paths::set_game_root(&path.to_string_lossy());
        let _ = paths::ensure_dirs();
    }
    s.save()?;
    Ok(s.game_roots.clone())
}

#[tauri::command]
pub fn switch_game_root(state: State<'_, AppState>, id: String) -> Result<Bootstrap, String> {
    reject_if_installing(&state)?;
    {
        let mut s = state.settings.lock().map_err(|e| e.to_string())?;
        let path = s
            .root_by_id(&id)
            .map(|r| r.path.clone())
            .ok_or("目录不存在")?;
        s.active_root = id;
        s.save()?;
        paths::set_game_root(&path);
        let _ = paths::ensure_dirs();
    }
    Ok(snapshot_bootstrap(state.inner()))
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
    paths::set_cache_dir(&next.cache_dir);
    let _ = paths::ensure_dirs();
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
    let _ = include_snapshots;
    Ok(manifest
        .versions
        .into_iter()
        .map(|v| VersionLite {
            category: install::category(&v.id, &v.kind, &v.release_time).to_string(),
            base_id: v.id.clone(),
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
pub async fn install_version(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    name: Option<String>,
) -> Result<String, String> {
    let target = name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| id.clone());
    install::validate_name(&target)?;
    let settings = state.snapshot();
    let prog = Progress::new("准备中");
    {
        let mut slot = state.install.lock().map_err(|e| e.to_string())?;
        *slot = Some(prog.clone());
    }
    let result = install::install(Some(&app), &settings, &id, &target, &prog).await;
    if let Ok(mut slot) = state.install.lock() {
        *slot = None;
    }
    let _ = app.emit(
        "install-done",
        serde_json::json!({ "id": id, "name": target, "ok": result.is_ok(), "error": result.as_ref().err() }),
    );
    result.map(|_| target)
}

/// 重补全 / 修复一个已安装版本（缺什么补什么）
#[tauri::command]
pub async fn repair_version(app: AppHandle, state: State<'_, AppState>, name: String) -> Result<String, String> {
    let target = name.trim().to_string();
    if !paths::versions_dir().join(&target).join(format!("{target}.json")).exists() {
        return Err(format!("找不到版本 {target}"));
    }
    let settings = state.snapshot();
    let prog = Progress::new("准备补全");
    {
        let mut slot = state.install.lock().map_err(|e| e.to_string())?;
        *slot = Some(prog.clone());
    }
    let result = install::install(Some(&app), &settings, &target, &target, &prog).await;
    if let Ok(mut slot) = state.install.lock() {
        *slot = None;
    }
    let _ = app.emit(
        "install-done",
        serde_json::json!({ "id": target, "name": target, "ok": result.is_ok(), "error": result.as_ref().err() }),
    );
    result.map(|_| target)
}

/// 选一个 .mrpack / .zip（原生文件选择器）
#[tauri::command]
pub async fn pick_modpack() -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .add_filter("Modrinth 整合包", &["mrpack"])
            .add_filter("压缩包", &["zip"])
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

/// 导入一个 .mrpack：自动装原版 + 加载器 + 包内文件
#[tauri::command]
pub async fn import_modpack(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    name: Option<String>,
) -> Result<modpack::PackReport, String> {
    let p = std::path::PathBuf::from(path.trim());
    if !p.is_file() {
        return Err(format!("文件不存在：{}", p.display()));
    }
    let settings = state.snapshot();
    let prog = Progress::new("准备导入");
    {
        let mut slot = state.install.lock().map_err(|e| e.to_string())?;
        *slot = Some(prog.clone());
    }
    let hint = name.unwrap_or_default();
    let result = modpack::import(&app, &settings, &p, &hint, &prog).await;
    if let Ok(mut slot) = state.install.lock() {
        *slot = None;
    }
    let done_name = result.as_ref().map(|r| r.name.clone()).unwrap_or_default();
    let _ = app.emit(
        "install-done",
        serde_json::json!({
            "id": "",
            "name": done_name,
            "ok": result.is_ok(),
            "error": result.as_ref().err(),
            "modpack": true,
        }),
    );
    result
}

/// 某个原版可用的加载器版本（Forge / Fabric / Quilt，新的在前）
#[tauri::command]
pub async fn loader_versions(state: State<'_, AppState>, kind: String, mc: String) -> Result<Vec<String>, String> {
    let k = loader::Kind::parse(&kind).ok_or_else(|| format!("不认识的加载器：{kind}"))?;
    let mirror = Mirror::from_settings(&state.snapshot());
    loader::versions(&mirror, k, &mc).await
}

/// 装一个加载器实例（会自动先确保原版就位）
#[tauri::command]
pub async fn install_loader(
    app: AppHandle,
    state: State<'_, AppState>,
    kind: String,
    mc: String,
    ver: String,
    name: String,
) -> Result<loader::LoaderReport, String> {
    let k = loader::Kind::parse(&kind).ok_or_else(|| format!("不认识的加载器：{kind}"))?;
    let target = name.trim().to_string();
    install::validate_name(&target)?;
    let settings = state.snapshot();
    let prog = Progress::new("准备中");
    {
        let mut slot = state.install.lock().map_err(|e| e.to_string())?;
        *slot = Some(prog.clone());
    }
    // 加载器这一段大半是 installer 自己在跑，没有下载计数，靠 label 让界面知道还在动
    let stop = prog.spawn_reporter(Some(app.clone()), "install-progress");
    let result = loader::install(Some(&app), &settings, k, &mc, &ver, &target, &prog).await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut slot) = state.install.lock() {
        *slot = None;
    }
    let _ = app.emit(
        "install-done",
        serde_json::json!({
            "id": mc,
            "name": target,
            "ok": result.is_ok(),
            "error": result.as_ref().err(),
        }),
    );
    result
}

#[tauri::command]
pub fn rename_version(state: State<'_, AppState>, name: String, new_name: String) -> Result<String, String> {    let new_name = new_name.trim().to_string();
    install::rename_version(&name, &new_name)?;
    if let Ok(mut s) = state.settings.lock() {
        if s.last_version == name {
            s.last_version = new_name.clone();
            let _ = s.save();
        }
    }
    Ok(new_name)
}

/// 选目录（原生文件夹选择器）
#[tauri::command]
pub async fn pick_folder(initial: Option<String>) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new();
        if let Some(p) = initial {
            if !p.trim().is_empty() && std::path::Path::new(&p).exists() {
                dialog = dialog.set_directory(p);
            }
        }
        dialog.pick_folder().map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
pub fn open_folder(path: String) -> Result<(), String> {
    let p = std::path::PathBuf::from(path.trim());
    if !p.is_dir() {
        return Err("目录不存在".into());
    }
    std::process::Command::new("explorer")
        .arg(&p)
        .spawn()
        .map_err(|e| format!("打开目录失败：{e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn stop_game() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(launch::stop_game)
        .await
        .map_err(|e| e.to_string())?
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
pub fn set_version_note(id: String, note: String) -> Result<(), String> {
    install::set_note(&id, &note)
}

#[tauri::command]
pub fn get_instance_settings(id: String) -> instance::InstanceSettings {
    instance::load(&id)
}

#[tauri::command]
pub fn save_instance_settings(id: String, settings: instance::InstanceSettings) -> Result<(), String> {
    instance::save(&id, &settings)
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
    let client_id = auth::resolve_client_id(&state.snapshot().ms_client_id);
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
                    skin_path: String::new(),
                    skin_url: profile.skin_url.clone(),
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

/* ---------------- 皮肤 ---------------- */

#[derive(Serialize)]
pub struct SkinState {
    pub kind: String,
    pub name: String,
    /// 正版：服务端皮肤图 URL；离线为空
    pub skin_url: String,
    /// CLASSIC / SLIM
    pub variant: String,
    /// 披风图 URL（正版才有）
    pub capes: Vec<String>,
    /// 离线本地皮肤图的 data URL（正版为空）
    pub local_image: String,
    /// 离线本地皮肤的文件路径（给界面显示用）
    pub local_path: String,
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len() / 3 * 4 + 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

fn account_at(state: &AppState, index: i64) -> Result<Account, String> {
    let s = state.settings.lock().map_err(|e| e.to_string())?;
    if index < 0 || index as usize >= s.accounts.len() {
        return Err("账号不存在".into());
    }
    Ok(s.accounts[index as usize].clone())
}

/// 只认 64×64 / 64×32 的 PNG——Mojang 的接口也只吃这个
fn read_skin_png(path: &str) -> Result<Vec<u8>, String> {
    let data = std::fs::read(path).map_err(|e| format!("读不到这张图：{e}"))?;
    if data.len() > 1024 * 1024 {
        return Err("图片太大了，皮肤 PNG 一般只有几 KB".into());
    }
    if data.len() < 24 || &data[0..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("这不是 PNG 文件".into());
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    if !((w == 64 && h == 64) || (w == 64 && h == 32)) {
        return Err(format!("皮肤图应该是 64×64 或 64×32，这张是 {w}×{h}"));
    }
    Ok(data)
}

fn local_image(path: &str) -> String {
    if path.trim().is_empty() {
        return String::new();
    }
    match std::fs::read(path) {
        Ok(data) if data.len() <= 4 * 1024 * 1024 => format!("data:image/png;base64,{}", b64(&data)),
        _ => String::new(),
    }
}

/// 每个账号的皮肤图（画头像用）：离线给本地图的 data URL，正版给服务端图地址
#[tauri::command]
pub fn account_heads(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let s = state.settings.lock().map_err(|e| e.to_string())?;
    Ok(s.accounts
        .iter()
        .map(|a| {
            if a.kind == "microsoft" {
                a.skin_url.clone()
            } else {
                local_image(&a.skin_path)
            }
        })
        .collect())
}

async fn read_skin_state(app: &AppHandle, state: &AppState, index: i64) -> Result<SkinState, String> {
    let account = account_at(state, index)?;
    if account.kind != "microsoft" {
        return Ok(SkinState {
            kind: "offline".into(),
            name: account.name.clone(),
            skin_url: String::new(),
            variant: "CLASSIC".into(),
            capes: Vec::new(),
            local_image: local_image(&account.skin_path),
            local_path: account.skin_path.clone(),
        });
    }
    let account = ensure_fresh_account(app, state, account).await?;
    let p = auth::fetch_profile(&account.access_token).await?;
    let active = p
        .skins
        .iter()
        .find(|s| s.state.eq_ignore_ascii_case("active"))
        .or_else(|| p.skins.first());
    Ok(SkinState {
        kind: "microsoft".into(),
        name: p.name,
        skin_url: active.map(|s| s.url.clone()).unwrap_or_default(),
        variant: active
            .map(|s| {
                if s.variant.eq_ignore_ascii_case("slim") { "SLIM".to_string() } else { "CLASSIC".to_string() }
            })
            .unwrap_or_else(|| "CLASSIC".into()),
        capes: p.capes.iter().map(|c| c.url.clone()).collect(),
        local_image: String::new(),
        local_path: String::new(),
    })
}

/// 看某个账号现在的皮肤（正版走官方接口，离线读本地图）
#[tauri::command]
pub async fn skin_info(app: AppHandle, state: State<'_, AppState>, index: i64) -> Result<SkinState, String> {
    read_skin_state(&app, state.inner(), index).await
}

/// 正版：把本地 PNG 传到 Mojang
#[tauri::command]
pub async fn skin_upload(
    app: AppHandle,
    state: State<'_, AppState>,
    index: i64,
    path: String,
    variant: String,
) -> Result<SkinState, String> {
    let account = account_at(state.inner(), index)?;
    if account.kind != "microsoft" {
        return Err("离线账号没有服务端皮肤，用下面的“本地皮肤”".into());
    }
    let png = read_skin_png(&path)?;
    let account = ensure_fresh_account(&app, state.inner(), account).await?;
    auth::upload_skin(&account.access_token, png, &variant).await?;
    read_skin_state(&app, state.inner(), index).await
}

/// 离线：皮肤只存在本地，进游戏要靠皮肤模组
#[tauri::command]
pub fn skin_set_local(state: State<'_, AppState>, index: i64, path: String) -> Result<Settings, String> {
    let path = path.trim().to_string();
    if !path.is_empty() {
        read_skin_png(&path)?;
    }
    let mut guard = state.settings.lock().map_err(|e| e.to_string())?;
    if index < 0 || index as usize >= guard.accounts.len() {
        return Err("账号不存在".into());
    }
    if guard.accounts[index as usize].kind == "microsoft" {
        return Err("正版账号请直接上传皮肤".into());
    }
    guard.accounts[index as usize].skin_path = path;
    guard.save()?;
    Ok(guard.clone())
}

/// 选完文件先在界面上看一眼（不上传、不落盘）
#[tauri::command]
pub fn skin_preview(path: String) -> Result<String, String> {
    let data = read_skin_png(&path)?;
    Ok(format!("data:image/png;base64,{}", b64(&data)))
}

#[tauri::command]
pub async fn pick_image() -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .add_filter("皮肤图片", &["png"])
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

async fn ensure_fresh_account(app: &AppHandle, state: &AppState, mut account: Account) -> Result<Account, String> {
    if account.kind != "microsoft" {
        return Ok(account);
    }
    if account.expires_at > auth::now_secs() + 120 {
        return Ok(account);
    }
    let client_id = auth::resolve_client_id(&state.snapshot().ms_client_id);
    let _ = app.emit("launch-status", "正在刷新登录令牌…");
    let (ms, rt, exp) = auth::refresh_ms(&client_id, &account.refresh_token).await?;
    let profile = auth::login_with_ms(&ms, &rt, exp).await?;
    account.access_token = profile.access_token;
    account.refresh_token = profile.refresh_token;
    account.expires_at = profile.expires_at;
    account.name = profile.name;
    account.xuid = profile.xuid;
    account.uuid = profile.uuid.clone();
    account.skin_url = profile.skin_url;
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
    let global = state.snapshot();
    let settings = instance::effective(&global, &version);
    let account = global.current_account().cloned().ok_or("请先登录一个账号")?;
    let account = ensure_fresh_account(&app, state.inner(), account).await?;
    let mut result = launch::launch(Some(app.clone()), &settings, &account, &version).await?;
    result.command = result.command.chars().take(400).collect();

    if let Ok(mut s) = state.settings.lock() {
        s.last_version = version.clone();
        let _ = s.save();
    }
    if global.close_on_launch {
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
        "cache" => paths::cache_dir(),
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












