//! Glaze · Slint 原型：UI + 真实数据读取，已接上真正的启动流程。

// release 版不要弹黑色控制台窗口（调试版保留，方便看 eprintln）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod auth;
mod curseforge;
mod instance;
mod java;
mod localize;
mod mc;
mod mcmod;
mod modrinth;
mod net;
mod paths;
mod report;
mod settings;
mod skin;
mod skin3d;

use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 所有对外请求统一用这一条 UA：产品名 + 版本号，避免改版后各处残留旧名字
pub const USER_AGENT: &str = concat!("Glaze/", env!("CARGO_PKG_VERSION"), " (personal launcher)");

/// release 用的是 `panic = "abort"`，panic 之后进程直接消失、什么都不留。
/// 这个 hook 会在 abort 之前把消息、位置、线程和调用栈写进 logs\crash.log。
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "未知 panic（payload 不是字符串）".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".into());
        let thread = std::thread::current().name().unwrap_or("未命名线程").to_string();
        let text = format!(
            "===== Glaze {} 崩溃 =====\n时间戳: {}\n线程: {thread}\n位置: {loc}\n消息: {msg}\n\n{}\n",
            env!("CARGO_PKG_VERSION"),
            unix_now(),
            std::backtrace::Backtrace::force_capture()
        );
        let dir = paths::logs_dir();
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            let _ = f.write_all(text.as_bytes());
        }
        eprintln!("{text}");
        // 保留默认行为（控制台输出）
        previous(info);
    }));
}

/// 只允许一个实例：两个窗口同时改 config.json 会互相覆盖（保存是整体重写）。
/// 已有实例时把它的窗口拉到前台，然后直接退出。
#[cfg(windows)]
fn ensure_single_instance() -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};

    let name: Vec<u16> = "Local\\GlazeLauncher\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        // 互斥体都建不出来（权限异常等）就别拦着用户，正常运行
        return true;
    }
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return true;
    }
    let title: Vec<u16> = "Glaze\0".encode_utf16().collect();
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    false
}

#[cfg(not(windows))]
fn ensure_single_instance() -> bool {
    true
}

struct RawVersion {
    name: String,
    mc: String,
    loader_kind: String,
    loader_ver: String,
    pack: String,
    note: String,
    kind: String,
    dir: PathBuf,
}

struct AppState {
    root: PathBuf,
    versions: Vec<RawVersion>,
    manifest: Vec<(String, String, String)>, // id, type, releaseTime
    accounts: Vec<(String, String)>,          // name, kind
    sel: Option<usize>,
    dl_filter: String,
    dl_search: String,
    /// 安装弹窗里用户是否手动改过实例名（改过就不再自动建议）
    ip_edited: bool,
    /// 资源页：当前分类（0 模组 / 1 整合包 / 2 数据包 / 3 资源包 / 4 光影包）
    res_cat: i32,
    /// 资源页：当前搜索词
    res_q: String,
    /// 资源页：跟随当前选中版本的 mc 还是看全部版本
    res_all_mc: bool,
    /// 资源页：auto / all / fabric / forge / neoforge / quilt
    res_loader: String,
    /// 资源页：0 相关度 / 1 下载量 / 2 最新
    res_sort: i32,
    /// 资源页：数据源 0 Modrinth / 1 CurseForge
    res_src: i32,
}

fn launcher_root() -> PathBuf {
    if let Ok(p) = std::env::var("GLAZE_ROOT") {
        return PathBuf::from(p);
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn read_json(p: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(&text).ok()
}

fn game_root(root: &Path) -> PathBuf {
    let cfg = read_json(&root.join("config.json"));
    let Some(cfg) = cfg else {
        return root.join(".minecraft");
    };
    let roots = cfg.get("game_roots").and_then(|v| v.as_array());
    let active = cfg.get("active_root").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(list) = roots {
        for r in list {
            if r.get("id").and_then(|v| v.as_str()) == Some(active) {
                if let Some(p) = r.get("path").and_then(|v| v.as_str()) {
                    return PathBuf::from(p);
                }
            }
        }
    }
    root.join(".minecraft")
}

fn scan_versions(gr: &Path, manifest: &[(String, String, String)]) -> Vec<RawVersion> {
    let mut out = Vec::new();
    let dir = gr.join("versions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let json_path = path.join(format!("{name}.json"));
        let Some(json) = read_json(&json_path) else { continue };

        let mut mc = json
            .get("inheritsFrom")
            .and_then(|v| v.as_str())
            .or_else(|| json.get("clientVersion").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        if mc.is_empty() {
            mc = json
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&name)
                .to_string();
        }

        let mut loader_kind = String::new();
        let mut loader_ver = String::new();
        let mut pack = String::new();

        if let Some(m) = read_json(&path.join("glaze").join("install.json")) {
            if let Some(l) = m.get("loader") {
                loader_kind = l.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
                loader_ver = l.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
            }
            let pn = m.get("pack_name").and_then(|v| v.as_str()).unwrap_or("");
            let pv = m.get("pack_version").and_then(|v| v.as_str()).unwrap_or("");
            if !pn.is_empty() {
                pack = if pv.is_empty() { pn.to_string() } else { format!("{pn} {pv}") };
            }
            if mc.is_empty() {
                mc = m.get("mc_version").and_then(|v| v.as_str()).unwrap_or("").to_string();
            }
        }
        if loader_kind.is_empty() {
            // 没清单就按 libraries 猜
            let libs = json.get("libraries").and_then(|v| v.as_array());
            if let Some(libs) = libs {
                for l in libs {
                    let n = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let kind = if n.contains("fabric-loader") {
                        "fabric"
                    } else if n.contains("quilt-loader") {
                        "quilt"
                    } else if n.contains("neoforge") {
                        "neoforge"
                    } else if n.contains("minecraftforge") || n.contains("forge:") {
                        "forge"
                    } else {
                        continue;
                    };
                    loader_kind = kind.to_string();
                    loader_ver = n
                        .split(':')
                        .next_back()
                        .unwrap_or("")
                        .to_string();
                    break;
                }
            }
        }

        let note = std::fs::read_to_string(path.join("PCL").join("Setup.ini"))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("CustomInfo:"))
                    .map(|l| l.trim_start_matches("CustomInfo:").trim().to_string())
            })
            .unwrap_or_default();

        let kind = version_kind(&json, &mc, manifest);

        out.push(RawVersion {
            name,
            mc,
            loader_kind,
            loader_ver,
            pack,
            note,
            kind,
            dir: path,
        });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

fn acc_label(kind: &str) -> String {
    match kind {
        "offline" => "离线登录".into(),
        "microsoft" => "微软正版".into(),
        k => k.to_string(),
    }
}

fn loader_label(kind: &str) -> &'static str {
    match kind {
        "fabric" => "Fabric",
        "quilt" => "Quilt",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        "optifine" => "OptiFine",
        _ => "",
    }
}

fn version_kind(json: &serde_json::Value, mc: &str, manifest: &[(String, String, String)]) -> String {
    if is_april_fools(mc) {
        return "april_fools".into();
    }
    if let Some(t) = json.get("type").and_then(|v| v.as_str()) {
        match t {
            "snapshot" => return "snapshot".into(),
            "old_beta" | "old_alpha" => return "old".into(),
            _ => {}
        }
    }
    if let Some((_, label, _)) = manifest.iter().find(|(id, _, _)| id == mc) {
        return match label.as_str() {
            "预览版" => "snapshot".into(),
            "旧版" => "old".into(),
            _ => "release".into(),
        };
    }
    "release".into()
}

/// 下载页右上角显示的下载源文案
fn mirror_tip_text(m: &str) -> &'static str {
    match m {
        "bmclapi" => "下载源：BMCLAPI 镜像",
        "custom" => "下载源：自定义镜像",
        _ => "下载源：官方",
    }
}

fn type_label(kind: &str) -> &'static str {
    match kind {
        "snapshot" => "预览版",
        "old" => "远古版本",
        "april_fools" => "愚人节版",
        _ => "正式版",
    }
}

fn type_index(kind: &str) -> i32 {
    match kind {
        "snapshot" => 1,
        "old" => 2,
        "april_fools" => 3,
        _ => 0,
    }
}

fn version_sub(v: &RawVersion) -> String {
    let l = loader_label(&v.loader_kind);
    let head = if l.is_empty() { "原版" } else { l };
    let mut s = if v.mc.is_empty() {
        head.to_string()
    } else {
        format!("{head}•{}", v.mc)
    };
    if !v.pack.is_empty() {
        s = if s.is_empty() { v.pack.clone() } else { format!("{s} · {}", v.pack) };
    }
    s
}

