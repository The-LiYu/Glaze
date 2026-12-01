//! Glaze · Slint 原型：UI + 真实数据读取，已接上真正的启动流程。

slint::include_modules!();

mod auth;
mod instance;
mod java;
mod mc;
mod net;
mod paths;
mod report;
mod settings;

use serde_json::Value;
use slint::{ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    matches!(
        id,
        "15w14a"
            | "1.rv-pre1"
            | "3d shareware v1.34"
            | "20w14infinite"
            | "22w13oneblockatatime"
            | "23w13a_or_b"
            | "24w14potato"
            | "25w14craftmine"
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
    let root = paths::init();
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
                })
                .collect::<Vec<_>>(),
        )));
    }
    ui.set_game_path(SharedString::from(gr.to_string_lossy().to_string()));
    ui.set_root_name(SharedString::from(
        gr.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
    ));
    ui.set_acc_name(SharedString::from(acc_name.clone()));
    ui.set_acc_initial(SharedString::from(
        acc_name.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
    ));
    ui.set_acc_sub(SharedString::from(if acc_kind.is_empty() {
        "登录后才能启动游戏".to_string()
    } else {
        format!("{acc_kind}账号")
    }));
    ui.set_cfg_mirror(SharedString::from(settings.mirror.as_str()));
    ui.set_cfg_threads(settings.download_threads as i32);
    ui.set_cfg_auto_memory(settings.auto_memory);
    ui.set_cfg_memory(settings.memory_mb as i32);
    ui.set_cfg_optimize(settings.optimize_jvm);
    ui.set_cfg_isolation(settings.version_isolation);
    ui.set_mirror_tip(SharedString::from(match settings.mirror.as_str() {
        "bmclapi" => "下载源：BMCLAPI 镜像",
        "custom" => "下载源：自定义镜像",
        _ => "下载源：官方",
    }));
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
        "未找到 Java。原型只探测了固定路径，完整的自适应 Java 检测未接。"
    } else {
        "以下 Java 由注册表、常见安装目录与配置扫描得到。"
    }));

    // 导航
    {
        let u = ui.as_weak();
        ui.on_nav(move |p| {
            if let Some(u) = u.upgrade() {
                u.set_page(p);
            }
        });
    }

    // 选版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_select_version(move |name| {
            let Some(u) = u.upgrade() else { return };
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
                    loader: SharedString::from(type_label(&v.kind)),
                    kind: type_index(&v.kind),
                    active: Some(i) == idx,
                })
                .collect();
            u.set_versions(ModelRc::new(VecModel::from(items)));
            if let Some(i) = idx {
                let v = &s.versions[i];
                u.set_sel_name(SharedString::from(v.name.as_str()));
                let l = loader_label(&v.loader_kind);
                u.set_sel_sub(SharedString::from(if l.is_empty() {
                    format!("Minecraft {}", v.mc)
                } else {
                    format!("Minecraft {} · {} {}", v.mc, l, v.loader_ver)
                }));
                u.set_sel_dir(SharedString::from(v.dir.to_string_lossy().to_string()));
                u.set_sel_note(SharedString::from(v.note.as_str()));
                u.set_sel_loader(SharedString::from(l));
                let mut badges: Vec<SharedString> = Vec::new();
                if !l.is_empty() {
                    badges.push(SharedString::from(format!(
                        "{} {}",
                        l, v.loader_ver
                    ).trim()));
                }
                if !v.mc.is_empty() {
                    badges.push(SharedString::from(format!("Minecraft {}", v.mc)));
                }
                if !v.pack.is_empty() {
                    badges.push(SharedString::from(v.pack.as_str()));
                }
                badges.push(SharedString::from("版本隔离"));
                u.set_sel_badges(ModelRc::new(VecModel::from(badges)));
            }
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
            let s = st.borrow();
            let q = u.get_dl_search().to_lowercase();
            let items = dl_items(&s, f.as_str(), &q);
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
            let s = st.borrow();
            let filter = u.get_dl_filter();
            let items = dl_items(&s, filter.as_str(), &q.to_lowercase());
            u.set_dl_search(q);
            u.set_dl_count(items.len() as i32);
            u.set_dl_items(ModelRc::new(VecModel::from(items)));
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
            u.set_launching(true);
            u.set_launch_prog(0.02);
            u.set_launch_stage(SharedString::from("正在准备 Java 与启动参数…"));
            push_log(&u, &format!("[Glaze] 准备启动 {name}"));

            let weak = u.as_weak();
            let emitter = make_emitter(weak.clone());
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
                let settings = settings::Settings::load();
                let account = pick_account(&settings);
                let res = rt.block_on(mc::launch::launch(Some(emitter), &settings, &account, &name));
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = weak.upgrade() {
                        u.set_launching(false);
                        match res {
                            Ok(r) => {
                                push_log(&u, &format!("[Glaze] 已拉起游戏，pid={} ", r.pid));
                                u.set_toast_text(SharedString::from("游戏已启动"));
                            }
                            Err(e) => {
                                push_log(&u, &format!("[Glaze] 启动失败：{e}"));
                                u.set_toast_text(SharedString::from(format!("启动失败：{e}")));
                            }
                        }
                        u.set_show_toast(true);
                    }
                });
            });
        });
    }

    // 导入整合包（占位）
    {
        let u = ui.as_weak();
        ui.on_pick_pack(move || {
            if let Some(u) = u.upgrade() {
                u.set_toast_text(SharedString::from("导入 .mrpack：原型阶段未接"));
                u.set_show_toast(true);
            }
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
            match cfg.save() {
                Ok(_) => {
                    u.set_toast_text(SharedString::from("设置已保存"));
                }
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("保存设置失败：{e}")));
                }
            }
            u.set_show_toast(true);
        });
    }

    if let Ok(pg) = std::env::var("GLAZE_PAGE") {
        ui.set_page(pg.parse().unwrap_or(0));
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
        .map(|(id, kind, date)| DlItem {
            ver_id: SharedString::from(id.as_str()),
            kind: SharedString::from(kind.as_str()),
            date: SharedString::from(date.as_str()),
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
