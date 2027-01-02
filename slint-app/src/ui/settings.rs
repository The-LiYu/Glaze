//! 设置页：游戏目录、缓存目录、Java、全局配置

use crate::prelude::*;

use crate::cache;

pub(crate) fn save_root_change(
    cfg: &settings::Settings,
    switch: bool,
    apply: impl FnOnce(&std::path::Path),
) -> Result<(), String> {
    let path = cfg.active_root_path();
    if switch && cfg.load_error.is_none() {
        let game = paths::resolve_game_root(&path.to_string_lossy()).unwrap_or_else(paths::default_game_root);
        paths::ensure_game_dirs(&game)
            .map_err(|e| format!("无法初始化游戏目录：{e}"))?;
    }
    cfg.save()?;
    if switch {
        apply(&path);
    }
    Ok(())
}

#[test]
fn failed_root_save_does_not_switch_runtime_path() {
    let cfg = settings::Settings {
        load_error: Some("fixture".into()),
        ..Default::default()
    };
    assert!(save_root_change(&cfg, true, |_| panic!("unexpected switch")).is_err());
}

#[test]
fn directory_preparation_rejects_files() {
    let file = std::env::current_exe().unwrap();
    assert!(paths::ensure_game_dirs(&file).is_err());
    assert!(paths::prepare_cache(file.to_str().unwrap()).is_err());
}