fn load_manifest(root: &Path) -> Vec<(String, String, String)> {
    let Some(v) = read_json(&root.join("cache").join("version_manifest_v2.json")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(list) = v.get("versions").and_then(|x| x.as_array()) {
        for item in list {
            let id = item.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            let ty = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let date = item
                .get("releaseTime")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .chars()
                .take(10)
                .collect::<String>();
            let kind = match ty {
                "release" => "正式版",
                "snapshot" => "预览版",
                _ => "旧版",
            };
            out.push((id, kind.to_string(), date));
        }
    }
    out
}

fn is_april_fools(id: &str) -> bool {
    // 只认真正的愚人节版本：按版本号精确匹配（大小写不敏感）。
    // 不能按“4 月 1 日发布”判断——21w13a、26.1.1 都是愚人节当天发的正常版本。
    matches!(
        id.to_lowercase().as_str(),
        "15w14a"                  // 2015 爱与拥抱
            | "1.rv-pre1"         // 2016 时尚更新
            | "3d shareware v1.34" // 2019 3D 共享软件
            | "20w14infinite"     // 2020 无限快照
            | "22w13oneblockatatime" // 2022 一块方块
            | "23w13a_or_b"       // 2023 投票更新
            | "24w14potato"       // 2024 毒马铃薯
            | "25w14craftmine"    // 2025 合成我的世界
            | "26w14a"            // 2026
    )
}

#[allow(dead_code)]
fn accounts(root: &Path) -> (Vec<(String, String)>, String, String) {
    let cfg = read_json(&root.join("config.json")).unwrap_or(Value::Null);
    let mut list = Vec::new();
    if let Some(arr) = cfg.get("accounts").and_then(|v| v.as_array()) {
        for a in arr {
            let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let kind = match a.get("kind").and_then(|v| v.as_str()).unwrap_or("") {
                "offline" => "离线登录",
                "microsoft" => "微软正版",
                k => k,
            };
            let uuid = a.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
            let short: String = uuid.chars().take(8).collect();
            let label = if short.is_empty() {
                kind.to_string()
            } else {
                format!("{kind} · {short}")
            };
            list.push((name, label));
        }
    }
    let sel = cfg
        .get("selected_account")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let (name, kind) = list
        .get(sel)
        .cloned()
        .unwrap_or_else(|| ("未登录".into(), "".into()));
    (list, name, kind)
}

#[allow(dead_code)]
fn detect_java(root: &Path) -> Vec<(String, String)> {
    let cfg = read_json(&root.join("config.json")).unwrap_or(Value::Null);
    let mut out = Vec::new();
    if let Some(p) = cfg.get("java_path").and_then(|v| v.as_str()) {
        if !p.is_empty() {
            out.push((p.to_string(), "手动指定".to_string()));
        }
    }
    for cand in [
        "E:\\Java27\\bin\\java.exe",
        "C:\\Program Files\\Java\\jdk-21\\bin\\java.exe",
    ] {
        if Path::new(cand).exists() {
            out.push((cand.to_string(), "自动检测".to_string()));
        }
    }
    out
}

fn main() -> Result<(), slint::PlatformError> {
    if !ensure_single_instance() {
        return Ok(());
    }
    let root = paths::init();
    install_panic_hook();
    let settings = settings::Settings::load();
    paths::set_game_root(&settings.active_root_path().to_string_lossy());
    paths::set_cache_dir(&settings.cache_dir);
    let _ = paths::ensure_dirs();
    let gr = paths::game_dir();

    let manifest = load_manifest(&root);
    let versions = scan_versions(&gr, &manifest);
    let acc_list: Vec<(String, String)> = settings
        .accounts
        .iter()
        .map(|a| (a.name.clone(), acc_label(&a.kind)))
        .collect();
    let (mut acc_name, acc_kind) = match settings.current_account() {
        Some(a) => (a.name.clone(), acc_label(&a.kind)),
        None => (String::new(), String::new()),
    };
    if acc_name.is_empty() {
        acc_name = "未登录".into();
    }
    let javas: Vec<(String, String)> = java::detect(&settings.java_path)
        .into_iter()
        .map(|j| {
            let ver = if j.vendor.trim().is_empty() {
                format!("Java {}", j.major)
            } else {
                format!("Java {} · {}", j.major, j.vendor)
            };
            (j.path, ver)
        })
        .collect();

    let state = Rc::new(RefCell::new(AppState {
        root: root.clone(),
        versions,
        manifest,
        accounts: acc_list.clone(),
        sel: None,
        dl_filter: "release".into(),
        dl_search: String::new(),
        ip_edited: false,
        res_cat: 0,
        res_q: String::new(),
        res_all_mc: false,
        res_loader: "auto".into(),
        res_sort: 0,
        res_src: 0,
    }));

    let ui = AppWindow::new()?;

    // 初始数据
    {
        let st = state.borrow();
        let items: Vec<VersionItem> = st
            .versions
            .iter()
            .map(|v| VersionItem {
                name: SharedString::from(v.name.as_str()),
                sub: SharedString::from(version_sub(v)),
                note: SharedString::from(v.note.as_str()),
                loader: SharedString::from(type_label(&v.kind)),
                    kind: type_index(&v.kind),
                active: false,
            })
            .collect();
        ui.set_versions(ModelRc::new(VecModel::from(items)));
        ui.set_ver_count(st.versions.len() as i32);
        ui.set_dl_items(ModelRc::new(VecModel::from(dl_items(&st, "release", ""))));
        ui.set_dl_count(dl_items(&st, "release", "").len() as i32);
        ui.set_accounts(ModelRc::new(VecModel::from(st.accounts
                .iter()
                .enumerate()
                .map(|(i, (n, k))| AccountItem {
                    name: SharedString::from(n.as_str()),
                    kind: SharedString::from(k.as_str()),
                    initial: SharedString::from(n.chars().next().map(|c| c.to_string()).unwrap_or_default()),
                    active: i as i64 == settings.selected_account,
                    has_head: false,
                    head: slint::Image::default(),
                })
                .collect::<Vec<_>>(),
        )));
    }
    ui.set_game_path(SharedString::from(gr.to_string_lossy().to_string()));
    ui.set_root_name(SharedString::from(root_name_of(&settings, &gr)));
    ui.set_roots(ModelRc::new(VecModel::from(root_items(&settings))));
    ui.set_acc_name(SharedString::from(acc_name.clone()));
    ui.set_acc_initial(SharedString::from(
        acc_name.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
    ));
    ui.set_acc_sub(SharedString::from(if acc_kind.is_empty() {
        "登录后才能启动游戏".to_string()
    } else {
        format!("{acc_kind}账号")
    }));
    // 启动时就按本地皮肤给账号卡画真实头像
    refresh_accounts(&ui, &settings);
    {
        let s = state.borrow();
        push_res_labels(&ui, &s);
    }
    ui.set_ver_text(SharedString::from(concat!("v", env!("CARGO_PKG_VERSION"))));
    ui.set_cfg_mirror(SharedString::from(settings.mirror.as_str()));
    ui.set_cfg_cache(SharedString::from(settings.cache_dir.as_str()));
    ui.set_cfg_java(SharedString::from(settings.java_path.as_str()));
    ui.set_cfg_threads(settings.download_threads as i32);
    ui.set_cfg_auto_memory(settings.auto_memory);
    ui.set_cfg_memory(settings.memory_mb as i32);
    ui.set_cfg_optimize(settings.optimize_jvm);
    ui.set_cfg_isolation(settings.version_isolation);
    ui.set_cfg_window_mode(SharedString::from(settings.window_mode.as_str()));
    ui.set_cfg_win_w(SharedString::from(settings.width.max(320).to_string()));
    ui.set_cfg_win_h(SharedString::from(settings.height.max(240).to_string()));
    ui.set_mirror_tip(SharedString::from(mirror_tip_text(&settings.mirror)));
    ui.set_java_items(ModelRc::new(VecModel::from(
        javas
            .iter()
            .map(|(p, v)| JavaItem {
                path: SharedString::from(p.as_str()),
                ver: SharedString::from(v.as_str()),
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_java_hint(SharedString::from(if javas.is_empty() {
        "没找到可用的 Java，可以在上面手动指定 java.exe。"
    } else {
        "以下 Java 由注册表、常见安装目录与配置扫描得到。"
    }));

    // 导航
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_nav(move |p| {
            if let Some(u) = u.upgrade() {
                u.set_page(p);
                // 进皮肤页时重算一遍预览，避免拿着旧图
                if p == 5 {
                    let cfg = settings::Settings::load();
                    refresh_skin(&u, &cfg);
                }
                // 第一次进资源页自动搜一次热门；之后只刷新筛选器文案（选中版本可能变了）
                if p == 2 {
                    {
                        let s = st.borrow();
                        push_res_labels(&u, &s);
                    }
                    if !res_loaded().swap(true, Ordering::Relaxed) {
                        u.invoke_res_search();
                    }
                }
            }
        });
    }

    // 选版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_select_version(move |name| {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                let idx = s.versions.iter().position(|v| v.name == name.as_str());
                s.sel = idx;
                let items: Vec<VersionItem> = s
                    .versions
                    .iter()
                    .enumerate()
                    .map(|(i, v)| VersionItem {
                        name: SharedString::from(v.name.as_str()),
                        sub: SharedString::from(version_sub(v)),
                        note: SharedString::from(v.note.as_str()),
                        loader: SharedString::from(type_label(&v.kind)),
                        kind: type_index(&v.kind),
                        active: Some(i) == idx,
                    })
                    .collect();
                u.set_versions(ModelRc::new(VecModel::from(items)));
            }
            let s = st.borrow();
            fill_sel(&u, &s);
        });
    }

    // 搜索
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_version_search(move |q| {
            let Some(u) = u.upgrade() else { return };
            let s = st.borrow();
            let q = q.to_lowercase();
            let items: Vec<VersionItem> = s
                .versions
                .iter()
                .enumerate()
                .filter(|(_, v)| q.is_empty() || v.name.to_lowercase().contains(&q))
                .map(|(i, v)| VersionItem {
                    name: SharedString::from(v.name.as_str()),
                    sub: SharedString::from(version_sub(v)),
                    note: SharedString::from(v.note.as_str()),
                    loader: SharedString::from(type_label(&v.kind)),
                    kind: type_index(&v.kind),
                    active: Some(i) == s.sel,
                })
                .collect();
            u.set_versions(ModelRc::new(VecModel::from(items)));
        });
    }

    // 下载列表筛选
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_dl_filter_set(move |f| {
            let Some(u) = u.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.dl_filter = f.to_string();
            s.dl_search = u.get_dl_search().to_lowercase();
            let filter = s.dl_filter.clone();
            let q = s.dl_search.clone();
            let items = dl_items(&s, &filter, &q);
            u.set_dl_filter(f.clone());
            u.set_dl_count(items.len() as i32);
            u.set_dl_items(ModelRc::new(VecModel::from(items)));
        });
    }

    // 下载搜索
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_dl_search_set(move |q| {
            let Some(u) = u.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.dl_search = q.to_lowercase();
            s.dl_filter = u.get_dl_filter().to_string();
            let filter = s.dl_filter.clone();
            let qq = s.dl_search.clone();
            let items = dl_items(&s, &filter, &qq);
            u.set_dl_search(q);
            u.set_dl_count(items.len() as i32);
            u.set_dl_items(ModelRc::new(VecModel::from(items)));
        });
    }

    // ===== 资源页：搜索 / 筛选 / 下载 =====

    // 搜索（分类切换、回车、点搜索按钮、筛选变化都走这里）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_search(move || {
            let Some(u) = u.upgrade() else { return };
            let cfg = settings::Settings::load();
            let (src, query) = {
                let mut s = st.borrow_mut();
                s.res_q = u.get_res_q().to_string();
                s.res_cat = u.get_res_cat();
                s.res_src = u.get_res_src();
                push_res_labels(&u, &s);
                (
                    s.res_src,
                    modrinth::Query {
                        cat: s.res_cat,
                        text: s.res_q.clone(),
                        mc: res_mc_of(&s, s.res_all_mc),
                        loader: res_loader_of(&s),
                        sort: s.res_sort,
                    },
                )
            };
            let ua = modrinth_ua(&cfg);
            {
                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
            u.set_res_items(ModelRc::new(VecModel::from(Vec::<ResItem>::new())));
            u.set_res_state(SharedString::from(if src == 1 {
                "正在查询 CurseForge…"
            } else {
                "正在查询 Modrinth…"
            }));
            let my = res_gen().fetch_add(1, Ordering::Relaxed) + 1;
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                let out = rt.block_on(async {
                    if src == 1 {
                        let cf = curseforge::Query {
                            cat: query.cat,
                            text: query.text.clone(),
                            mc: query.mc.clone(),
                            loader: query.loader.clone(),
                            sort: query.sort,
                        };
                        curseforge::search(&cf, 24).await
                    } else if localize::is_cn(&query.text) {
                        // 中文关键词走本地词表反查英文项目；英文照旧直接交给 Modrinth
                        modrinth::search_cn(&ua, &query, 24).await
                    } else {
                        modrinth::search(&ua, &query, 24).await
                    }
                });
                let _ = slint::invoke_from_event_loop(move || {
                    if res_gen().load(Ordering::Relaxed) != my {
                        return;
                    }
                    let Some(u) = weak.upgrade() else { return };
                    match out {
                        Ok(hits) => {
                            let n = hits.len();
                            let icon_jobs: Vec<(String, String, String)> = hits
                                .iter()
                                .filter_map(|h| {
                                    h.icon_url.as_deref().filter(|s| !s.is_empty()).map(|url| {
                                        // 图标缓存用 project_id 命名；CF 的 id 是纯数字，
                                        // 加前缀免得和 Modrinth 的数字 id 撞名
                                        let key = if src == 1 {
                                            format!("cf-{}", h.project_id)
                                        } else {
                                            h.project_id.clone()
                                        };
                                        (h.project_id.clone(), key, url.to_string())
                                    })
                                })
                                .collect();
                            {
                                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                store.clear();
                                for h in hits {
                                    store.push(ResEntry { hit: h, icon: None, state: String::new() });
                                }
                            }
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            u.set_res_state(SharedString::from(if n == 0 {
                                "没有匹配结果，换个关键词或放宽筛选".to_string()
                            } else {
                                format!("共 {n} 个结果")
                            }));
                            // 图标第二批补：先让文字结果出来，别等 CDN
                            if !icon_jobs.is_empty() {
                                let weak2 = u.as_weak();
                                let my2 = my;
                                std::thread::spawn(move || {
                                    let Ok(rt2) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                                        return;
                                    };
                                    let icons = rt2.block_on(async {
                                        futures_util::future::join_all(icon_jobs.iter().map(|(id, key, url)| async {
                                            let got = if src == 1 {
                                                curseforge::icon(url, key).await
                                            } else {
                                                modrinth::fetch_icon(url, key).await
                                            };
                                            (id.clone(), got)
                                        }))
                                        .await
                                    });
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if res_gen().load(Ordering::Relaxed) != my2 {
                                            return;
                                        }
                                        let Some(u) = weak2.upgrade() else { return };
                                        {
                                            let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                            for (id, path) in icons {
                                                if let Some(e) = store.iter_mut().find(|e| e.hit.project_id == id) {
                                                    if e.icon.is_none() {
                                                        e.icon = path;
                                                    }
                                                }
                                            }
                                        }
                                        u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                                        // 详情页可能在图标回来之前就点开了，这里顺手补一次
                                        let cur = u.get_res_detail().to_string();
                                        if !cur.is_empty() {
                                            let path = {
                                                let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                                store
                                                    .iter()
                                                    .find(|e| e.hit.project_id == cur)
                                                    .and_then(|e| e.icon.clone())
                                            };
                                            if let Some(p) = path {
                                                if let Ok(img) = slint::Image::load_from_path(&p) {
                                                    if img.size().width > 0 {
                                                        u.set_res_d_icon(img);
                                                        u.set_res_d_has_icon(true);
                                                    }
                                                }
                                            }
                                        }
                                    });
                                });
                            }
                        }
                        Err(e) => {
                            u.set_res_state(SharedString::from(format!("搜索失败：{e}")));
                        }
                    }
                });
            });
        });
    }

    // 数据源切换：Modrinth ↔ CurseForge（换源就重搜一遍，两个源的分类/排序各用各的）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_src_set(move |v| {
            let Some(u) = u.upgrade() else { return };
            let v = v.clamp(0, 1);
            {
                let mut s = st.borrow_mut();
                if s.res_src == v {
                    return;
                }
                s.res_src = v;
            }
            {
                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
            {
                let mut vers = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                vers.clear();
            }
            u.set_res_src(v);
            u.set_res_items(ModelRc::new(VecModel::from(Vec::<ResItem>::new())));
            u.invoke_res_search();
        });
    }

    // 版本筛选：跟随当前版本 ↔ 全部版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_mc_toggle(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_all_mc = !s.res_all_mc;
                push_res_labels(&u, &s);
            }
            u.invoke_res_search();
        });
    }

    // 加载器筛选：自动 → Fabric → Forge → NeoForge → Quilt → 全部 → 自动
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_loader_cycle(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_loader = match s.res_loader.as_str() {
                    "auto" => "fabric".into(),
                    "fabric" => "forge".into(),
                    "forge" => "neoforge".into(),
                    "neoforge" => "quilt".into(),
                    "quilt" => "all".into(),
                    _ => "auto".into(),
                };
                push_res_labels(&u, &s);
            }
            u.invoke_res_search();
        });
    }

    // 排序：相关度 → 下载量 → 最新 → 相关度
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_sort_cycle(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_sort = (s.res_sort + 1) % 3;
                push_res_labels(&u, &s);
            }
            u.invoke_res_search();
        });
    }

    // 点卡片上的下载：挑一个匹配当前版本的文件，落到对应文件夹
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_download(move |id| {
            let Some(u) = u.upgrade() else { return };
            let id = id.to_string();
            if id.is_empty() {
                return;
            }
            let cfg = settings::Settings::load();
            let (cat, mc, loader, version, title) = {
                let s = st.borrow();
                (
                    s.res_cat,
                    res_mc_of(&s, s.res_all_mc),
                    res_loader_of(&s),
                    res_version_of(&s),
                    res_title_of(&id),
                )
            };
            set_res_state_of(&id, "下载中…");
            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
            u.set_toast_text(SharedString::from(format!("开始下载 {title}")));
            u.set_show_toast(true);

            let ua = modrinth_ua(&cfg);
            let dir = modrinth::dest_dir(cat, &version, cfg.version_isolation);
            let dir_name = modrinth::dir_label(cat);
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let pid = id.clone();
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                let res = rt.block_on(async move {
                    let file = modrinth::pick_file(&ua, &pid, &mc, &loader, cat).await?;
                    // 远端文件名只取最后一段，防止带路径
                    let name = file
                        .filename
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if name.is_empty() {
                        return Err("远端没给文件名".to_string());
                    }
                    let dest = dir.join(&name);
                    let mirror = net::Mirror::new("official", "");
                    let prog = net::Progress::new(&name);
                    let sha1 = file.hashes.get("sha1").cloned().filter(|s| !s.is_empty());
                    let task = net::DlTask::new(&mirror, &file.url, dest.clone(), sha1, file.size);
                    net::download_all(None, vec![task], &prog, 2).await?;
                    Ok::<String, String>(name)
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    match res {
                        Ok(name) => {
                            set_res_state_of(&id, "已下载");
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            u.set_toast_text(SharedString::from(format!("已下载到 {dir_name}\\{name}")));
                        }
                        Err(e) => {
                            set_res_state_of(&id, "失败");
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            u.set_toast_text(SharedString::from(format!("下载失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                });
            });
        });
    }

    // 点卡片 → 进详情页（顶部信息 + 三个外链 + 当前版本可用的全部版本）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_open(move |id| {
            let Some(u) = u.upgrade() else { return };
            let id = id.to_string();
            if id.is_empty() {
                return;
            }
            let cfg = settings::Settings::load();
            let (cat, mc, loader, version, src) = {
                let s = st.borrow();
                (
                    s.res_cat,
                    res_mc_of(&s, s.res_all_mc),
                    res_loader_of(&s),
                    res_version_of(&s),
                    s.res_src,
                )
            };
            // 先用列表里已有的信息把详情页铺上，别让页面空着
            let (title, sub, icon) = {
                let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                match store.iter().find(|e| e.hit.project_id == id) {
                    Some(e) => {
                        let zh = localize::zh_of(&e.hit.slug);
                        (
                            zh.unwrap_or(&e.hit.title).to_string(),
                            if zh.is_some() { e.hit.title.clone() } else { String::new() },
                            e.icon.clone(),
                        )
                    }
                    None => (String::new(), String::new(), None),
                }
            };
            let (has_icon, img) = match icon {
                Some(p) => match slint::Image::load_from_path(&p) {
                    Ok(i) if i.size().width > 0 => (true, i),
                    _ => (false, slint::Image::default()),
                },
                None => (false, slint::Image::default()),
            };
            u.set_res_d_tip(SharedString::from(if version.is_empty() {
                "未选择版本：下面列出全部文件".to_string()
            } else {
                format!("只显示 {version}（MC {mc}{}）可用的版本", if loader.is_empty() { "".to_string() } else { format!(" · {loader}") })
            }));
            u.set_res_d_title(SharedString::from(title));
            u.set_res_d_sub(SharedString::from(sub));
            u.set_res_d_tags(SharedString::from(""));
            u.set_res_d_desc(SharedString::from(""));
            u.set_res_d_meta(SharedString::from(""));
            u.set_res_d_icon(img);
            u.set_res_d_has_icon(has_icon);
            u.set_res_d_state(SharedString::from("正在读取项目信息…"));
            u.set_res_d_vers(ModelRc::new(VecModel::from(Vec::<ResVerItem>::new())));
            u.set_res_detail(SharedString::from(id.as_str()));
            {
                let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                *cur = if src == 1 {
                    Some(ResDetail::Cf { m: curseforge::Mod { id: id.parse().unwrap_or(0), ..Default::default() }, cat })
                } else {
                    Some(ResDetail::Mr(modrinth::Project { id: id.clone(), ..Default::default() }))
                };
                let mut vers = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                vers.clear();
            }

            // CurseForge 分支：项目详情 + 文件列表（只留当前版本/加载器能用的）
            if src == 1 {
                let weak = u.as_weak();
                std::thread::spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                        return;
                    };
                    let out = rt.block_on(async {
                        let project = curseforge::project(&id).await;
                        let files = curseforge::files(&id, &mc, &loader, cat).await;
                        (project, files)
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        if u.get_res_detail().as_str() != id {
                            return;
                        }
                        match out.0 {
                            Ok(m) => {
                                let zh = localize::zh_of(&m.slug);
                                let tags = m
                                    .categories
                                    .iter()
                                    .filter_map(|c| {
                                        let z = localize::cf_cat_zh(&c.slug);
                                        if z.is_empty() { None } else { Some(z) }
                                    })
                                    .take(4)
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                let mut meta = format!("{} 次下载", fmt_count(m.download_count));
                                let upd = m.date_modified.get(0..10).unwrap_or("");
                                if !upd.is_empty() {
                                    meta.push_str(&format!(" · 更新于 {upd}"));
                                }
                                meta.push_str(" · 来源 CurseForge");
                                u.set_res_d_title(SharedString::from(zh.unwrap_or(&m.name)));
                                u.set_res_d_sub(SharedString::from(if zh.is_some() { m.name.clone() } else { String::new() }));
                                u.set_res_d_tags(SharedString::from(tags));
                                u.set_res_d_desc(SharedString::from(short_text(&m.summary, 220)));
                                u.set_res_d_meta(SharedString::from(meta));
                                {
                                    let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                                    *cur = Some(ResDetail::Cf { m, cat });
                                }
                            }
                            Err(e) => {
                                u.set_res_d_state(SharedString::from(format!("项目信息读取失败：{e}")));
                            }
                        }
                        match out.1 {
                            Ok(list) => {
                                let rows: Vec<ResVer> = list.into_iter().filter_map(cf_ver_row).collect();
                                u.set_res_d_state(SharedString::from(if rows.is_empty() {
                                    "这个项目没有适配当前版本/加载器的文件".to_string()
                                } else {
                                    format!("共 {} 个可用版本", rows.len())
                                }));
                                {
                                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                    *store = rows;
                                }
                                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                            }
                            Err(e) => {
                                u.set_res_d_state(SharedString::from(format!("版本列表读取失败：{e}")));
                            }
                        }
                    });
                });
                return;
            }

            let ua = modrinth_ua(&cfg);
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                let out = rt.block_on(async {
                    let project = modrinth::project(&ua, &id).await;
                    let versions = modrinth::version_list(&ua, &id, &mc, &loader, cat).await;
                    (project, versions)
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if u.get_res_detail().as_str() != id {
                        // 用户已经点去别的项目了
                        return;
                    }
                    match out.0 {
                        Ok(p) => {
                            let zh = localize::zh_of(&p.slug);
                            let tags = p
                                .categories
                                .iter()
                                .filter_map(|c| {
                                    let z = localize::cat_zh(c);
                                    if z.is_empty() { None } else { Some(z) }
                                })
                                .take(4)
                                .collect::<Vec<_>>()
                                .join(" · ");
                            let mut meta = format!("{} 次下载", fmt_count(p.downloads));
                            if p.followers > 0 {
                                meta.push_str(&format!(" · {} 人关注", fmt_count(p.followers)));
                            }
                            if !p.updated.is_empty() {
                                meta.push_str(&format!(" · 更新于 {}", p.updated.get(0..10).unwrap_or(&p.updated)));
                            }
                            meta.push_str(" · 来源 Modrinth");
                            u.set_res_d_title(SharedString::from(zh.unwrap_or(&p.title)));
                            u.set_res_d_sub(SharedString::from(if zh.is_some() { p.title.clone() } else { String::new() }));
                            u.set_res_d_tags(SharedString::from(tags));
                            u.set_res_d_desc(SharedString::from(short_text(&p.description, 220)));
                            u.set_res_d_meta(SharedString::from(meta));
                            {
                                let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                                *cur = Some(ResDetail::Mr(p));
                            }
                        }
                        Err(e) => {
                            u.set_res_d_state(SharedString::from(format!("项目信息读取失败：{e}")));
                        }
                    }
                    match out.1 {
                        Ok(list) => {
                            let mut rows: Vec<ResVer> = Vec::new();
                            for v in list {
                                let Some(f) = modrinth::file_of(&v) else { continue };
                                let name = f
                                    .filename
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if name.is_empty() {
                                    continue;
                                }
                                rows.push(ResVer {
                                    number: if v.version_number.is_empty() { v.name.clone() } else { v.version_number.clone() },
                                    kind: v.version_type.clone(),
                                    date: v.date_published.get(0..10).unwrap_or(&v.date_published).to_string(),
                                    loader: v.loaders.join("/"),
                                    game: v.game_versions.first().cloned().unwrap_or_default(),
                                    filename: name,
                                    size: f.size,
                                    url: f.url,
                                    sha1: f.hashes.get("sha1").cloned().unwrap_or_default(),
                                    file_id: 0,
                                    state: String::new(),
                                });
                            }
                            u.set_res_d_state(SharedString::from(if rows.is_empty() {
                                "这个项目没有适配当前版本/加载器的文件".to_string()
                            } else {
                                format!("共 {} 个可用版本", rows.len())
                            }));
                            {
                                let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                *store = rows;
                            }
                            u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                        }
                        Err(e) => {
                            u.set_res_d_state(SharedString::from(format!("版本列表读取失败：{e}")));
                        }
                    }
                });
            });
        });
    }

    // 详情页：返回列表
    {
        let u = ui.as_weak();
        ui.on_res_back(move || {
            let Some(u) = u.upgrade() else { return };
            u.set_res_detail(SharedString::from(""));
            {
                let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
        });
    }

    // 详情页：外链（0 Modrinth / 1 MC 百科 / 2 CurseForge）
    {
        let u = ui.as_weak();
        ui.on_res_link(move |kind| {
        let Some(u) = u.upgrade() else { return };
        let cur = {
            let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let Some(cur) = cur else { return };
        match kind {
            1 => {
                // MC 百科：先按名字反查 class 编号，查到就跳项目主页，查不到退回搜索页
                let (slug, title) = match &cur {
                    ResDetail::Mr(p) => (p.slug.clone(), p.title.clone()),
                    ResDetail::Cf { m, .. } => (m.slug.clone(), m.name.clone()),
                };
                let zh = localize::zh_of(&slug).unwrap_or("").to_string();
                let en = if title.is_empty() { slug } else { title };
                let key = if zh.is_empty() { en.clone() } else { zh.clone() };
                let ua = modrinth_ua(&settings::Settings::load());
                u.set_toast_text(SharedString::from(format!("正在 MC 百科查找「{key}」…")));
                u.set_show_toast(true);
                let weak = u.as_weak();
                let no_open = std::env::var("GLAZE_NO_OPEN").is_ok();
                std::thread::spawn(move || {
                    let mut id = None;
                    let mut err = String::new();
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        match rt.block_on(mcmod::find(&ua, &key, &en, &zh)) {
                            Ok(v) => id = v,
                            Err(e) => err = e,
                        }
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        match id {
                            Some(i) => {
                                let url = mcmod::page_url(i);
                                if no_open {
                                    u.set_res_d_state(SharedString::from(format!("(测试) {url}")));
                                } else {
                                    open_url(&url);
                                }
                                u.set_show_toast(false);
                            }
                            None => {
                                let url = mcmod::search_url(&key);
                                if no_open {
                                    u.set_res_d_state(SharedString::from(format!("(测试·未命中) {url}")));
                                } else {
                                    open_url(&url);
                                }
                                u.set_toast_text(SharedString::from(if err.is_empty() {
                                    "MC 百科里没找到这个项目，已打开搜索页".to_string()
                                } else {
                                    format!("MC 百科查找失败：{err}")
                                }));
                                u.set_show_toast(true);
                            }
                        }
                    });
                });
            }
            2 => {
                match &cur {
                    // 详情页开着 CurseForge 的项目：直接跳 CF 项目主页
                    ResDetail::Cf { m, cat } => open_url(&curseforge::mod_url(*cat, &m.slug, m.id)),
                    // Modrinth 的项目在 CF 上可能没有同款，退回站内搜索
                    ResDetail::Mr(p) => {
                        open_url(&curseforge::search_url(if p.title.is_empty() { &p.slug } else { &p.title }))
                    }
                }
            }
            _ => match &cur {
                ResDetail::Mr(p) => open_url(&modrinth_url(p)),
                // CF 的项目按名字去 Modrinth 搜
                ResDetail::Cf { m, .. } => open_url(&format!(
                    "https://modrinth.com/mods?q={}",
                    url_escape(if m.name.is_empty() { &m.slug } else { &m.name })
                )),
            },
        }
        });
    }

    // 详情页：复制名称
    {
        let u = ui.as_weak();
        ui.on_res_copy(move || {
            let Some(u) = u.upgrade() else { return };
            let cur = {
                let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                g.clone()
            };
            let Some(cur) = cur else { return };
            let title = match &cur {
                ResDetail::Mr(p) => p.title.clone(),
                ResDetail::Cf { m, .. } => m.name.clone(),
            };
            copy_text(&title);
            u.set_toast_text(SharedString::from(format!("已复制 {title}")));
            u.set_show_toast(true);
        });
    }

    // 详情页：下载某一行的版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_dl_ver(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let idx = idx.max(0) as usize;
            let cfg = settings::Settings::load();
            let (cat, version) = {
                let s = st.borrow();
                (s.res_cat, res_version_of(&s))
            };
            let (filename, url, sha1, size, file_id) = {
                let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                match store.get_mut(idx) {
                    Some(v) => {
                        v.state = "下载中…".into();
                        (v.filename.clone(), v.url.clone(), v.sha1.clone(), v.size, v.file_id)
                    }
                    None => return,
                }
            };
            // CurseForge 里作者禁止第三方分发时没有直链：现问一次 download-url，还拿不到就让人去网页下
            if url.trim().is_empty() {
                let (mid, slug) = {
                    let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                    match &*g {
                        Some(ResDetail::Cf { m, .. }) => (m.id, m.slug.clone()),
                        _ => (0, String::new()),
                    }
                };
                if mid == 0 || file_id == 0 {
                    u.set_toast_text(SharedString::from("这个文件没有直链，请到项目页下载".to_string()));
                    u.set_show_toast(true);
                    return;
                }
                let weak = u.as_weak();
                let ver = version.clone();
                let iso = cfg.version_isolation;
                let (name, sha, sz) = (filename.clone(), sha1.clone(), size);
                std::thread::spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                        return;
                    };
                    let got = rt.block_on(curseforge::download_url(&mid.to_string(), file_id));
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        match got {
                            Some(link) => {
                                {
                                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(v) = store.get_mut(idx) {
                                        v.url = link.clone();
                                        v.state = String::new();
                                    }
                                }
                                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                                u.set_toast_text(SharedString::from(format!("开始下载 {name}")));
                                u.set_show_toast(true);
                                spawn_res_file_download(&u, cat, ver, iso, name, link, sha, sz, Some(idx));
                            }
                            None => {
                                {
                                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(v) = store.get_mut(idx) {
                                        v.state = "无直链".into();
                                    }
                                }
                                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                                open_url(&curseforge::mod_url(cat, &slug, mid));
                                u.set_toast_text(SharedString::from("这个文件只能去 CurseForge 网页下载，已打开项目页".to_string()));
                                u.set_show_toast(true);
                            }
                        }
                    });
                });
                return;
            }
            u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
            u.set_toast_text(SharedString::from(format!("开始下载 {filename}")));
            u.set_show_toast(true);
            spawn_res_file_download(
                &u,
                cat,
                version,
                cfg.version_isolation,
                filename,
                url,
                sha1,
                size,
                Some(idx),
            );
        });
    }

    // 重新扫描已装版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_rescan(move || {
            let Some(u) = u.upgrade() else { return };
            let mut s = st.borrow_mut();
            rescan_into(&u, &mut s);
            refresh_dl(&u, &s);
            let n = s.versions.len();
            u.set_toast_text(SharedString::from(format!("已扫描到 {n} 个版本")));
            u.set_show_toast(true);
        });
    }

    // 切换游戏根目录
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_switch_root(move |id| {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            if cfg.active_root == id.as_str() {
                return;
            }
            if cfg.root_by_id(id.as_str()).is_none() {
                return;
            }
            let pid = id.to_string();
            cfg.active_root = pid.clone();
            let label = cfg
                .root_by_id(&pid)
                .map(|r| r.name.clone())
                .unwrap_or_default();
            if let Err(e) = cfg.save() {
                u.set_toast_text(SharedString::from(format!("保存配置失败：{e}")));
                u.set_show_toast(true);
                return;
            }
            paths::set_game_root(&cfg.active_root_path().to_string_lossy());
            paths::set_cache_dir(&cfg.cache_dir);
            let _ = paths::ensure_dirs();
            {
                let mut s = st.borrow_mut();
                s.sel = None;
                rescan_into(&u, &mut s);
                refresh_dl(&u, &s);
            }
            let gr = paths::game_dir();
            u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
            u.set_root_name(SharedString::from(root_name_of(&cfg, &gr)));
            u.set_game_path(SharedString::from(gr.to_string_lossy().to_string()));
            clear_sel(&u);
            u.set_toast_text(SharedString::from(format!("已切换到 {label}")));
            u.set_show_toast(true);
        });
    }

    // 打开目录 / 配置文件
    {
        let u = ui.as_weak();
        ui.on_open_dir(move |kind| {
            let Some(u) = u.upgrade() else { return };
            match kind {
                0 => {
                    let n = u.get_sel_name().to_string();
                    if n.trim().is_empty() || n == "未选择版本" {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    open_path(&paths::versions_dir().join(n), false);
                }
                1 => open_path(&paths::game_dir(), false),
                2 => open_path(&paths::logs_dir(), false),
                // 3 mods / 4 saves / 5 screenshots：都在实例目录下（按是否版本隔离取根）
                3 | 4 | 5 => {
                    let n = u.get_sel_name().to_string();
                    if n.trim().is_empty() || n == "未选择版本" {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    let cfg = settings::Settings::load();
                    let base = paths::instance_dir(&n, cfg.version_isolation);
                    let sub = match kind {
                        3 => "mods",
                        4 => "saves",
                        _ => "screenshots",
                    };
                    open_path(&base.join(sub), false);
                }
                _ => open_path(&paths::config_path(), true),
            }
        });
    }

    // 切换账号
    {
        let u = ui.as_weak();
        ui.on_select_account(move |i| {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            if i < 0 || (i as usize) >= cfg.accounts.len() {
                return;
            }
            cfg.selected_account = i as i64;
            if let Err(e) = cfg.save() {
                u.set_toast_text(SharedString::from(format!("保存配置失败：{e}")));
                u.set_show_toast(true);
                return;
            }
            refresh_accounts(&u, &cfg);
            let name = cfg.current_account().map(|a| a.name.clone()).unwrap_or_default();
            u.set_toast_text(SharedString::from(format!("已切换到 {name}")));
            u.set_show_toast(true);
        });
    }

    // 添加离线账号
    {
        let u = ui.as_weak();
        ui.on_add_offline(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_new_acc_name().trim().to_string();
            if name.is_empty() {
                u.set_toast_text(SharedString::from("先填一个账号名"));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            if cfg.accounts.iter().any(|a| a.name == name) {
                u.set_toast_text(SharedString::from("已有同名账号"));
                u.set_show_toast(true);
                return;
            }
            cfg.accounts.push(settings::Account::offline(&name));
            cfg.selected_account = cfg.accounts.len() as i64 - 1;
            match cfg.save() {
                Ok(_) => {
                    u.set_new_acc_name(SharedString::default());
                    refresh_accounts(&u, &cfg);
                    u.set_toast_text(SharedString::from(format!("已添加离线账号 {name}")));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }

    // 微软正版登录（设备码流程，参考 Tauri 版 ms_login_start）
    {
        let u = ui.as_weak();
        ui.on_ms_login(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_ms_busy() {
                u.set_toast_text(SharedString::from("正在等上一次授权，稍等"));
                u.set_show_toast(true);
                return;
            }
            let cfg = settings::Settings::load();
            let client_id = auth::resolve_client_id(&cfg.ms_client_id);
            u.set_ms_busy(true);
            u.set_ms_code(SharedString::default());
            u.set_ms_uri(SharedString::default());
            u.set_ms_msg(SharedString::from("正在向微软申请设备码…"));
            push_log(&u, "[Glaze] 开始微软设备码登录");

            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_ms_busy(false);
                                u.set_ms_msg(SharedString::from(format!("无法创建运行时：{e}")));
                            }
                        });
                        return;
                    }
                };
                let res = rt.block_on(async {
                    let code = auth::start_device_code(&client_id).await?;
                    let w2 = weak.clone();
                    let user_code = code.user_code.clone();
                    let uri = code.verification_uri.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = w2.upgrade() {
                            u.set_ms_code(SharedString::from(user_code.as_str()));
                            u.set_ms_uri(SharedString::from(uri.as_str()));
                            u.set_ms_msg(SharedString::from("等待浏览器中完成授权…"));
                        }
                    });
                    let (ms, refresh, exp) =
                        auth::poll_device_token(&client_id, &code.device_code, code.interval, code.expires_in)
                            .await?;
                    auth::login_with_ms(&ms, &refresh, exp).await
                });

                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_ms_busy(false);
                    match res {
                        Ok(p) => {
                            let mut cfg = settings::Settings::load();
                            let acc = settings::Account {
                                kind: "microsoft".into(),
                                name: p.name.clone(),
                                uuid: p.uuid.clone(),
                                access_token: p.access_token.clone(),
                                refresh_token: p.refresh_token.clone(),
                                expires_at: p.expires_at,
                                xuid: p.xuid.clone(),
                                skin_path: String::new(),
                                skin_url: p.skin_url.clone(),
                                skin_variant: String::new(),
                            };
                            let mut pos = None;
                            for (i, a) in cfg.accounts.iter().enumerate() {
                                if !a.uuid.is_empty() && a.uuid == acc.uuid {
                                    pos = Some(i);
                                    break;
                                }
                            }
                            match pos {
                                Some(i) => {
                                    cfg.accounts[i] = acc.clone();
                                    cfg.selected_account = i as i64;
                                }
                                None => {
                                    cfg.accounts.push(acc.clone());
                                    cfg.selected_account = cfg.accounts.len() as i64 - 1;
                                }
                            }
                            let _ = cfg.save();
                            refresh_accounts(&u, &cfg);
                            refresh_skin(&u, &cfg);
                            push_log(&u, &format!("[Glaze] 微软登录成功：{}", acc.name));
                            u.set_ms_msg(SharedString::from(format!("已登录：{}", acc.name)));
                            u.set_toast_text(SharedString::from(format!("已登录：{}", acc.name)));
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] 微软登录失败：{e}"));
                            u.set_ms_msg(SharedString::from(format!("登录失败：{e}")));
                            u.set_toast_text(SharedString::from(format!("登录失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                });
            });
        });
    }

    // 打开微软授权页
    {
        let u = ui.as_weak();
        ui.on_open_ms_url(move || {
            let Some(u) = u.upgrade() else { return };
            let url = u.get_ms_uri().to_string();
            if url.is_empty() {
                return;
            }
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", &url])
                .spawn();
        });
    }

    // 删除账号（弹窗里确认后执行）
    {
        let u = ui.as_weak();
        ui.on_confirm_acc_del(move || {
            let Some(u) = u.upgrade() else { return };
            let i = u.get_acc_del_index() as usize;
            let mut cfg = settings::Settings::load();
            if i >= cfg.accounts.len() {
                u.set_show_acc_del(false);
                return;
            }
            let removed = cfg.accounts.remove(i).name;
            let len = cfg.accounts.len() as i64;
            let pick = cfg.selected_account;
            if len == 0 {
                cfg.selected_account = 0;
            } else if pick > i as i64 {
                cfg.selected_account = pick - 1;
            } else if pick >= len {
                cfg.selected_account = len - 1;
            }
            u.set_show_acc_del(false);
            match cfg.save() {
                Ok(_) => {
                    refresh_accounts(&u, &cfg);
                    refresh_skin(&u, &cfg);
                    push_log(&u, &format!("[Glaze] 已删除账号 {removed}"));
                    u.set_toast_text(SharedString::from(format!("已删除账号 {removed}")));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }

    // 游戏目录：添加（原生选目录）
    {
        let u = ui.as_weak();
        ui.on_add_root(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，等这次装完再改游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let picked = rfd::FileDialog::new().set_title("选择游戏目录（.minecraft 或整合包根目录）").pick_folder();
            let Some(dir) = picked else { return };
            let raw = dir.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            if cfg.game_roots.iter().any(|r| r.path.eq_ignore_ascii_case(&raw)) {
                u.set_toast_text(SharedString::from("这个目录已经添加过了"));
                u.set_show_toast(true);
                return;
            }
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "游戏目录".into());
            let id = format!(
                "r{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            );
            cfg.game_roots.push(settings::GameRoot { id, name: name.clone(), path: raw });
            match cfg.save() {
                Ok(_) => {
                    u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
                    push_log(&u, &format!("[Glaze] 已添加游戏目录 {name}"));
                    u.set_toast_text(SharedString::from(format!("已添加目录 {name}")));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }

    // 游戏目录：移除
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_remove_root(move |id| {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，等这次装完再改游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            if cfg.game_roots.len() <= 1 {
                u.set_toast_text(SharedString::from("至少要保留一个游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let id = id.to_string();
            let Some(pos) = cfg.game_roots.iter().position(|r| r.id == id) else { return };
            let removed = cfg.game_roots.remove(pos).name;
            if cfg.active_root == id {
                cfg.active_root = cfg.game_roots[0].id.clone();
                let path = cfg.active_root_path();
                paths::set_game_root(&path.to_string_lossy());
                let _ = paths::ensure_dirs();
            }
            match cfg.save() {
                Ok(_) => {
                    let gr = paths::game_dir();
                    u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
                    u.set_root_name(SharedString::from(root_name_of(&cfg, &gr)));
                    u.set_game_path(SharedString::from(gr.to_string_lossy().to_string()));
                    {
                        let mut s = st.borrow_mut();
                        s.root = gr.clone();
                        s.sel = None;
                        rescan_into(&u, &mut s);
                    }
                    push_log(&u, &format!("[Glaze] 已移除游戏目录 {removed}"));
                    u.set_toast_text(SharedString::from(format!("已移除目录 {removed}")));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }

    // 缓存目录
    {
        let u = ui.as_weak();
        ui.on_pick_cache(move || {
            let Some(u) = u.upgrade() else { return };
            let picked = rfd::FileDialog::new().set_title("选择缓存目录").pick_folder();
            let Some(dir) = picked else { return };
            let raw = dir.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            cfg.cache_dir = raw.clone();
            match cfg.save() {
                Ok(_) => {
                    paths::set_cache_dir(&raw);
                    let _ = paths::ensure_dirs();
                    u.set_cfg_cache(SharedString::from(raw.as_str()));
                    u.set_toast_text(SharedString::from("缓存目录已切换"));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }
    {
        let u = ui.as_weak();
        ui.on_reset_cache(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            cfg.cache_dir = String::new();
            let _ = cfg.save();
            paths::set_cache_dir("");
            let _ = paths::ensure_dirs();
            u.set_cfg_cache(SharedString::default());
            u.set_toast_text(SharedString::from("缓存目录已恢复默认"));
            u.set_show_toast(true);
        });
    }

    // Java 手动指定
    {
        let u = ui.as_weak();
        ui.on_pick_java(move || {
            let Some(u) = u.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .set_title("选择 java.exe")
                .add_filter("Java 可执行文件", &["exe"])
                .pick_file();
            let Some(p) = picked else { return };
            let raw = p.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            cfg.java_path = raw.clone();
            match cfg.save() {
                Ok(_) => {
                    u.set_cfg_java(SharedString::from(raw.as_str()));
                    let javas = java::detect(&raw);
                    u.set_java_items(ModelRc::new(VecModel::from(java_rows(&javas))));
                    u.set_java_hint(SharedString::from("已手动指定 Java，启动时会优先用它。"));
                    u.set_toast_text(SharedString::from("Java 路径已保存"));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }
    {
        let u = ui.as_weak();
        ui.on_reset_java(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            cfg.java_path = String::new();
            let _ = cfg.save();
            u.set_cfg_java(SharedString::default());
            let javas = java::detect("");
            u.set_java_items(ModelRc::new(VecModel::from(java_rows(&javas))));
            u.set_java_hint(SharedString::from(if javas.is_empty() {
                "没找到可用的 Java，可以在上面手动指定 java.exe。"
            } else {
                "以下 Java 由注册表、常见安装目录与配置扫描得到。"
            }));
            u.set_toast_text(SharedString::from("已恢复自动检测 Java"));
            u.set_show_toast(true);
        });
    }

    // 版本管理：重命名 / 改备注（同一个输入弹窗，按 edit-mode 分流）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_edit_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            let mode = u.get_edit_mode();
            let val = u.get_edit_value().trim().to_string();
            // mode 2 是给游戏目录改名，不依赖版本选中
            if mode == 2 {
                let id = u.get_edit_root_id().to_string();
                let mut cfg = settings::Settings::load();
                if val.is_empty() {
                    u.set_toast_text(SharedString::from("名字不能为空"));
                    u.set_show_toast(true);
                    return;
                }
                let Some(root) = cfg.game_roots.iter_mut().find(|r| r.id == id) else {
                    u.set_show_edit(false);
                    u.set_toast_text(SharedString::from("目录已经不存在了"));
                    u.set_show_toast(true);
                    return;
                };
                root.name = val.clone();
                match cfg.save() {
                    Ok(_) => {
                        u.set_show_edit(false);
                        u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
                        let gr = paths::game_dir();
                        u.set_root_name(SharedString::from(root_name_of(&cfg, &gr)));
                        u.set_toast_text(SharedString::from(format!("目录已改名为 {val}")));
                    }
                    Err(e) => {
                        u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                    }
                }
                u.set_show_toast(true);
                return;
            }
            let cur = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = cur else {
                u.set_show_edit(false);
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            if mode == 0 {
                if val == name {
                    u.set_show_edit(false);
                    return;
                }
                if let Err(e) = mc::install::validate_name(&val) {
                    u.set_toast_text(SharedString::from(e));
                    u.set_show_toast(true);
                    return;
                }
                if paths::versions_dir().join(&val).exists() {
                    u.set_toast_text(SharedString::from("同名版本已存在"));
                    u.set_show_toast(true);
                    return;
                }
                match mc::install::rename_version(&name, &val) {
                    Ok(_) => {
                        // last_version 跟着改，免得下次启动指向旧名
                        let mut cfg = settings::Settings::load();
                        if cfg.last_version == name {
                            cfg.last_version = val.clone();
                            let _ = cfg.save();
                        }
                        u.set_show_edit(false);
                        u.invoke_rescan();
                        u.invoke_select_version(SharedString::from(val.as_str()));
                        u.set_toast_text(SharedString::from(format!("已重命名为 {val}")));
                        push_log(&u, &format!("[Glaze] 版本 {name} 重命名为 {val}"));
                    }
                    Err(e) => {
                        u.set_toast_text(SharedString::from(format!("重命名失败：{e}")));
                    }
                }
            } else {
                match mc::install::set_note(&name, &val) {
                    Ok(_) => {
                        u.set_show_edit(false);
                        u.set_sel_note(SharedString::from(val.as_str()));
                        u.invoke_rescan();
                        u.invoke_select_version(SharedString::from(name.as_str()));
                        u.set_toast_text(SharedString::from("备注已保存"));
                    }
                    Err(e) => {
                        u.set_toast_text(SharedString::from(format!("保存备注失败：{e}")));
                    }
                }
            }
            u.set_show_toast(true);
        });
    }

    // 版本管理：重装修复（缺什么补什么）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_repair_version(move || {
            let Some(u) = u.upgrade() else { return };
            let cur = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = cur else {
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            if !paths::versions_dir().join(&name).join(format!("{name}.json")).exists() {
                u.set_toast_text(SharedString::from(format!("找不到版本 {name}")));
                u.set_show_toast(true);
                return;
            }
            u.set_install_busy(true);
            u.set_install_id(SharedString::from(name.as_str()));
            u.set_install_stage(SharedString::from("准备补全"));
            u.set_install_prog(0.0);
            u.set_install_speed(SharedString::from(""));
            push_log(&u, &format!("[Glaze] 开始修复 {name}"));

            let cfg = settings::Settings::load();
            let weak = u.as_weak();
            let emitter = make_progress_emitter(weak.clone());
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_install_busy(false);
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
                            }
                        });
                        return;
                    }
                };
                let prog = net::Progress::new("准备补全");
                *install_slot().lock().unwrap() = Some(prog.clone());
                let res = rt.block_on(mc::install::install(Some(&emitter), &cfg, &name, &name, &prog));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_install_busy(false);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {name} 修复完成"));
                            u.set_toast_text(SharedString::from(format!("{name} 修复完成")));
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] {name} 修复失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("修复失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                    u.invoke_rescan();
                });
            });
        });
    }

    // 加载器：打开弹窗（按当前选中版本的原版号取可装版本）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_loader(move || {
            let Some(u) = u.upgrade() else { return };
            let mc = {
                let s = st.borrow();
                s.sel
                    .and_then(|i| s.versions.get(i).map(|v| v.mc.clone()))
                    .unwrap_or_default()
            };
            if mc.trim().is_empty() {
                u.set_toast_text(SharedString::from("这个版本没有记录原版号，换一个再试"));
                u.set_show_toast(true);
                return;
            }
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            u.set_loader_mc(SharedString::from(mc.as_str()));
            u.set_loader_kind(0);
            u.set_loader_versions(slint::ModelRc::new(slint::VecModel::<SharedString>::from(Vec::new())));
            u.set_loader_ver(SharedString::default());
            u.set_show_loader(true);
            u.invoke_loader_kind_set(0);
        });
    }

    // 加载器：切换类型 → 拉取版本列表
    {
        let u = ui.as_weak();
        ui.on_loader_kind_set(move |idx: i32| {
            let Some(u) = u.upgrade() else { return };
            let kind = match idx {
                1 => mc::loader::Kind::Forge,
                2 => mc::loader::Kind::NeoForge,
                3 => mc::loader::Kind::Quilt,
                _ => mc::loader::Kind::Fabric,
            };
            let mc_ver = u.get_loader_mc().to_string();
            if mc_ver.trim().is_empty() {
                return;
            }
            u.set_loader_kind(idx);
            u.set_loader_versions(slint::ModelRc::new(slint::VecModel::<SharedString>::from(Vec::new())));
            u.set_loader_ver(SharedString::default());
            u.set_loader_msg(SharedString::from(format!(
                "正在获取 {} 支持 Minecraft {} 的版本…",
                kind.label(),
                mc_ver
            )));

            let cfg = settings::Settings::load();
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_loader_msg(SharedString::from(format!("无法创建运行时：{e}")));
                            }
                        });
                        return;
                    }
                };
                let mirror = net::Mirror::from_settings(&cfg);
                let res = rt.block_on(mc::loader::versions(&mirror, kind, &mc_ver));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    // 期间换了类型/版本就丢弃这次结果
                    if u.get_loader_kind() != idx || u.get_loader_mc().to_string() != mc_ver {
                        return;
                    }
                    match res {
                        Ok(list) if !list.is_empty() => {
                            let n = list.len();
                            let first = list[0].clone();
                            let items: Vec<SharedString> =
                                list.into_iter().map(SharedString::from).collect();
                            u.set_loader_versions(slint::ModelRc::new(
                                slint::VecModel::<SharedString>::from(items),
                            ));
                            u.set_loader_ver(SharedString::from(first.as_str()));
                            u.set_loader_msg(SharedString::from(format!(
                                "{} 个可用版本（{kind_label}，最新在上）",
                                n,
                                kind_label = kind.label()
                            )));
                        }
                        Ok(_) => u.set_loader_msg(SharedString::from(format!(
                            "{} 没有支持 Minecraft {mc_ver} 的版本",
                            kind.label()
                        ))),
                        Err(e) => u.set_loader_msg(SharedString::from(format!("获取失败：{e}"))),
                    }
                });
            });
        });
    }

    // 加载器：开始安装
    {
        let u = ui.as_weak();
        ui.on_loader_install(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            let mc_ver = u.get_loader_mc().to_string();
            let ver = u.get_loader_ver().to_string();
            let kind = match u.get_loader_kind() {
                1 => mc::loader::Kind::Forge,
                2 => mc::loader::Kind::NeoForge,
                3 => mc::loader::Kind::Quilt,
                _ => mc::loader::Kind::Fabric,
            };
            if ver.trim().is_empty() {
                u.set_loader_msg(SharedString::from("先在上面选一个加载器版本"));
                return;
            }
            let name = mc::loader::default_name(&mc_ver, kind, &ver);
            u.set_show_loader(false);
            u.set_install_busy(true);
            u.set_install_id(SharedString::from(name.as_str()));
            u.set_install_stage(SharedString::from("准备安装加载器"));
            u.set_install_prog(0.0);
            u.set_install_speed(SharedString::from(""));
            push_log(
                &u,
                &format!("[Glaze] 开始安装 {} {}（Minecraft {}）", kind.label(), ver, mc_ver),
            );

            let cfg = settings::Settings::load();
            let weak = u.as_weak();
            let emitter = make_progress_emitter(weak.clone());
            let name2 = name.clone();
            let fresh = !paths::versions_dir().join(&name).exists();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_install_busy(false);
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
                            }
                        });
                        return;
                    }
                };
                let prog = net::Progress::new("准备安装加载器");
                *install_slot().lock().unwrap() = Some(prog.clone());
                let res = rt.block_on(mc::loader::install(
                    Some(&emitter),
                    &cfg,
                    kind,
                    &mc_ver,
                    &ver,
                    &name2,
                    &prog,
                ));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_install_busy(false);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {name2} 安装完成"));
                            u.set_toast_text(SharedString::from(format!("{name2} 安装完成")));
                            u.set_show_toast(true);
                            u.invoke_rescan();
                            u.invoke_select_version(SharedString::from(name2.as_str()));
                        }
                        Err(e) => {
                            if e.contains("取消") && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&name2));
                            }
                            push_log(&u, &format!("[Glaze] {name2} 安装失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("安装失败：{e}")));
                            u.set_show_toast(true);
                        }
                    }
                });
            });
        });
    }

    // 下载页安装：打开（默认名，重复安装自动加序号）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_install(move |mc_id| {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            st.borrow_mut().ip_edited = false;
            let mc_id = mc_id.to_string();
            let name = suggest_name(&mc_id);
            u.set_ip_mc(SharedString::from(mc_id.as_str()));
            u.set_ip_name(SharedString::from(name.as_str()));
            u.set_ip_kind(0);
            u.set_ip_vers(slint::ModelRc::new(slint::VecModel::<SharedString>::from(
                Vec::new(),
            )));
            u.set_ip_ver(SharedString::default());
            u.set_ip_msg(SharedString::default());
            u.set_ip_tip(SharedString::from(format!(
                "安装位置：{}",
                paths::versions_dir().join(&name).to_string_lossy()
            )));
            u.set_show_install(true);
        });
    }

    // 下载页安装：选加载器类型
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_install_kind_set(move |idx: i32| {
            let Some(u) = u.upgrade() else { return };
            let edited = st.borrow().ip_edited;
            let mc_id = u.get_ip_mc().to_string();
            u.set_ip_kind(idx);
            u.set_ip_ver(SharedString::default());
            u.set_ip_vers(slint::ModelRc::new(slint::VecModel::<SharedString>::from(
                Vec::new(),
            )));
            if idx == 0 {
                u.set_ip_msg(SharedString::default());
                if !edited {
                    let name = suggest_name(&mc_id);
                    u.set_ip_name(SharedString::from(name.as_str()));
                    u.set_ip_tip(SharedString::from(format!(
                        "安装位置：{}",
                        paths::versions_dir().join(&name).to_string_lossy()
                    )));
                }
                return;
            }
            let kind = kind_of(idx);
            u.set_ip_msg(SharedString::from(format!(
                "正在获取 {} 支持 Minecraft {} 的版本…",
                kind.label(),
                mc_id
            )));
            let cfg = settings::Settings::load();
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_ip_msg(SharedString::from(format!("无法创建运行时：{e}")));
                            }
                        });
                        return;
                    }
                };
                let mirror = net::Mirror::from_settings(&cfg);
                let res = rt.block_on(mc::loader::versions(&mirror, kind, &mc_id));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if u.get_ip_kind() != idx || u.get_ip_mc().to_string() != mc_id {
                        return;
                    }
                    match res {
                        Ok(list) if !list.is_empty() => {
                            let n = list.len();
                            let first = list[0].clone();
                            let items: Vec<SharedString> =
                                list.into_iter().map(SharedString::from).collect();
                            u.set_ip_vers(slint::ModelRc::new(
                                slint::VecModel::<SharedString>::from(items),
                            ));
                            u.set_ip_ver(SharedString::from(first.as_str()));
                            u.set_ip_msg(SharedString::from(format!(
                                "{} 个可用版本（{}，最新在上）",
                                n,
                                kind.label()
                            )));
                            if !edited {
                                let n2 = suggest_name(&mc::loader::default_name(&mc_id, kind, &first));
                                u.set_ip_name(SharedString::from(n2.as_str()));
                                u.set_ip_tip(SharedString::from(format!(
                                    "安装位置：{}",
                                    paths::versions_dir().join(&n2).to_string_lossy()
                                )));
                            }
                        }
                        Ok(_) => u.set_ip_msg(SharedString::from(format!(
                            "{} 没有支持 Minecraft {mc_id} 的版本",
                            kind.label()
                        ))),
                        Err(e) => u.set_ip_msg(SharedString::from(format!("获取失败：{e}"))),
                    }
                });
            });
        });
    }

    // 下载页安装：选加载器版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_install_ver_set(move |ver| {
            let Some(u) = u.upgrade() else { return };
            if st.borrow().ip_edited {
                u.set_ip_ver(ver);
                return;
            }
            let mc_id = u.get_ip_mc().to_string();
            let kind = kind_of(u.get_ip_kind());
            u.set_ip_ver(ver.clone());
            let base = mc::loader::default_name(&mc_id, kind, &ver);
            let name = suggest_name(&base);
            u.set_ip_name(SharedString::from(name.as_str()));
            u.set_ip_tip(SharedString::from(format!(
                "安装位置：{}",
                paths::versions_dir().join(&name).to_string_lossy()
            )));
        });
    }

    // 下载页安装：用户改了实例名
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_install_name_set(move |name| {
            let Some(u) = u.upgrade() else { return };
            st.borrow_mut().ip_edited = true;
            u.set_ip_name(name.clone());
            u.set_ip_tip(SharedString::from(format!(
                "安装位置：{}",
                paths::versions_dir()
                    .join(name.to_string())
                    .to_string_lossy()
            )));
        });
    }

    // 下载页安装：开始
    {
        let u = ui.as_weak();
        ui.on_install_start(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            let mc_id = u.get_ip_mc().to_string();
            let name = u.get_ip_name().trim().to_string();
            let kind_i = u.get_ip_kind();
            let ver = u.get_ip_ver().to_string();
            if name.is_empty() {
                u.set_ip_msg(SharedString::from("实例名不能为空"));
                return;
            }
            if let Err(e) = mc::install::validate_name(&name) {
                u.set_ip_msg(SharedString::from(e));
                return;
            }
            if paths::versions_dir().join(&name).exists() {
                u.set_ip_msg(SharedString::from(format!("已经有叫「{name}」的实例了，换个名字")));
                return;
            }
            if kind_i != 0 && ver.trim().is_empty() {
                u.set_ip_msg(SharedString::from("先选一个加载器版本"));
                return;
            }
            let kind = kind_of(kind_i);
            u.set_show_install(false);
            u.set_install_busy(true);
            u.set_install_id(SharedString::from(name.as_str()));
            u.set_install_stage(SharedString::from(if kind_i == 0 {
                format!("准备安装 {name}")
            } else {
                format!("准备安装 {} {}", kind.label(), ver)
            }));
            u.set_install_prog(0.0);
            u.set_install_speed(SharedString::from(""));
            push_log(
                &u,
                &format!("[Glaze] 开始安装 {name}（Minecraft {mc_id}）"),
            );

            let cfg = settings::Settings::load();
            let weak = u.as_weak();
            let emitter = make_progress_emitter(weak.clone());
            let fresh = true; // 上面已确认目录不存在
            let name2 = name.clone();
            let mc2 = mc_id.clone();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_install_busy(false);
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
                            }
                        });
                        return;
                    }
                };
                let prog = net::Progress::new("准备中");
                *install_slot().lock().unwrap() = Some(prog.clone());
                let res = if kind_i == 0 {
                    rt.block_on(mc::install::install(
                        Some(&emitter),
                        &cfg,
                        &mc2,
                        &name2,
                        &prog,
                    ))
                    .map(|_| ())
                } else {
                    rt.block_on(mc::loader::install(
                        Some(&emitter),
                        &cfg,
                        kind,
                        &mc2,
                        &ver,
                        &name2,
                        &prog,
                    ))
                    .map(|_| ())
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_install_busy(false);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {name2} 安装完成"));
                            u.set_toast_text(SharedString::from(format!("{name2} 安装完成")));
                            u.set_show_toast(true);
                            u.invoke_rescan();
                            u.invoke_select_version(SharedString::from(name2.as_str()));
                        }
                        Err(e) => {
                            if e.contains("取消") && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&name2));
                            }
                            push_log(&u, &format!("[Glaze] {name2} 安装失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("安装失败：{e}")));
                            u.set_show_toast(true);
                        }
                    }
                });
            });
        });
    }

    // 实例设置：打开（读该版本的覆盖项）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_ins(move || {
            let Some(u) = u.upgrade() else { return };
            let name = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = name else {
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            let ins = instance::load(&name);
            let g = settings::Settings::load();
            u.set_ins_name(SharedString::from(name.as_str()));
            u.set_ins_mem(SharedString::from(
                ins.memory_mb.map(|v| v.to_string()).unwrap_or_default(),
            ));
            u.set_ins_jvm(SharedString::from(ins.jvm_args.clone().unwrap_or_default()));
            u.set_ins_java(SharedString::from(ins.java_path.clone().unwrap_or_default()));
            u.set_ins_w(SharedString::from(
                ins.width.map(|v| v.to_string()).unwrap_or_default(),
            ));
            u.set_ins_h(SharedString::from(
                ins.height.map(|v| v.to_string()).unwrap_or_default(),
            ));
            u.set_ins_fullscreen(ins.fullscreen.unwrap_or(false));
            let global = if g.auto_memory {
                format!("全局：自动（目标 {} MB）", g.memory_mb)
            } else {
                format!("全局：固定 {} MB", g.memory_mb)
            };
            u.set_ins_hint(SharedString::from(format!(
                "{global} · 改完点保存，只影响这个版本"
            )));
            u.set_show_ins(true);
        });
    }

    // 实例设置：保存
    {
        let u = ui.as_weak();
        ui.on_save_ins(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_ins_name().to_string();
            if name.trim().is_empty() {
                u.set_show_ins(false);
                return;
            }
            let num = |t: SharedString, label: &str| -> Result<Option<u32>, String> {
                let t = t.trim().to_string();
                if t.is_empty() {
                    return Ok(None);
                }
                t.parse::<u32>()
                    .map(Some)
                    .map_err(|_| format!("{label}要填数字，收到「{t}」"))
            };
            let mem = match num(u.get_ins_mem(), "内存") {
                Ok(v) => v,
                Err(e) => {
                    u.set_ins_hint(SharedString::from(e));
                    return;
                }
            };
            let w = match num(u.get_ins_w(), "窗口宽度") {
                Ok(v) => v,
                Err(e) => {
                    u.set_ins_hint(SharedString::from(e));
                    return;
                }
            };
            let h = match num(u.get_ins_h(), "窗口高度") {
                Ok(v) => v,
                Err(e) => {
                    u.set_ins_hint(SharedString::from(e));
                    return;
                }
            };
            let jvm = u.get_ins_jvm().trim().to_string();
            let java = u.get_ins_java().trim().to_string();
            let ins = instance::InstanceSettings {
                schema: 1,
                memory_mb: mem,
                // 填了具体内存就关掉"自动内存"，否则自动模式会覆盖这个值
                auto_memory: if mem.is_some() { Some(false) } else { None },
                optimize_jvm: None,
                jvm_args: if jvm.is_empty() { None } else { Some(jvm) },
                java_path: if java.is_empty() { None } else { Some(java) },
                width: w,
                height: h,
                fullscreen: if u.get_ins_fullscreen() { Some(true) } else { None },
            };
            match instance::save(&name, &ins) {
                Ok(_) => {
                    u.set_show_ins(false);
                    push_log(&u, &format!("[Glaze] 已保存 {name} 的实例设置"));
                    u.set_toast_text(SharedString::from(format!("已保存 {name} 的实例设置")));
                }
                Err(e) => u.set_ins_hint(SharedString::from(format!("保存失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    }

    // 实例设置：清除覆盖
    {
        let u = ui.as_weak();
        ui.on_clear_ins(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_ins_name().to_string();
            if name.trim().is_empty() {
                u.set_show_ins(false);
                return;
            }
            match instance::save(&name, &instance::InstanceSettings::default()) {
                Ok(_) => {
                    u.set_show_ins(false);
                    push_log(&u, &format!("[Glaze] 已清除 {name} 的实例设置"));
                    u.set_toast_text(SharedString::from(format!("{name} 已回到跟随全局")));
                }
                Err(e) => u.set_ins_hint(SharedString::from(format!("清除失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    }

    // 实例设置：指定 Java
    {
        let u = ui.as_weak();
        ui.on_pick_ins_java(move || {
            let Some(u) = u.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .set_title("选择 java.exe")
                .add_filter("Java 可执行文件", &["exe"])
                .pick_file();
            if let Some(p) = picked {
                u.set_ins_java(SharedString::from(p.to_string_lossy().to_string()));
            }
        });
    }

    // 取消当前安装
    {
        let u = ui.as_weak();
        ui.on_cancel_install(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_install_busy() {
                u.set_toast_text(SharedString::from("当前没有正在跑的安装"));
                u.set_show_toast(true);
                return;
            }
            let hit = {
                let slot = install_slot().lock().ok();
                let p = slot.as_ref().and_then(|s| s.as_ref().cloned());
                match p {
                    Some(p) => {
                        p.cancel
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        true
                    }
                    None => false,
                }
            };
            if hit {
                u.set_install_stage(SharedString::from("正在取消…"));
                push_log(&u, "[Glaze] 已请求取消安装");
                u.set_toast_text(SharedString::from("正在取消安装…"));
            } else {
                u.set_toast_text(SharedString::from("当前没有正在跑的安装"));
            }
            u.set_show_toast(true);
        });
    }

    // 版本管理：删除版本目录
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_delete_version(move || {
            let Some(u) = u.upgrade() else { return };
            let cur = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = cur else {
                u.set_show_del(false);
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            if !paths::versions_dir().join(&name).join(format!("{name}.json")).exists() {
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(format!("找不到版本 {name}")));
                u.set_show_toast(true);
                return;
            }
            match mc::install::delete_version(&name) {
                Ok(_) => {
                    u.set_show_del(false);
                    {
                        let mut s = st.borrow_mut();
                        s.sel = None;
                    }
                    clear_sel(&u);
                    u.invoke_rescan();
                    push_log(&u, &format!("[Glaze] 已删除版本 {name}"));
                    u.set_toast_text(SharedString::from(format!("已删除 {name}")));
                }
                Err(e) => {
                    u.set_show_del(false);
                    u.set_toast_text(SharedString::from(format!("删除失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }
    // 安装原版版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_install_version(move |id| {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            let id = id.to_string();
            {
                let mut s = st.borrow_mut();
                s.dl_filter = u.get_dl_filter().to_string();
                s.dl_search = u.get_dl_search().to_lowercase();
                let filter = s.dl_filter.clone();
                let q = s.dl_search.clone();
                let items = dl_items(&s, &filter, &q);
                u.set_dl_items(ModelRc::new(VecModel::from(items)));
            }
            u.set_install_busy(true);
            u.set_install_id(SharedString::from(id.as_str()));
            u.set_install_stage(SharedString::from("准备中"));
            u.set_install_prog(0.0);
            u.set_install_speed(SharedString::from(""));
            push_log(&u, &format!("[Glaze] 开始安装 {id}"));

            let cfg = settings::Settings::load();
            let weak = u.as_weak();
            let emitter = make_progress_emitter(weak.clone());
            let fresh = !paths::versions_dir().join(&id).exists();
            let id2 = id.clone();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_install_busy(false);
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
                            }
                        });
                        return;
                    }
                };
                let prog = net::Progress::new("准备中");
                *install_slot().lock().unwrap() = Some(prog.clone());
                let res = rt.block_on(mc::install::install(Some(&emitter), &cfg, &id, &id, &prog));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_install_busy(false);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {id} 安装完成"));
                            u.set_toast_text(SharedString::from(format!("{id} 安装完成")));
                        }
                        Err(e) => {
                            // 取消后如果这个版本目录原本不存在，清掉半成品
                            if e.contains("取消") && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&id2));
                            }
                            push_log(&u, &format!("[Glaze] {id} 安装失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("安装失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                    u.invoke_rescan();
                });
            });
        });
    }

    // 导入 .mrpack
    {
        let u = ui.as_weak();
        ui.on_pick_pack(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，先等它完成"));
                u.set_show_toast(true);
                return;
            }
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .add_filter("Modrinth 整合包", &["mrpack"])
                    .pick_file();
                let Some(path) = picked else { return };
                let _ = slint::invoke_from_event_loop({
                    let w = weak.clone();
                    let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                    move || {
                        if let Some(u) = w.upgrade() {
                            u.set_install_busy(true);
                            u.set_install_stage(SharedString::from("读取整合包"));
                            u.set_install_id(SharedString::from(name.clone()));
                        }
                    }
                });
                let cfg = settings::Settings::load();
                let emitter = make_progress_emitter(weak.clone());
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(_) => return,
                };
                let prog = net::Progress::new("读取整合包");
                *install_slot().lock().unwrap() = Some(prog.clone());
                let res = rt.block_on(mc::modpack::import(&emitter, &cfg, &path, "", &prog));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_install_busy(false);
                    match res {
                        Ok(r) => {
                            push_log(&u, &format!("[Glaze] 整合包导入完成：{}", r.name));
                            u.set_toast_text(SharedString::from(format!("已导入 {}", r.name)));
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] 整合包导入失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("导入失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                    u.invoke_rescan();
                });
            });
        });
    }

    // 换肤：选 PNG
    {
        let u = ui.as_weak();
        ui.on_pick_skin(move || {
            let Some(u) = u.upgrade() else { return };
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .add_filter("PNG 皮肤", &["png"])
                    .pick_file();
                let Some(src) = picked else { return };
                let bytes = std::fs::read(&src).unwrap_or_default();
                let is_png = bytes.len() > 8 && &bytes[1..4] == b"PNG";
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if !is_png {
                        u.set_toast_text(SharedString::from("不是有效的 PNG"));
                        u.set_show_toast(true);
                        return;
                    }
                    let mut cfg = settings::Settings::load();
                    let idx = cfg.selected_account;
                    if idx < 0 || idx as usize >= cfg.accounts.len() {
                        u.set_toast_text(SharedString::from("先选一个账号"));
                        u.set_show_toast(true);
                        return;
                    }
                    let dir = paths::root().join("skins");
                    let _ = std::fs::create_dir_all(&dir);
                    let fname = format!("{}.png", sanitize_name(&cfg.accounts[idx as usize].name));
                    let dst = dir.join(fname);
                    if let Err(e) = std::fs::write(&dst, &bytes) {
                        u.set_toast_text(SharedString::from(format!("写入皮肤失败：{e}")));
                        u.set_show_toast(true);
                        return;
                    }
                    cfg.accounts[idx as usize].skin_path = dst.to_string_lossy().to_string();
                    cfg.accounts[idx as usize].skin_url.clear();
                    // 新图还没上传，模型等本地判定/上传结果再填
                    cfg.accounts[idx as usize].skin_variant.clear();
                    match cfg.save() {
                        Ok(_) => {
                            refresh_skin(&u, &cfg);
                            // 选完就自动传，不再单独给上传按钮
                            start_skin_upload(&u);
                        }
                        Err(e) => {
                            u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                            u.set_show_toast(true);
                        }
                    }
                });
            });
        });
    }


    // 换肤：清除
    {
        let u = ui.as_weak();
        ui.on_clear_skin(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            let idx = cfg.selected_account;
            if idx < 0 || idx as usize >= cfg.accounts.len() {
                return;
            }
            let p = cfg.accounts[idx as usize].skin_path.clone();
            if !p.is_empty() {
                let _ = std::fs::remove_file(&p);
            }
            cfg.accounts[idx as usize].skin_path.clear();
            cfg.accounts[idx as usize].skin_url.clear();
            cfg.accounts[idx as usize].skin_variant.clear();
            match cfg.save() {
                Ok(_) => {
                    refresh_skin(&u, &cfg);
                    u.set_toast_text(SharedString::from("已清除本地皮肤"));
                }
                Err(e) => u.set_toast_text(SharedString::from(format!("保存失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    }
    // 窗口按钮
    {
        let u = ui.as_weak();
        ui.on_minimize(move || {
            if let Some(u) = u.upgrade() {
                u.window().set_minimized(true);
            }
        });
    }
    {
        let u = ui.as_weak();
        ui.on_toggle_max(move || {
            if let Some(u) = u.upgrade() {
                let w = u.window();
                let m = w.is_maximized();
                w.set_maximized(!m);
            }
        });
    }
    {
        let u = ui.as_weak();
        ui.on_quit(move || {
            if let Some(u) = u.upgrade() {
                let _ = u.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    // 账号弹窗
    {
        let u = ui.as_weak();
        ui.on_open_account(move || {
            if let Some(u) = u.upgrade() {
                u.set_show_account(true);
            }
        });
    }

    // 启动（真实流程）
    {
        let u = ui.as_weak();
        ui.on_launch(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_sel_name().to_string();
            if name.is_empty() || name == "未选择版本" {
                u.set_toast_text(SharedString::from("先从左侧选一个版本"));
                u.set_show_toast(true);
                return;
            }
            if u.get_game_running() {
                u.set_toast_text(SharedString::from("游戏已经在运行了"));
                u.set_show_toast(true);
                return;
            }
            u.set_launching(true);
            u.set_launch_prog(0.02);
            u.set_launch_stage(SharedString::from("正在准备 Java 与启动参数…"));
            push_log(&u, &format!("[Glaze] 准备启动 {name}"));
            if let Ok(mut g) = LAST_EXIT.lock() {
                *g = None;
            }

            let weak = u.as_weak();
            let emitter = make_emitter(weak.clone());
            let ver = SharedString::from(name.as_str());
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_launching(false);
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
                            }
                        });
                        return;
                    }
                };
                let settings = instance::effective(&settings::Settings::load(), &name);
                let account = pick_account(&settings);
                let res = rt.block_on(mc::launch::launch(Some(emitter), &settings, &account, &name));
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = weak.upgrade() {
                        u.set_launching(false);
                        match res {
                            Ok(r) => {
                                // 进程可能已经崩了（依赖冲突、缺文件），退出事件先到就别再画"运行中"
                                let early = LAST_EXIT.lock().ok().and_then(|g| *g);
                                eprintln!("[game] launch ok pid={} early-exit={:?}", r.pid, early);
                                if let Some(code) = early {
                                    push_log(&u, &format!("[Glaze] 游戏进程启动后立刻退出（code={code}），详情见上方日志"));
                                    u.set_toast_text(SharedString::from(format!("游戏启动后立刻退出（代码 {code}），详情看日志")));
                                    u.set_show_toast(true);
                                    return;
                                }
                                RUN_T0.store(unix_now(), std::sync::atomic::Ordering::Relaxed);
                                u.set_game_running(true);
                                u.set_game_ver(ver.clone());
                                u.set_game_pid(SharedString::from(r.pid.to_string()));
                                u.set_game_time(SharedString::from("00:00"));
                                push_log(&u, &format!("[Glaze] 已拉起游戏，pid={}", r.pid));
                                u.set_toast_text(SharedString::from("游戏已启动"));
                                u.set_show_toast(true);
                            }
                            Err(e) => {
                                push_log(&u, &format!("[Glaze] 启动失败：{e}"));
                                u.set_toast_text(SharedString::from(format!("启动失败：{e}")));
                                u.set_show_toast(true);
                            }
                        }
                    }
                });
            });
        });
    }

    // 关闭游戏
    {
        let u = ui.as_weak();
        ui.on_stop_game(move || {
            let Some(u) = u.upgrade() else { return };
            match mc::launch::stop_game() {
                Ok(_) => {
                    push_log(&u, "[Glaze] 正在关闭游戏进程…");
                    u.set_toast_text(SharedString::from("正在关闭游戏…"));
                }
                Err(e) => {
                    // 进程已经没了，只是卡片还挂着：直接清状态
                    u.set_game_running(false);
                    u.set_game_time(SharedString::from("00:00"));
                    push_log(&u, &format!("[Glaze] 关闭失败：{e}"));
                    u.set_toast_text(SharedString::from("游戏进程其实已经退出了，已清理运行状态"));
                }
            }
            u.set_show_toast(true);
        });
    }

    {
        let u = ui.as_weak();
        ui.on_cfg_changed(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            cfg.download_threads = u.get_cfg_threads().clamp(1, 64) as u32;
            cfg.auto_memory = u.get_cfg_auto_memory();
            cfg.memory_mb = u.get_cfg_memory().clamp(512, 65536) as u32;
            cfg.optimize_jvm = u.get_cfg_optimize();
            cfg.version_isolation = u.get_cfg_isolation();
            cfg.mirror = u.get_cfg_mirror().to_string();
            let mode = u.get_cfg_window_mode().to_string();
            cfg.window_mode =
                if matches!(mode.as_str(), "window" | "maximized" | "fullscreen") { mode } else { "window".into() };
            // 宽高允许手输，非法输入就保留原值；上下限防止把窗口开到屏幕外
            let num = |s: SharedString, old: u32, lo: u32, hi: u32| -> u32 {
                s.trim().parse::<i64>().ok().map(|v| v.clamp(lo as i64, hi as i64) as u32).unwrap_or(old)
            };
            cfg.width = num(u.get_cfg_win_w(), cfg.width.max(320), 320, 7680);
            cfg.height = num(u.get_cfg_win_h(), cfg.height.max(240), 240, 4320);
            match cfg.save() {
                Ok(_) => {
                    // 下载页右上角的“下载源：…”要跟着立刻变，不用重启
                    u.set_mirror_tip(SharedString::from(mirror_tip_text(&cfg.mirror)));
                    u.set_toast_text(SharedString::from("设置已保存"));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存设置失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }

    // 调试用：把当前账号皮肤的正面立绘直接落盘，方便核对 UV 与图层
    if let Ok(out) = std::env::var("GLAZE_SKIN_DUMP") {
        let cfg_dbg = settings::Settings::load();
        // GLAZE_SKIN_FILE 可以指定任意皮肤文件，省得改配置
        let path = std::env::var("GLAZE_SKIN_FILE").unwrap_or_else(|_| {
            cfg_dbg
                .current_account()
                .map(|a| a.skin_path.clone())
                .unwrap_or_default()
        });
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(s) = skin::Skin::decode(&bytes) {
                let t0 = std::time::Instant::now();
                let rendered = skin3d::render(&s, 10.0);
                eprintln!("skin3d render: {:?}", t0.elapsed());
                if let Some(p) = rendered {
                    if let Ok(f) = std::fs::File::create(&out) {
                        let mut enc = png::Encoder::new(f, p.width, p.height);
                        enc.set_color(png::ColorType::Rgba);
                        enc.set_depth(png::BitDepth::Eight);
                        if let Ok(mut w) = enc.write_header() {
                            let _ = w.write_image_data(&p.rgba);
                        }
                    }
                }
            }
        }
        std::process::exit(0);
    }
    // 调试用：不开界面，把某个版本缺的库 / 资源补齐（等价于点一次「重补」），完事直接退出
    if let Ok(id) = std::env::var("GLAZE_REPAIR") {
        let cfg = settings::Settings::load();
        let before = mc::install::missing_files(&id);
        eprintln!("[repair] {id} 缺失 {before} 项");
        if before > 0 {
            let rt = tokio::runtime::Runtime::new().expect("build runtime");
            let prog = net::Progress::new("补齐缺失文件");
            match rt.block_on(mc::install::install(None, &cfg, &id, &id, &prog)) {
                Ok(_) => eprintln!("[repair] 完成，剩余缺失 {}", mc::install::missing_files(&id)),
                Err(e) => eprintln!("[repair] 失败：{e}"),
            }
        }
        std::process::exit(0);
    }
    if let Ok(pg) = std::env::var("GLAZE_PAGE") {
        ui.set_page(pg.parse().unwrap_or(0));
    }
    if let Ok(state) = std::env::var("GLAZE_UI") {
        match state.as_str() {
            "roots" => ui.set_show_roots(true),
            "prog" => {
                // 调试用：只看下载页那条安装进度卡片（GLAZE_PROG 指定百分比）
                ui.set_page(1);
                let p: f32 = std::env::var("GLAZE_PROG")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0.42);
                ui.set_install_stage(SharedString::from("下载 Forge 安装器"));
                ui.set_install_prog(p);
                ui.set_install_busy(true);
            }
            "april" => {                // 调试用：直接看愚人节筛选下的标识
                ui.set_page(1);
                ui.invoke_dl_filter_set(SharedString::from("april_fools"));
            }
            "dlf" => {
                // 调试用：GLAZE_FILTER 指定下载页筛选（all/snapshot/april_fools/release）
                ui.set_page(1);
                let f = std::env::var("GLAZE_FILTER").unwrap_or_else(|_| "all".into());
                ui.invoke_dl_filter_set(SharedString::from(f));
            }
            "account" => ui.set_show_account(true),
            "edit" => {
                ui.set_edit_mode(0);
                ui.set_edit_title(SharedString::from("重命名版本"));
                ui.set_edit_value(SharedString::from("故宫"));
                ui.set_show_edit(true);
            }
            "del" => ui.set_show_del(true),
            "res" => {
                // 调试用：直接看资源页搜索结果（GLAZE_RES 指定关键词，GLAZE_RES_CAT 指定分类）
                ui.set_page(2);
                let q = std::env::var("GLAZE_RES").unwrap_or_else(|_| "sodium".into());
                let cat: i32 = std::env::var("GLAZE_RES_CAT")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                ui.set_res_cat(cat);
                // GLAZE_RES_SRC=1：直接切到 CurseForge 源
                if let Some(v) = std::env::var("GLAZE_RES_SRC").ok().and_then(|s| s.parse::<i32>().ok()) {
                    let w = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(200), move || {
                        if let Some(u) = w.upgrade() {
                            u.invoke_res_src_set(v);
                        }
                    });
                }
                ui.set_res_q(SharedString::from(q.as_str()));
                let w = ui.as_weak();
                slint::Timer::single_shot(Duration::from_millis(800), move || {
                    if let Some(u) = w.upgrade() {
                        u.invoke_res_search();
                    }
                });
                // GLAZE_RES_DL=1：等结果回来后自动点第一张卡的「下载」，用来验证落盘位置
                if std::env::var("GLAZE_RES_DL").is_ok() {
                    let w = ui.as_weak();
                    slint::Timer::single_shot(Duration::from_millis(4000), move || {
                        let id = {
                            let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                            store.first().map(|e| e.hit.project_id.clone())
                        };
                        if let (Some(u), Some(id)) = (w.upgrade(), id) {
                            u.invoke_res_download(SharedString::from(id.as_str()));
                        }
                    });
                }
                // GLAZE_RES_DETAIL=1：等结果回来后自动点开第一张卡，验证详情页
                // （用重复定时器轮询：CF 首次要握手 + 上游，固定延时容易抢跑）
                if std::env::var("GLAZE_RES_DETAIL").is_ok() {
                    let w = ui.as_weak();
                    // Timer 不是 Clone，靠 Box::leak 让它活到进程结束（只在调试钩子里用）
                    let t = Box::leak(Box::new(slint::Timer::default()));
                    let done = std::rc::Rc::new(std::cell::Cell::new(false));
                    let d = done.clone();
                    t.start(
                        slint::TimerMode::Repeated,
                        Duration::from_millis(500),
                        move || {
                            if d.get() {
                                return;
                            }
                            let id = {
                                let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                store.first().map(|e| e.hit.project_id.clone())
                            };
                            if let (Some(u), Some(id)) = (w.upgrade(), id) {
                                u.invoke_res_open(SharedString::from(id.as_str()));
                                d.set(true);
                            }
                        },
                    );
                }
                // GLAZE_RES_LINK=1（或 0 / 2）：详情页出来后自动点外链
                // 配 GLAZE_NO_OPEN 只看结果不开浏览器
                if let Ok(v) = std::env::var("GLAZE_RES_LINK") {
                    let kind: i32 = v.parse().unwrap_or(1);
                    let w = ui.as_weak();
                    let t = Box::leak(Box::new(slint::Timer::default()));
                    let done = std::rc::Rc::new(std::cell::Cell::new(false));
                    let d = done.clone();
                    t.start(
                        slint::TimerMode::Repeated,
                        Duration::from_millis(500),
                        move || {
                            if d.get() {
                                return;
                            }
                            if let Some(u) = w.upgrade() {
                                if u.get_res_detail().is_empty() {
                                    return;
                                }
                                u.invoke_res_link(kind);
                                d.set(true);
                            }
                        },
                    );
                }
                // GLAZE_RES_DLVER=1：详情页版本列表出来后，自动点第一行的「下载」
                if std::env::var("GLAZE_RES_DLVER").is_ok() {
                    let w = ui.as_weak();
                    let t = Box::leak(Box::new(slint::Timer::default()));
                    let done = std::rc::Rc::new(std::cell::Cell::new(false));
                    let d = done.clone();
                    t.start(
                        slint::TimerMode::Repeated,
                        Duration::from_millis(500),
                        move || {
                            if d.get() {
                                return;
                            }
                            let Some(u) = w.upgrade() else { return };
                            if u.get_res_detail().is_empty() {
                                return;
                            }
                            let n = {
                                let v = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                v.len()
                            };
                            if n == 0 {
                                return;
                            }
                            u.invoke_res_dl_ver(0);
                            d.set(true);
                        },
                    );
                }
            }
            "loader" => {
                ui.set_loader_mc(SharedString::from("1.21.10"));
                // GLAZE_LOADER_KIND：0 Fabric / 1 Forge / 2 NeoForge / 3 Quilt
                let kind: i32 = std::env::var("GLAZE_LOADER_KIND")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                ui.set_loader_kind(kind);
                ui.set_show_loader(true);
                ui.invoke_loader_kind_set(kind);
            }
            "ins" => {
                ui.set_ins_name(SharedString::from("故宫"));
                ui.set_ins_hint(SharedString::from("全局：自动（目标 8192 MB） · 改完点保存，只影响这个版本"));
                ui.set_show_ins(true);
            }
            "accdel" => {
                ui.set_show_account(true);
                ui.set_acc_del_name(SharedString::from("The_LiYu"));
                ui.set_show_acc_del(true);
            }
            "ms" => {
                ui.set_show_account(true);
                let w = ui.as_weak();
                slint::Timer::single_shot(Duration::from_millis(1200), move || {
                    if let Some(u) = w.upgrade() {
                        u.invoke_ms_login();
                    }
                });
            }
            "run" => {
                ui.set_game_running(true);
                ui.set_game_ver(SharedString::from("26.3-Fabric_0.20.1"));
                ui.set_game_pid(SharedString::from("33776"));
                ui.set_game_time(SharedString::from("00:18"));
            }
            "launch" => {
                let w = ui.as_weak();
                slint::Timer::single_shot(Duration::from_millis(1500), move || {
                    if let Some(u) = w.upgrade() {
                        u.invoke_launch();
                    }
                });
            }
            _ => {}
        }
    }

    // 默认选中上次启动的版本
    let last = read_json(&root.join("config.json"))
        .and_then(|c| c.get("last_version").and_then(|v| v.as_str()).map(|s| s.to_string()));
    let pick = {
        let st = state.borrow();
        match last {
            Some(n) if st.versions.iter().any(|v| v.name == n) => Some(n),
            _ => st.versions.first().map(|v| v.name.clone()),
        }
    };
    if let Some(name) = pick {
        ui.invoke_select_version(SharedString::from(name));
    }

    {
        let u = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1200), move || {
            if let Some(u) = u.upgrade() {
                let w = u.window();
                eprintln!(
                    "[dbg] win={:?} scale={} root={}x{} body={} layout={} body-layout={}",
                    w.size(), w.scale_factor(), u.get_dbg_w(), u.get_dbg_h(), u.get_dbg_body(), u.get_dbg_root(), u.get_dbg_tb()
                );
            }
        });
    }
    // 运行中计时（每秒刷新一次"已运行 mm:ss"）
    {
        let u = ui.as_weak();
        let t = slint::Timer::default();
        t.start(slint::TimerMode::Repeated, Duration::from_millis(1000), move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_game_running() {
                return;
            }
            let t0 = RUN_T0.load(std::sync::atomic::Ordering::Relaxed);
            if t0 == 0 {
                return;
            }
            let secs = unix_now().saturating_sub(t0);
            let text = fmt_elapsed(secs);
            if u.get_game_time().as_str() != text {
                u.set_game_time(SharedString::from(text.as_str()));
            }
        });
        // Timer 需要活到进程结束：主线程还卡在 ui.run() 里，泄漏一份句柄最省事
        Box::leak(Box::new(t));
    }

    // 后台预热加载器元数据：Forge / NeoForge 的 maven-metadata.xml 不小，
    // 等用户点「装加载器」再现拉就是几秒起步，启动后顺手抓进缓存
    {
        let cfg = settings::Settings::load();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            let mirror = net::Mirror::from_settings(&cfg);
            rt.block_on(mc::loader::prefetch_metadata(&mirror));
        });
    }

    ui.show()?;
    apply_window_icon();
    ui.run()
}

