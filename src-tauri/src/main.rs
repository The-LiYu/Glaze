#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod auth;
mod cmds;
mod instance;
mod java;
mod mc;
mod net;
mod paths;
mod settings;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::Manager;

/// CLI 的进度行打印（每 800ms 一行），返回停止句柄
fn spawn_printer(prog: &net::Progress) -> Arc<AtomicBool> {
    let watching = prog.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::spawn(move || {
        while !stop2.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(800));
            let s = watching.snapshot(0);
            let pct = if s.bytes_total > 0 {
                s.bytes_done as f64 / s.bytes_total as f64 * 100.0
            } else if s.files_total > 0 {
                s.files_done as f64 / s.files_total as f64 * 100.0
            } else {
                0.0
            };
            println!(
                "[{:>5.1}%] {} {}/{} 文件 {} / {}",
                pct,
                s.label,
                s.files_done,
                s.files_total,
                s.bytes_done / 1048576,
                s.bytes_total / 1048576
            );
        }
    });
    stop
}

/// 无界面模式：Glaze.exe --install <版本>，便于脚本化安装与自检
fn run_cli(args: &[String]) -> Option<i32> {
    // 自检用：临时指定游戏根，不写进配置
    let root_override = args
        .iter()
        .position(|a| a == "--game-root")
        .and_then(|p| args.get(p + 1))
        .cloned();
    let apply_root = |s: &settings::Settings| match &root_override {
        Some(dir) => paths::set_game_root(dir),
        None => paths::set_game_root(&s.active_root_path().to_string_lossy()),
    };
    if args.iter().any(|a| a == "--list-versions") {
        let settings = settings::Settings::load();
        paths::set_cache_dir(&settings.cache_dir);
        let _ = paths::ensure_dirs();
        let mirror = net::Mirror::from_settings(&settings);
        let rt = tokio::runtime::Runtime::new().expect("创建 tokio 运行时失败");
        return Some(match rt.block_on(mc::install::fetch_manifest(&mirror, true)) {
            Ok(m) => {
                let mut counts = std::collections::BTreeMap::new();
                for v in &m.versions {
                    *counts
                        .entry(mc::install::category(&v.id, &v.kind, &v.release_time))
                        .or_insert(0usize) += 1;
                }
                println!("清单共 {} 个版本", m.versions.len());
                for (k, n) in &counts {
                    println!("  {k}: {n}");
                }
                println!("愚人节版：");
                for v in &m.versions {
                    if mc::install::category(&v.id, &v.kind, &v.release_time) == "april_fools" {
                        println!("  {} | {} | {}", v.id, v.kind, v.release_time);
                    }
                }
                0
            }
            Err(e) => {
                eprintln!("拉取清单失败：{e}");
                1
            }
        });
    }
    if let Some(pos) = args.iter().position(|a| a == "--install") {
        let id = match args.get(pos + 1) {
            Some(v) => v.clone(),
            None => {
                eprintln!("用法：Glaze.exe --install <版本号>");
                return Some(2);
            }
        };
        let target = args.get(pos + 2).cloned().unwrap_or_else(|| id.clone());
        let settings = settings::Settings::load();
        paths::set_cache_dir(&settings.cache_dir);
        apply_root(&settings);
        let _ = paths::ensure_dirs();
        let prog = net::Progress::new("安装");
        let stop = spawn_printer(&prog);
        let rt = tokio::runtime::Runtime::new().expect("创建 tokio 运行时失败");
        let result = rt.block_on(mc::install::install(None, &settings, &id, &target, &prog));
        stop.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(900));
        return Some(match result {
            Ok(()) => {
                println!("安装完成：{target}");
                0
            }
            Err(e) => {
                eprintln!("安装失败：{e}");
                1
            }
        });
    }
    // 列某个原版可用的加载器版本：--loader-versions <forge|neoforge|fabric|quilt> <原版版本>
    if let Some(pos) = args.iter().position(|a| a == "--loader-versions") {
        let usage = "用法：Glaze.exe --loader-versions <forge|neoforge|fabric|quilt> <原版版本> [--game-root <目录>]";
        let Some(kind_s) = args.get(pos + 1) else {
            eprintln!("{usage}");
            return Some(2);
        };
        let Some(mc) = args.get(pos + 2) else {
            eprintln!("{usage}");
            return Some(2);
        };
        let Some(kind) = mc::loader::Kind::parse(kind_s) else {
            eprintln!("不认识的加载器：{kind_s}（支持 forge / neoforge / fabric / quilt）");
            return Some(2);
        };
        let settings = settings::Settings::load();
        paths::set_cache_dir(&settings.cache_dir);
        apply_root(&settings);
        let _ = paths::ensure_dirs();
        let mirror = net::Mirror::from_settings(&settings);
        let rt = tokio::runtime::Runtime::new().expect("创建 tokio 运行时失败");
        return Some(match rt.block_on(mc::loader::versions(&mirror, kind, mc)) {
            Ok(list) => {
                println!("{} {}：{} 个可用版本（新的在前）", kind.label(), mc, list.len());
                for v in list.iter().take(40) {
                    println!("  {v}");
                }
                0
            }
            Err(e) => {
                eprintln!("拉取加载器版本失败：{e}");
                1
            }
        });
    }
    // 装加载器：--install-loader <forge|neoforge|fabric|quilt> <原版版本> [加载器版本] [实例名]
    if let Some(pos) = args.iter().position(|a| a == "--install-loader") {
        let usage =
            "用法：Glaze.exe --install-loader <forge|neoforge|fabric|quilt> <原版版本> [加载器版本] [实例名] [--game-root <目录>]";
        let Some(kind_s) = args.get(pos + 1) else {
            eprintln!("{usage}");
            return Some(2);
        };
        let Some(mc) = args.get(pos + 2) else {
            eprintln!("{usage}");
            return Some(2);
        };
        let Some(kind) = mc::loader::Kind::parse(kind_s) else {
            eprintln!("不认识的加载器：{kind_s}（支持 forge / neoforge / fabric / quilt）");
            return Some(2);
        };
        let ver = args.get(pos + 3).cloned().unwrap_or_default();
        let name = args.get(pos + 4).cloned().unwrap_or_default();
        let settings = settings::Settings::load();
        paths::set_cache_dir(&settings.cache_dir);
        apply_root(&settings);
        let _ = paths::ensure_dirs();
        let prog = net::Progress::new("准备中");
        let stop = spawn_printer(&prog);
        let rt = tokio::runtime::Runtime::new().expect("创建 tokio 运行时失败");
        let started = std::time::Instant::now();
        let result = rt.block_on(mc::loader::install(None, &settings, kind, mc, &ver, &name, &prog));
        stop.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(900));
        return Some(match result {
            Ok(r) => {
                println!(
                    "安装完成：{}（{} {}，原版 {}，用时 {}s）",
                    r.name,
                    r.loader,
                    r.version,
                    r.mc,
                    started.elapsed().as_secs()
                );
                0
            }
            Err(e) => {
                eprintln!("安装加载器失败：{e}");
                1
            }
        });
    }
    if let Some(pos) = args.iter().position(|a| a == "--launch") {
        let id = match args.get(pos + 1) {
            Some(v) => v.clone(),
            None => {
                eprintln!("用法：Glaze.exe --launch <版本号> [离线用户名]");
                return Some(2);
            }
        };
        let name = args.get(pos + 2).cloned().unwrap_or_else(|| "TestPlayer".to_string());
        let base = settings::Settings::load();
        // 先切到正确的游戏根，实例配置才找得到
        paths::set_cache_dir(&base.cache_dir);
        apply_root(&base);
        let _ = paths::ensure_dirs();
        let settings = instance::effective(&base, &id);
        let account = settings::Account::offline(&name);
        let rt = tokio::runtime::Runtime::new().expect("创建 tokio 运行时失败");
        return Some(match rt.block_on(mc::launch::launch(None, &settings, &account, &id)) {
            Ok(r) => {
                println!("已启动 PID {}（{}）", r.pid, r.command.chars().take(160).collect::<String>());
                std::thread::sleep(Duration::from_secs(15));
                0
            }
            Err(e) => {
                eprintln!("启动失败：{e}");
                1
            }
        });
    }
    None
}