fn busy(u: &AppWindow) {
    u.set_toast_text("缓存正在使用，请稍后重试".into());
    u.set_show_toast(true);
}

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    let weak = ui.as_weak();
    cache::start(ui.get_cfg_cache_limit() as u32, move |root, size, freed| {
        let _ = weak.upgrade_in_event_loop(move |u| {
            if root != paths::cache_dir() { return; }
            u.set_cfg_cache_size(human_size(size).into());
            if let Some(bytes) = freed {
                let msg = if bytes == 0 { "没有可清理的缓存".into() }
                    else { format!("已清理 {}", human_size(bytes)) };
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
            }
        });
    });
    // 设置页「申请」按钮：浏览器打开 CurseForge 控制台（key 就在那页生成）
    ui.on_open_cf_console(|| open_url("https://console.curseforge.com/"));
    // 运行日志：直接打开 logs 目录，方便反馈时附带最新一份
    ui.on_open_logs(|| open_path(&paths::logs_dir(), false));
    // 游戏目录：添加（原生选目录）
    {
        let u = ui.as_weak();
        ui.on_add_root(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(&u)
                .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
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
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 游戏目录：移除
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_remove_root(move |id| {
            let Some(u) = u.upgrade() else { return };
            if crate::ui::resource::context_busy(&u) {
                u.set_toast_text("资源下载进行中，请完成或取消后再移除游戏目录".into());
                u.set_show_toast(true);
                return;
            }
            if u.get_launching() {
                u.set_toast_text(SharedString::from("游戏正在准备启动，请稍候再调整游戏目录"));
                u.set_show_toast(true);
                return;
            }
            if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(&u)
                .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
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
            let switch = cfg.active_root == id;
            if switch {
                cfg.active_root = cfg.game_roots[0].id.clone();
            }
            match save_root_change(&cfg, switch, |path| {
                paths::set_game_root(&path.to_string_lossy());
            }) {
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
                    crate::ui::servers::on_context_changed(&u);
                    crate::ui::version::cloning::on_context_changed(&u);
                    crate::ui::version::saves::on_context_changed(&u);
                    crate::ui::version::upgrade::on_context_changed(&u);
                    push_log(&u, &format!("[Glaze] 已移除游戏目录 {removed}"));
                    u.set_toast_text(SharedString::from(format!("已移除目录 {removed}")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 缓存目录
    {
        let u = ui.as_weak();
        ui.on_pick_cache(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            let picked = rfd::FileDialog::new().set_title("选择缓存目录（将在其中创建 Glaze-cache）").pick_folder();
            let Some(dir) = picked else { return };
            let raw = dir.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            let Ok(_guard) = cache::GATE.try_write() else { return busy(&u) };
            cfg.cache_dir = raw.clone();
            match paths::prepare_cache(&raw).and_then(|_| cfg.save()) {
                Ok(_) => {
                    paths::set_cache_dir(&raw);
                    u.set_cfg_cache(SharedString::from(raw.as_str()));
                    drop(_guard);
                    cache::refresh();
                    u.set_toast_text(SharedString::from("缓存目录已切换"));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    {
        let u = ui.as_weak();
        ui.on_reset_cache(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            let Ok(_guard) = cache::GATE.try_write() else { return busy(&u) };
            cfg.cache_dir = String::new();
            if let Err(e) = paths::prepare_cache("").and_then(|_| cfg.save()) {
                show_error_brief(&u, format!("保存失败：{e}"));
                return;
            }
            paths::set_cache_dir("");
            u.set_cfg_cache(SharedString::default());
            drop(_guard);
            cache::refresh();
            u.set_toast_text(SharedString::from("缓存目录已恢复默认"));
            u.set_show_toast(true);
        });
    }
    // 清理缓存：弹窗点「清理」后进来，删文件放线程里，别卡界面
    {
        let weak = ui.as_weak();
        ui.on_clean_cache(move || {
            let Some(u) = weak.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if !cache::manual() { busy(&u); }
        });
    }
    // Java 手动指定
    {
        let u = ui.as_weak();
        ui.on_pick_java(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            let picked = rfd::FileDialog::new()
                .set_title("选择 java.exe")
                .add_filter("Java 可执行文件", &["exe"])
                .pick_file();
            let Some(p) = picked else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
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
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    {
        let u = ui.as_weak();
        ui.on_reset_java(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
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
    {
        let u = ui.as_weak();
        ui.on_cfg_changed(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_cfg_isolation(settings::Settings::load().version_isolation);
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            let thread_text = u.get_cfg_threads();
            let (threads, empty_threads, invalid_threads) =
                match settings::parse_download_threads(&thread_text) {
                    settings::DownloadThreadsInput::Empty => (cfg.download_threads, true, false),
                    settings::DownloadThreadsInput::Valid(threads) => (threads, false, false),
                    settings::DownloadThreadsInput::Invalid => (32, false, true),
                };
            if invalid_threads {
                u.set_cfg_threads(SharedString::from("32"));
            }
            cfg.cache_limit_mib = u.get_cfg_cache_limit().max(0) as u32;
            cfg.download_threads = threads;
            cfg.theme = settings::normalize_theme(u.get_cfg_theme().as_ref()).into();
            cfg.auto_memory = u.get_cfg_auto_memory();
            cfg.memory_mb = u.get_cfg_memory().clamp(512, 65536) as u32;
            cfg.optimize_jvm = u.get_cfg_optimize();
            let prev_isolation = cfg.version_isolation;
            let want_isolation = u.get_cfg_isolation();
            let mut blocked_isolation: Option<&'static str> = None;
            if want_isolation != prev_isolation {
                if crate::ui::resource::context_busy(&u) {
                    u.set_cfg_isolation(prev_isolation);
                    blocked_isolation = Some("资源下载进行中，暂不可切换版本隔离");
                } else if crate::ui::version::cloning::busy() || u.get_clone_busy() {
                    u.set_cfg_isolation(prev_isolation);
                    blocked_isolation = Some("正在克隆实例，暂不可切换版本隔离");
                } else if crate::ui::version::saves::busy() || u.get_saves_busy() {
                    u.set_cfg_isolation(prev_isolation);
                    blocked_isolation = Some("正在执行存档操作，暂不可切换版本隔离");
                } else if crate::ui::version::upgrade::busy() || u.get_upgrade_busy() {
                    u.set_cfg_isolation(prev_isolation);
                    blocked_isolation = Some("正在升级整合包，暂不可切换版本隔离");
                } else {
                    cfg.version_isolation = want_isolation;
                }
            } else {
                cfg.version_isolation = want_isolation;
            }
            cfg.update_dialog = u.get_cfg_update_dialog();
            cfg.mirror = u.get_cfg_mirror().to_string();
            let proxy_enabled = u.get_cfg_proxy_enabled();
            let proxy_mode = settings::normalize_proxy_mode(u.get_cfg_proxy_mode().as_ref()).to_string();
            let proxy_url = u.get_cfg_proxy_url().trim().to_string();
            if proxy_enabled && proxy_mode == "custom" && !proxy_url.is_empty() {
                if let Err(msg) = settings::validate_proxy_url(&proxy_url) {
                    u.set_toast_text(SharedString::from(msg));
                    u.set_show_toast(true);
                    return;
                }
            }
            cfg.proxy_enabled = proxy_enabled;
            cfg.proxy_mode = proxy_mode;
            cfg.proxy_url = proxy_url;
            // CurseForge key：去掉粘贴时带进来的空白，空串表示不限（资源页会给提示）
            cfg.curseforge_key = u.get_cfg_cf_key().trim().to_string();
            let cf_mode = u.get_cfg_cf_mode().to_string();
            cfg.curseforge_key_mode = if cf_mode == "personal" { "personal".into() } else { "builtin".into() };
            let mode = u.get_cfg_window_mode().to_string();
            cfg.window_mode =
                if matches!(mode.as_str(), "window" | "maximized" | "fullscreen") { mode } else { "window".into() };
            // 宽高允许手输，非法输入就保留原值；上下限防止把窗口开到屏幕外
            let num = |s: SharedString, old: u32, lo: u32, hi: u32| -> u32 {
                s.trim().parse::<i64>().ok().map(|v| v.clamp(lo as i64, hi as i64) as u32).unwrap_or(old)
            };
            cfg.width = num(u.get_cfg_win_w(), cfg.width.max(320), 320, 7680);
            cfg.height = num(u.get_cfg_win_h(), cfg.height.max(240), 240, 4320);
            let show_toast = match cfg.save() {
                Ok(_) => {
                    net::set_proxy(net::ProxyConfig::from_settings(&cfg));
                    cache::set_limit(cfg.cache_limit_mib);
                    // key 与来源立刻生效：资源页提示条、详情页请求都用新值，不用重启
                    curseforge::set_mode(&cfg.curseforge_key_mode);
                    curseforge::set_key(&cfg.curseforge_key);
                    u.set_cf_key_set(curseforge::has_key());
                    // 下载页右上角的“下载源：…”要跟着立刻变，不用重启
                    u.set_mirror_tip(SharedString::from(mirror_tip_text(&cfg.mirror)));
                    if cfg.version_isolation != prev_isolation {
                        paths::invalidate_resource_context();
                        crate::ui::servers::on_context_changed(&u);
                        crate::ui::version::cloning::on_context_changed(&u);
                        crate::ui::version::saves::on_context_changed(&u);
                        crate::ui::version::upgrade::on_context_changed(&u);
                    }
                    if let Some(msg) = blocked_isolation {
                        u.set_toast_text(SharedString::from(msg));
                        true
                    } else if empty_threads {
                        false
                    } else {
                        u.set_toast_text(SharedString::from(if invalid_threads {
                            "下载并发线程无效，已恢复默认 32"
                        } else {
                            "设置已保存"
                        }));
                        true
                    }
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存设置失败：{e}"));
                    false
                }
            };
            if show_toast {
                u.set_show_toast(true);
            }
        });
    }
}