fn dl_items(s: &AppState, filter: &str, q: &str) -> Vec<DlItem> {
    s.manifest
        .iter()
        .filter(|(id, kind, _)| match filter {
            "release" => kind == "正式版",
            "snapshot" => kind == "预览版",
            "april_fools" => is_april_fools(id),
            _ => true,
        })
        .filter(|(id, _, _)| q.is_empty() || id.to_lowercase().contains(q))
        .map(|(id, kind, date)| {
            // 愚人节版本单独标一下，别和普通预览版混在一起
            let label = if is_april_fools(id) { "愚人节" } else { kind.as_str() };
            DlItem {
                ver_id: SharedString::from(id.as_str()),
                kind: SharedString::from(label),
                date: SharedString::from(date.as_str()),
                state: SharedString::default(),
            }
        })
        .collect()
}

// ---------- 启动辅助 ----------

/// 往右下角日志面板追加一行，只保留最近 80 行。
fn push_log(u: &AppWindow, line: &str) {
    let mut cur = u.get_log_text().to_string();
    if cur.trim_start().starts_with("等待启动游戏") || cur.starts_with("[原型]") {
        cur.clear();
    }
    if !cur.is_empty() {
        cur.push('\n');
    }
    cur.push_str(line);
    let lines: Vec<&str> = cur.lines().collect();
    if lines.len() > 80 {
        cur = lines[lines.len() - 80..].join("\n");
    }
    u.set_log_text(SharedString::from(cur));
}