/// 关掉 WebView2 自带的表单记忆：填备注时不再弹出以前输过的值
#[cfg(windows)]
fn disable_webview_autofill(w: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings4;
    use windows_core::Interface;
    let _ = w.with_webview(|webview| unsafe {
        let step = || -> Result<(), String> {
            let core = webview
                .controller()
                .CoreWebView2()
                .map_err(|e| format!("CoreWebView2: {e}"))?;
            let settings = core.Settings().map_err(|e| format!("Settings: {e}"))?;
            let s4 = settings
                .cast::<ICoreWebView2Settings4>()
                .map_err(|e| format!("cast Settings4: {e}"))?;
            s4.SetIsGeneralAutofillEnabled(false)
                .map_err(|e| format!("SetIsGeneralAutofillEnabled: {e}"))?;
            let _ = s4.SetIsPasswordAutosaveEnabled(false);
            Ok(())
        };
        match step() {
            Ok(()) => eprintln!("[autofill] 已关闭表单记忆"),
            Err(e) => eprintln!("[autofill] 关闭失败：{e}"),
        }
    });
}

#[cfg(not(windows))]
fn disable_webview_autofill(_w: &tauri::WebviewWindow) {}

fn main() {
    paths::init();
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = run_cli(&args) {
        std::process::exit(code);
    }
    let loaded = settings::Settings::load();
    paths::set_cache_dir(&loaded.cache_dir);
    paths::set_game_root(&loaded.active_root_path().to_string_lossy());
    let _ = paths::ensure_dirs();
    let migrated = mc::loader::migrate_inherited_instances();
    if migrated > 0 {
        eprintln!("[merge] 已把 {migrated} 个实例的底座 json 内联合并");
    }

    tauri::Builder::default()
        .manage(cmds::AppState {
            settings: Mutex::new(loaded),
            install: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            cmds::bootstrap,
            cmds::update_settings,
            cmds::list_versions,
            cmds::fetch_versions,
            cmds::refresh_manifest,
            cmds::install_version,
            cmds::repair_version,
            cmds::loader_versions,
            cmds::install_loader,
            cmds::rename_version,
            cmds::pick_folder,
            cmds::stop_game,
            cmds::open_folder,
            cmds::add_game_root,
            cmds::remove_game_root,
            cmds::rename_game_root,
            cmds::switch_game_root,
            cmds::cancel_install,
            cmds::delete_version,
            cmds::set_version_note,
            cmds::get_instance_settings,
            cmds::save_instance_settings,
            cmds::version_detail,
            cmds::detect_java,
            cmds::ms_login_start,
            cmds::add_offline_account,
            cmds::select_account,
            cmds::remove_account,
            cmds::skin_info,
            cmds::skin_upload,
            cmds::skin_set_local,
            cmds::skin_preview,
            cmds::account_heads,
            cmds::pick_image,
            cmds::launch_game,
            cmds::open_path,
            cmds::open_url,
            cmds::read_log
        ])
        .setup(|app| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_focus();
                disable_webview_autofill(&w);
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}