fn human_speed(bps: u64) -> String {
    let kb = bps as f64 / 1024.0;
    if kb < 1024.0 {
        format!("{kb:.0} KB/s")
    } else {
        format!("{:.1} MB/s", kb / 1024.0)
    }
}

/// 把后端模块的事件（launch-progress / game-log / game-exit）搬到 UI 线程。
fn make_emitter(weak: slint::Weak<AppWindow>) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        let ev = event.to_string();
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = w.upgrade() else { return };
            match ev.as_str() {
                "launch-progress" => {
                    let label = v
                        .get("label")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let speed = v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0);
                    let pct = v.get("percent").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    if !label.is_empty() {
                        let text = if speed > 0 {
                            format!("{label} · {}", human_speed(speed))
                        } else {
                            label
                        };
                        u.set_launch_stage(SharedString::from(text));
                    }
                    u.set_launch_prog((pct / 100.0).clamp(0.02, 1.0) as f32);
                }
                "game-log" => {
                    if let Some(line) = v.get("line").and_then(|x| x.as_str()) {
                        push_log(&u, line.trim_end());
                    }
                }
                "game-exit" => {
                    let code = v.as_i64().unwrap_or(-1);
                    eprintln!("[game] exit code={code}");
                    if let Ok(mut g) = LAST_EXIT.lock() {
                        *g = Some(code);
                    }
                    u.set_game_running(false);
                    u.set_game_time(SharedString::from("00:00"));
                    push_log(&u, &format!("[Glaze] 游戏已退出（code={code}）"));
                }
                _ => {}
            }
        });
    })
}

fn pick_account(s: &settings::Settings) -> settings::Account {
    s.current_account()
        .cloned()
        .unwrap_or_else(|| settings::Account::offline("Player"))
}

// ---------- 游戏运行状态 ----------

/// 本次启动的时间戳（秒），0 表示没在运行
static RUN_T0: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 最近一次退出码，用于识别"刚拉起来就崩了"
static LAST_EXIT: std::sync::Mutex<Option<i64>> = std::sync::Mutex::new(None);

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fmt_elapsed(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

// ---------- 数据刷新与目录辅助 ----------

/// 把检测到的 Java 转成 UI 行
fn java_rows(list: &[java::JavaInfo]) -> Vec<JavaItem> {
    list.iter()
        .map(|j| {
            let ver = if j.vendor.trim().is_empty() {
                format!("Java {}", j.major)
            } else {
                format!("Java {} · {}", j.major, j.vendor)
            };
            JavaItem {
                path: SharedString::from(j.path.as_str()),
                ver: SharedString::from(ver),
            }
        })
        .collect()
}

fn root_items(s: &settings::Settings) -> Vec<RootItem> {    s.game_roots
        .iter()
        .map(|r| RootItem {
            id: SharedString::from(r.id.as_str()),
            name: SharedString::from(if r.name.is_empty() { r.path.as_str() } else { r.name.as_str() }),
            path: SharedString::from(r.path.as_str()),
            active: r.id == s.active_root,
        })
        .collect()
}

fn root_name_of(s: &settings::Settings, gr: &Path) -> String {
    if let Some(r) = s.root_by_id(&s.active_root) {
        if !r.name.is_empty() {
            return r.name.clone();
        }
    }
    gr.file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| ".minecraft".into())
}

fn version_items(versions: &[RawVersion], sel: Option<usize>) -> Vec<VersionItem> {
    versions
        .iter()
        .enumerate()
        .map(|(i, v)| VersionItem {
            name: SharedString::from(v.name.as_str()),
            sub: SharedString::from(version_sub(v)),
            note: SharedString::from(v.note.as_str()),
            loader: SharedString::from(type_label(&v.kind)),
            kind: type_index(&v.kind),
            active: Some(i) == sel,
        })
        .collect()
}

/// 当前正在跑的安装进度（用于「取消」按钮）
static INSTALL_PROG: std::sync::OnceLock<std::sync::Mutex<Option<net::Progress>>> =
    std::sync::OnceLock::new();

fn install_slot() -> &'static std::sync::Mutex<Option<net::Progress>> {
    INSTALL_PROG.get_or_init(|| std::sync::Mutex::new(None))
}

/// 把 exe 内嵌的图标挂到窗口上（任务栏/标题栏图标），winit 自己不带图标
#[cfg(windows)]
fn apply_window_icon() {
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Shell::ExtractIconExW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, SendMessageW, SetClassLongPtrW,
        GCLP_HICON, GCLP_HICONSM, ICON_BIG, ICON_SMALL, WM_SETICON,
    };

    static ICONS: Mutex<[isize; 2]> = Mutex::new([0, 0]);

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != lparam as u32 || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let icons = ICONS.lock().unwrap();
        if icons[1] != 0 {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icons[1]);
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icons[0]);
            SetClassLongPtrW(hwnd, GCLP_HICON, icons[1]);
            SetClassLongPtrW(hwnd, GCLP_HICONSM, icons[0]);
        }
        1
    }

    unsafe {
        // 从自己的 exe 里取第 0 个图标的 32x32 与 16x16 版本
        let mut big: isize = 0;
        let mut small: isize = 0;
        if let Ok(exe) = std::env::current_exe() {
            let mut path: Vec<u16> = exe.to_string_lossy().encode_utf16().collect();
            path.push(0);
            let n = ExtractIconExW(
                path.as_ptr(),
                0,
                &mut big as *mut isize as *mut *mut core::ffi::c_void,
                &mut small as *mut isize as *mut *mut core::ffi::c_void,
                1,
            );
            if n == 0 {
                return;
            }
        }
        if big == 0 && small == 0 {
            return;
        }
        *ICONS.lock().unwrap() = [small, big];
    }

    // 窗口要等事件循环跑起来才可见，所以在后台线程里反复试几秒
    std::thread::spawn(|| {
        for _ in 0..25 {
            unsafe {
                EnumWindows(Some(cb), GetCurrentProcessId() as LPARAM);
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    });
}

#[cfg(not(windows))]
fn apply_window_icon() {}

/// 安装弹窗的加载器下标：0 原版、1 Forge、2 NeoForge、3 Fabric、4 Quilt
fn kind_of(idx: i32) -> mc::loader::Kind {
    match idx {
        1 => mc::loader::Kind::Forge,
        2 => mc::loader::Kind::NeoForge,
        4 => mc::loader::Kind::Quilt,
        _ => mc::loader::Kind::Fabric,
    }
}

/// 重名就加「 (2)」「 (3)」，重复安装同一版本也能共存
fn suggest_name(base: &str) -> String {
    let dir = paths::versions_dir();
    if !dir.join(base).exists() {
        return base.to_string();
    }
    for i in 2..200 {
        let n = format!("{base} ({i})");
        if !dir.join(&n).exists() {
            return n;
        }
    }
    format!("{base} ({})", 100 + (unix_now() % 900))
}

fn rescan_into(ui: &AppWindow, st: &mut AppState) {
    let gr = paths::game_dir();
    st.versions = scan_versions(&gr, &st.manifest);
    if let Some(i) = st.sel {
        if i >= st.versions.len() {
            st.sel = None;
        }
    }
    ui.set_versions(ModelRc::new(VecModel::from(version_items(
        &st.versions,
        st.sel,
    ))));
    ui.set_ver_count(st.versions.len() as i32);
    fill_sel(ui, st);
}

/// 右侧详情面板：把当前选中的版本信息（含版本 JSON 详情）写进 UI
fn fill_sel(ui: &AppWindow, st: &AppState) {
    let cur = st.sel.and_then(|i| st.versions.get(i));
    let Some(v) = cur else {
        clear_sel(ui);
        return;
    };
    ui.set_sel_name(SharedString::from(v.name.as_str()));
    let l = loader_label(&v.loader_kind);
    ui.set_sel_sub(SharedString::from(if l.is_empty() {
        format!("Minecraft {}", v.mc)
    } else {
        format!("Minecraft {} · {} {}", v.mc, l, v.loader_ver)
    }));
    ui.set_sel_dir(SharedString::from(v.dir.to_string_lossy().to_string()));
    ui.set_sel_note(SharedString::from(v.note.as_str()));
    ui.set_sel_loader(SharedString::from(l));

    let mut badges: Vec<SharedString> = Vec::new();
    if !l.is_empty() {
        badges.push(SharedString::from(format!("{} {}", l, v.loader_ver).trim()));
    }
    if !v.mc.is_empty() {
        badges.push(SharedString::from(format!("Minecraft {}", v.mc)));
    }
    if !v.pack.is_empty() {
        badges.push(SharedString::from(v.pack.as_str()));
    }
    if settings::Settings::load().version_isolation {
        badges.push(SharedString::from("版本隔离"));
    }
    ui.set_sel_badges(ModelRc::new(VecModel::from(badges)));

    // 版本 JSON 详情
    match mc::install::detail(&v.name) {
        Ok(d) => {
            ui.set_sel_main(SharedString::from(d.main_class.as_str()));
            let java = if d.java_component.trim().is_empty() {
                format!("Java {}", d.java_major)
            } else {
                format!("Java {}（{}）", d.java_major, d.java_component)
            };
            ui.set_sel_java(SharedString::from(java));
            ui.set_sel_libs(SharedString::from(format!(
                "{} 个库 · {}",
                d.libraries,
                if d.has_jar { "含客户端 jar" } else { "缺客户端 jar" }
            )));
            let base = if d.inherits_from.trim().is_empty() {
                "独立（已合并原版）".to_string()
            } else {
                format!("继承自 {}", d.inherits_from)
            };
            ui.set_sel_base(SharedString::from(base));
        }
        Err(_) => {
            ui.set_sel_main(SharedString::default());
            ui.set_sel_java(SharedString::default());
            ui.set_sel_libs(SharedString::default());
            ui.set_sel_base(SharedString::default());
        }
    }
}

fn clear_sel(ui: &AppWindow) {
    ui.set_sel_name(SharedString::from("未选择版本"));
    ui.set_sel_sub(SharedString::default());
    ui.set_sel_dir(SharedString::default());
    ui.set_sel_note(SharedString::default());
    ui.set_sel_loader(SharedString::default());
    ui.set_sel_main(SharedString::default());
    ui.set_sel_java(SharedString::default());
    ui.set_sel_libs(SharedString::default());
    ui.set_sel_base(SharedString::default());
    ui.set_sel_badges(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
}

fn refresh_dl(ui: &AppWindow, st: &AppState) {
    let items = dl_items(st, &st.dl_filter, &st.dl_search);
    ui.set_dl_count(items.len() as i32);
    ui.set_dl_items(ModelRc::new(VecModel::from(items)));
}

/// 选完皮肤后自动把本地皮肤推到 Mojang（正版账号才做，离线账号只提示本地生效）
fn start_skin_upload(u: &AppWindow) {
    let cfg = settings::Settings::load();
    let Some(acc) = cfg.current_account().cloned() else { return };
    if acc.kind != "microsoft" {
        u.set_toast_text(SharedString::from("皮肤已保存（离线账号只在本机生效）"));
        u.set_show_toast(true);
        return;
    }
    if acc.access_token.is_empty() {
        u.set_toast_text(SharedString::from("皮肤已保存，但账号还没登录，传不上去"));
        u.set_show_toast(true);
        return;
    }
    let bytes = std::fs::read(&acc.skin_path).unwrap_or_default();
    if bytes.is_empty() {
        u.set_toast_text(SharedString::from("皮肤文件读不到，先重新选一张 PNG"));
        u.set_show_toast(true);
        return;
    }
    // 尺寸/模型先校验，别等服务器打回来
    let variant = match auth::skin_variant(&bytes) {
        Ok(v) => v,
        Err(e) => {
            u.set_toast_text(SharedString::from(e));
            u.set_show_toast(true);
            return;
        }
    };
    u.set_toast_text(SharedString::from("皮肤已保存，正在上传到 Mojang…"));
    u.set_show_toast(true);

    let client_id = auth::resolve_client_id(&cfg.ms_client_id);
    let idx = cfg.selected_account;
    let mut acc = acc;
    let weak = u.as_weak();
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(_) => return,
        };
        let res = rt.block_on(async {
            let mut token = acc.access_token.clone();
            let mut refreshed: Option<auth::MsProfile> = None;
            let mut r = auth::upload_skin(&token, bytes.clone(), variant).await;
            // access_token 过期就刷新一遍再重试
            if let Err(e) = &r {
                if e.contains("过期") && !acc.refresh_token.is_empty() {
                    match auth::refresh_ms(&client_id, &acc.refresh_token).await {
                        Ok((ms_at, ms_rt, exp)) => match auth::login_with_ms(&ms_at, &ms_rt, exp).await {
                            Ok(p) => {
                                token = p.access_token.clone();
                                refreshed = Some(p);
                                r = auth::upload_skin(&token, bytes.clone(), variant).await;
                            }
                            Err(e2) => r = Err(format!("刷新登录失败：{e2}")),
                        },
                        Err(e2) => r = Err(format!("刷新登录失败：{e2}")),
                    }
                }
            }
            r?;
            // 传完重新拉一次档案，拿到新的皮肤地址与 Mojang 认定的模型
            let (skin_url, skin_variant) = match auth::fetch_profile(&token).await {
                Ok(p) => (auth::active_skin_url(&p), auth::active_skin_variant(&p)),
                Err(_) => (String::new(), String::new()),
            };
            Ok::<(Option<auth::MsProfile>, String, String), String>((refreshed, skin_url, skin_variant))
        });

        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            match res {
                Ok((refreshed, skin_url, skin_variant)) => {
                    let mut cfg = settings::Settings::load();
                    if let Some(p) = refreshed {
                        if idx >= 0 && (idx as usize) < cfg.accounts.len() {
                            let a = &mut cfg.accounts[idx as usize];
                            a.access_token = p.access_token;
                            a.refresh_token = p.refresh_token;
                            a.expires_at = p.expires_at;
                            a.xuid = p.xuid;
                        }
                    }
                    if idx >= 0 && (idx as usize) < cfg.accounts.len() {
                        let a = &mut cfg.accounts[idx as usize];
                        if !skin_url.is_empty() {
                            a.skin_url = skin_url;
                        }
                        a.skin_variant = skin_variant;
                    }
                    let _ = cfg.save();
                    refresh_skin(&u, &cfg);
                    let name = if variant == "slim" { "纤细" } else { "经典" };
                    u.set_toast_text(SharedString::from(format!("皮肤已上传到 Mojang（{name}模型），重进游戏生效")));
                }
                Err(e) => u.set_toast_text(SharedString::from(format!("已保存到本机，但上传失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    });
}

/// 只刷头像相关的三处：主页账号卡、账号弹窗里每行的小头像、当前账号头像图
fn refresh_account_heads(ui: &AppWindow, cfg: &settings::Settings) {
    // 当前账号的头像图（有本地皮肤就画真实皮肤头，没有就退回首字母）
    let cur_head = cfg
        .current_account()
        .map(|a| load_head(&a.skin_path))
        .unwrap_or((false, slint::Image::default()));
    ui.set_acc_has_head(cur_head.0);
    ui.set_acc_head_image(cur_head.1);
    let items: Vec<AccountItem> = cfg
        .accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let (has_head, head) = load_head(&a.skin_path);
            AccountItem {
                name: SharedString::from(a.name.as_str()),
                kind: SharedString::from(acc_label(&a.kind)),
                initial: SharedString::from(a.name.chars().next().map(|c| c.to_string()).unwrap_or_default()),
                active: i as i64 == cfg.selected_account,
                has_head,
                head,
            }
        })
        .collect();
    ui.set_accounts(ModelRc::new(VecModel::from(items)));
}

fn refresh_accounts(ui: &AppWindow, cfg: &settings::Settings) {
    let (name, kind) = match cfg.current_account() {
        Some(a) => (a.name.clone(), acc_label(&a.kind)),
        None => (String::new(), String::new()),
    };
    let shown = if name.is_empty() { "未登录".to_string() } else { name };
    ui.set_acc_name(SharedString::from(shown.as_str()));
    ui.set_acc_initial(SharedString::from(
        shown.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
    ));
    ui.set_acc_sub(SharedString::from(if kind.is_empty() {
        "登录后才能启动游戏".to_string()
    } else {
        format!("{kind}账号")
    }));
    refresh_skin(ui, cfg);
}

/// 账号头像用：读本地皮肤 PNG，读不到就返回 (false, 空图) 由 UI 退回首字母
fn load_head(skin_path: &str) -> (bool, slint::Image) {
    if skin_path.is_empty() {
        return (false, slint::Image::default());
    }
    let p = Path::new(skin_path);
    if !p.is_file() {
        return (false, slint::Image::default());
    }
    match slint::Image::load_from_path(p) {
        Ok(img) if img.size().width > 0 => (true, img),
        _ => (false, slint::Image::default()),
    }
}

fn refresh_skin(ui: &AppWindow, cfg: &settings::Settings) {
    // 换皮肤后，账号卡头像和账号列表里每行的小头像也要跟着换
    refresh_account_heads(ui, cfg);
    let Some(a) = cfg.current_account() else {
        ui.set_skin_image(slint::Image::default()); ui.set_skin_has(false);
        ui.set_skin_note(SharedString::from("先选择一个账号"));
        clear_skin_full(ui, "未登录");
        return;
    };
    let local = PathBuf::from(&a.skin_path);
    let online = a.kind == "microsoft";
    // 正版账号优先信 Mojang 档案里的模型，本地判定只做兜底
    let model = skin_model_text(&local, &a.skin_variant);
    if local.exists() {
        ui.set_skin_image(slint::Image::load_from_path(&local).unwrap_or_default()); ui.set_skin_has(true);
        ui.set_skin_note(SharedString::from(if online {
            "皮肤已上传"
        } else {
            "仅本机生效"
        }));
        set_skin_full(ui, &local, &model);
    } else {
        ui.set_skin_image(slint::Image::default()); ui.set_skin_has(false);
        ui.set_skin_note(SharedString::from(if online && !a.skin_url.is_empty() {
            "皮肤在服务器上"
        } else {
            "还没有皮肤"
        }));
        clear_skin_full(ui, "未知");
    }
}

/// 模型文案：以本地文件的实际像素为准，Mojang 的 variant 只在本地判不出来时兜底
///
/// 上传后 Mojang 给的 variant 可能和当前文件对不上（换了图还没传完就会被记住），
/// 所以不能让配置里的旧值压过真实文件。
fn skin_model_text(local: &Path, official: &str) -> String {
    let v = std::fs::read(local)
        .ok()
        .and_then(|b| auth::skin_variant(&b).ok().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| official.to_ascii_lowercase());
    match v.as_str() {
        "slim" => "Slim".to_string(),
        "classic" => "Classic".to_string(),
        _ => "未知".to_string(),
    }
}

fn clear_skin_full(ui: &AppWindow, model: &str) {
    ui.set_skin_full(slint::Image::default());
    ui.set_skin_full_has(false);
    ui.set_skin_model(SharedString::from(model));
}

/// 渲染皮肤立体预览并交给 slint（皮肤页左侧那张）
fn set_skin_full(ui: &AppWindow, local: &Path, model: &str) {
    ui.set_skin_model(SharedString::from(model));
    let Ok(bytes) = std::fs::read(local) else {
        ui.set_skin_full(slint::Image::default());
        ui.set_skin_full_has(false);
        return;
    };
    let img = skin::Skin::decode(&bytes)
        .ok()
        .and_then(|s| skin3d::render(&s, 10.0))
        .map(|p| {
            let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(p.width, p.height);
            let dst = buf.make_mut_slice();
            for (i, px) in dst.iter_mut().enumerate() {
                let o = i * 4;
                px.r = p.rgba[o];
                px.g = p.rgba[o + 1];
                px.b = p.rgba[o + 2];
                px.a = p.rgba[o + 3];
            }
            slint::Image::from_rgba8(buf)
        });
    match img {
        Some(i) => {
            ui.set_skin_full(i);
            ui.set_skin_full_has(true);
        }
        None => {
            ui.set_skin_full(slint::Image::default());
            ui.set_skin_full_has(false);
        }
    }
}

fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn open_path(p: &Path, select_file: bool) {
    if !select_file && !p.exists() {
        let _ = std::fs::create_dir_all(p);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x08000000;
        if select_file && p.is_file() {
            let _ = std::process::Command::new("explorer")
                .arg(format!("/select,{}", p.display()))
                .creation_flags(NO_WINDOW)
                .spawn();
        } else {
            let _ = std::process::Command::new("explorer")
                .arg(p)
                .creation_flags(NO_WINDOW)
                .spawn();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = select_file;
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}

// ---------- 资源页（Modrinth） ----------

/// 一行搜索结果：原始数据 + 图标本地路径 + 卡片上的状态文字
struct ResEntry {
    hit: modrinth::Hit,
    icon: Option<PathBuf>,
    state: String,
}

/// 详情页每一个可下载版本
struct ResVer {
    number: String,
    kind: String,
    date: String,
    loader: String,
    game: String,
    filename: String,
    size: u64,
    url: String,
    sha1: String,
    /// CurseForge 的 fileId（Modrinth 侧填 0）：直链缺失时要拿它去换 download-url
    file_id: u64,
    state: String,
}

/// CurseForge 的一个文件 → 详情页的一行
fn cf_ver_row(f: curseforge::CfFile) -> Option<ResVer> {
    let name = f.file_name.rsplit(['/', '\\']).next().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return None;
    }
    // gameVersions 里 MC 版本和加载器名混在一起，按「开头是数字且带点」认版本号
    let game = f
        .game_versions
        .iter()
        .find(|v| v.contains('.') && v.starts_with(|c: char| c.is_ascii_digit()))
        .cloned()
        .unwrap_or_default();
    let loaders: Vec<String> = f
        .game_versions
        .iter()
        .filter(|v| matches!(v.as_str(), "Fabric" | "Forge" | "NeoForge" | "Quilt"))
        .cloned()
        .collect();
    Some(ResVer {
        number: if f.display_name.is_empty() { name.clone() } else { f.display_name.clone() },
        kind: match f.release_type {
            1 => "release",
            2 => "beta",
            _ => "alpha",
        }
        .to_string(),
        date: f.file_date.get(0..10).unwrap_or("").to_string(),
        loader: loaders.join("/"),
        game,
        filename: name,
        size: f.file_length,
        url: f.download_url.clone().unwrap_or_default(),
        sha1: f.sha1(),
        file_id: f.id,
        state: String::new(),
    })
}

fn res_vers() -> &'static Mutex<Vec<ResVer>> {
    static S: OnceLock<Mutex<Vec<ResVer>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// 详情页当前显示的项目（点外链、复制名称要用）。两个源的结构不一样，分开存
#[derive(Clone)]
enum ResDetail {
    Mr(modrinth::Project),
    Cf { m: curseforge::Mod, cat: i32 },
}

fn res_detail_cur() -> &'static Mutex<Option<ResDetail>> {
    static S: OnceLock<Mutex<Option<ResDetail>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

fn res_store() -> &'static Mutex<Vec<ResEntry>> {
    static S: OnceLock<Mutex<Vec<ResEntry>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// 搜索代次：后发起的搜索把先前那条线程的结果丢掉，避免慢请求回来覆盖新结果
fn res_gen() -> &'static AtomicU64 {
    static G: OnceLock<AtomicU64> = OnceLock::new();
    G.get_or_init(|| AtomicU64::new(0))
}

/// 进过资源页没有（第一次进去自动搜一次热门）
fn res_loaded() -> &'static AtomicBool {
    static L: OnceLock<AtomicBool> = OnceLock::new();
    L.get_or_init(|| AtomicBool::new(false))
}

fn res_mc_of(s: &AppState, all: bool) -> String {
    if all {
        return String::new();
    }
    s.sel
        .and_then(|i| s.versions.get(i))
        .map(|v| v.mc.trim().to_string())
        .unwrap_or_default()
}

fn res_version_of(s: &AppState) -> String {
    s.sel
        .and_then(|i| s.versions.get(i))
        .map(|v| v.name.clone())
        .unwrap_or_default()
}

fn res_loader_of(s: &AppState) -> String {
    let raw = match s.res_loader.as_str() {
        "auto" => s
            .sel
            .and_then(|i| s.versions.get(i))
            .map(|v| v.loader_kind.clone())
            .unwrap_or_default(),
        "all" => String::new(),
        other => other.to_string(),
    };
    match raw.to_lowercase().as_str() {
        "fabric" => "fabric".into(),
        "forge" => "forge".into(),
        "neoforge" => "neoforge".into(),
        "quilt" => "quilt".into(),
        _ => String::new(),
    }
}

fn loader_name(v: &str) -> &'static str {
    match v {
        "fabric" => "Fabric",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        "quilt" => "Quilt",
        _ => "",
    }
}

/// 把三个筛选器的文案刷到 UI（文案全部由 Rust 算，Slint 侧只负责显示）
fn push_res_labels(ui: &AppWindow, s: &AppState) {
    let mc = res_mc_of(s, s.res_all_mc);
    let mc_label = if mc.is_empty() {
        "版本：全部".to_string()
    } else {
        format!("版本：{mc}")
    };
    let loader = res_loader_of(s);
    let loader_label = if s.res_loader == "auto" && loader.is_empty() {
        "加载器：自动".to_string()
    } else if s.res_loader == "auto" {
        format!("加载器：自动（{}）", loader_name(&loader))
    } else if loader.is_empty() {
        "加载器：全部".to_string()
    } else {
        format!("加载器：{}", loader_name(&loader))
    };
    let sort_label = match s.res_sort {
        1 => "排序：下载量",
        2 => "排序：最新",
        _ => "排序：相关度",
    };
    ui.set_res_mc_label(SharedString::from(mc_label));
    ui.set_res_loader_label(SharedString::from(loader_label));
    ui.set_res_sort_label(SharedString::from(sort_label.to_string()));
}

fn fmt_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.1} 亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.0} 万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

fn res_meta(h: &modrinth::Hit) -> String {
    let mut s = format!("{} 次下载", fmt_count(h.downloads));
    if !h.versions.is_empty() {
        s.push_str(&format!(" · 支持 {} 个游戏版本", h.versions.len()));
    }
    if !h.updated.is_empty() {
        s.push_str(&format!(" · 更新于 {}", h.updated));
    }
    s
}

/// 分类标签中文化，最多取 3 个；全是没收录的英文分类时返回空
fn res_tags(h: &modrinth::Hit) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in &h.categories {
        // 先按 Modrinth 分类词表翻，翻不到再按 CurseForge 的那套 slug 兜
        let zh = localize::cf_cat_zh(c);
        if zh.is_empty() {
            continue;
        }
        if !out.contains(&zh) {
            out.push(zh);
        }
        if out.len() >= 3 {
            break;
        }
    }
    out.join(" · ")
}

/// 卡片只放一行简介：折掉换行/多空格（Modrinth 简介里常有 \n），超长在字符边界截断
fn short_text(text: &str, max: usize) -> String {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max {
        return t;
    }
    let mut s: String = t.chars().take(max).collect();
    s.push('…');
    s
}

struct ResRow {
    id: String,
    title: String,
    sub: String,
    tags: String,
    author: String,
    desc: String,
    meta: String,
    state: String,
    icon: Option<PathBuf>,
}

/// 从全局 store 生成 UI 模型（图像解码放在锁外面）
fn res_items() -> Vec<ResItem> {
    let rows: Vec<ResRow> = {
        let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
        store
            .iter()
            .map(|e| {
                let zh = localize::zh_of(&e.hit.slug);
                ResRow {
                    id: e.hit.project_id.clone(),
                    // 有中文名就分层：中文名当标题，英文名降一级放在后面
                    title: zh.unwrap_or(&e.hit.title).to_string(),
                    sub: if zh.is_some() { e.hit.title.clone() } else { String::new() },
                    tags: res_tags(&e.hit),
                    author: format!("作者 {}", e.hit.author),
                    desc: short_text(&e.hit.description, 78),
                    meta: res_meta(&e.hit),
                    state: e.state.clone(),
                    icon: e.icon.clone(),
                }
            })
            .collect()
    };
    rows.into_iter()
        .map(|r| {
            let (has_icon, img) = match r.icon {
                Some(p) => match slint::Image::load_from_path(&p) {
                    Ok(i) if i.size().width > 0 => (true, i),
                    _ => (false, slint::Image::default()),
                },
                None => (false, slint::Image::default()),
            };
            ResItem {
                id: SharedString::from(r.id),
                title: SharedString::from(r.title),
                sub: SharedString::from(r.sub),
                tags: SharedString::from(r.tags),
                author: SharedString::from(r.author),
                desc: SharedString::from(r.desc),
                meta: SharedString::from(r.meta),
                state: SharedString::from(r.state),
                has_icon,
                icon: img,
            }
        })
        .collect()
}

/// 详情页的版本模型
fn res_ver_items() -> Vec<ResVerItem> {
    let store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
    store
        .iter()
        .map(|v| {
            let mut meta = v.date.clone();
            if !v.loader.is_empty() {
                meta.push_str(" · ");
                meta.push_str(&v.loader);
            }
            if !v.game.is_empty() {
                meta.push_str(" · MC ");
                meta.push_str(&v.game);
            }
            ResVerItem {
                num: SharedString::from(v.number.as_str()),
                kind: match v.kind.as_str() {
                    "release" => 0,
                    "beta" => 1,
                    _ => 2,
                },
                meta: SharedString::from(meta),
                file: SharedString::from(format!("{} · {:.1} MB", v.filename, v.size as f64 / 1_048_576.0)),
                state: SharedString::from(v.state.as_str()),
            }
        })
        .collect()
}

fn set_res_state_of(id: &str, state: &str) {
    let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = store.iter_mut().find(|e| e.hit.project_id == id) {
        e.state = state.to_string();
    }
}

/// 把一个具体文件下到 cat 对应的目录；`ver_idx` 有值时顺手更新详情页那一行的状态
fn spawn_res_file_download(
    ui: &AppWindow,
    cat: i32,
    version_name: String,
    isolation: bool,
    filename: String,
    url: String,
    sha1: String,
    size: u64,
    ver_idx: Option<usize>,
) {
    let dir = modrinth::dest_dir(cat, &version_name, isolation);
    let dir_name = modrinth::dir_label(cat);
    let weak = ui.as_weak();
    ui.set_res_dl_stage(SharedString::from(format!("下载 {filename}")));
    ui.set_res_dl_prog(0.0);
    ui.set_res_dl_speed(SharedString::from(""));
    ui.set_res_dl_busy(true);
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        let emitter = make_res_dl_emitter(weak.clone());
        let res = rt.block_on(async {
            if let Some(parent) = dir.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("创建目录失败：{e}"))?;
            let dest = dir.join(&filename);
            let mirror = net::Mirror::new("official", "");
            let prog = net::Progress::new(&filename);
            let sha = if sha1.trim().is_empty() { None } else { Some(sha1.clone()) };
            let task = net::DlTask::new(&mirror, &url, dest, sha, size);
            net::download_all(Some(emitter.clone()), vec![task], &prog, 2).await
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            u.set_res_dl_busy(false);
            let ok = res.is_ok();
            if let Some(i) = ver_idx {
                {
                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(v) = store.get_mut(i) {
                        v.state = if ok { "已下载".into() } else { "失败".into() };
                    }
                }
                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
            }
            match res {
                Ok(()) => u.set_toast_text(SharedString::from(format!("已下载到 {dir_name}\\{filename}"))),
                Err(e) => u.set_toast_text(SharedString::from(format!("下载失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    });
}

fn res_title_of(id: &str) -> String {
    let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
    store
        .iter()
        .find(|e| e.hit.project_id == id)
        .map(|e| e.hit.title.clone())
        .unwrap_or_default()
}

fn modrinth_ua(cfg: &settings::Settings) -> String {
    let ua = cfg.modrinth_ua.trim();
    if ua.is_empty() {
        crate::USER_AGENT.to_string()
    } else {
        ua.to_string()
    }
}

/// 用系统默认浏览器打开链接
fn open_url(url: &str) {
    if url.trim().is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x08000000;
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(NO_WINDOW)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// 把文本塞进剪贴板（cmd /c clip 是 Windows 上最省事的做法）
fn copy_text(text: &str) {
    use std::io::Write;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x08000000;
        if let Ok(mut child) = std::process::Command::new("cmd")
            .args(["/c", "clip"])
            .stdin(std::process::Stdio::piped())
            .creation_flags(NO_WINDOW)
            .spawn()
        {
            if let Some(mut si) = child.stdin.take() {
                let _ = si.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
    }
}

fn url_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn modrinth_url(p: &modrinth::Project) -> String {
    let kind = if p.project_type.is_empty() { "mod".to_string() } else { p.project_type.clone() };
    if p.slug.is_empty() {
        format!("https://modrinth.com/{kind}/{}", p.id)
    } else {
        format!("https://modrinth.com/{kind}/{}", p.slug)
    }
}

/// 字节/秒 → 人看的文本；拿不到速度时返回空串（界面据此隐藏）
fn speed_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0} KB/s", b / 1024.0)
    } else {
        String::new()
    }
}

/// 从 install-progress 负载里取 (文案, 显式百分比, 最终百分比)
fn progress_of(v: &serde_json::Value) -> (String, Option<f64>, Option<f64>) {
    let label = v.get("label").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let explicit = v.get("percent").and_then(|x| x.as_f64());
    // 没有显式百分比时按字节算；字节总量都没拿到就退化成按文件数算。
    // 以前这里只认显式 percent，下载阶段一律 0%，进度条看着像卡死。
    let fallback = || -> Option<f64> {
        let bytes_total = v.get("bytes_total").and_then(|x| x.as_u64()).unwrap_or(0);
        let bytes_done = v.get("bytes_done").and_then(|x| x.as_u64()).unwrap_or(0);
        if bytes_total > 0 {
            let p = (bytes_done.min(bytes_total) as f64 / bytes_total as f64) * 100.0;
            return Some(p.min(99.0));
        }
        let files_total = v.get("files_total").and_then(|x| x.as_u64()).unwrap_or(0);
        let files_done = v.get("files_done").and_then(|x| x.as_u64()).unwrap_or(0);
        if files_total > 0 {
            return Some((files_done as f64 / files_total as f64) * 100.0);
        }
        None
    };
    (label, explicit, explicit.or_else(fallback))
}

/// 安装/导入进度 → UI（只发 install-progress）
fn make_progress_emitter(weak: slint::Weak<AppWindow>) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        if event != "install-progress" {
            return;
        }
        let (label, explicit, pct) = progress_of(&v);
        // 百分比由右侧单独显示，这里只在后端给了显式百分比时才拼进文案
        let text = match explicit {
            Some(p) => format!("{label} {p:.0}%"),
            None => label,
        };
        let prog = pct.map(|p| (p / 100.0) as f32).unwrap_or(0.0);
        let speed = speed_text(v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0));
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = w.upgrade() {
                u.set_install_stage(SharedString::from(text.as_str()));
                u.set_install_prog(prog);
                u.set_install_speed(SharedString::from(speed.as_str()));
            }
        });
    })
}

/// 资源下载进度 → 资源页那一条进度（和安装进度分开，两页各自显示）
fn make_res_dl_emitter(weak: slint::Weak<AppWindow>) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        if event != "install-progress" {
            return;
        }
        let (label, explicit, pct) = progress_of(&v);
        let text = match explicit {
            Some(p) => format!("{label} {p:.0}%"),
            None => label,
        };
        let prog = pct.map(|p| (p / 100.0) as f32).unwrap_or(0.0);
        let speed = speed_text(v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0));
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = w.upgrade() {
                u.set_res_dl_stage(SharedString::from(text.as_str()));
                u.set_res_dl_prog(prog);
                u.set_res_dl_speed(SharedString::from(speed.as_str()));
            }
        });
    })
}

