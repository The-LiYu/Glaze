//! Glaze 启动器入口：只负责初始化、拼装首页初始数据、把各页回调注册交给 src/ui/。
//! 具体实现按职责拆分：boot（启动期）、model（数据模型）、util（纯函数）、
//! runtime（进程内共享状态）、ui（各页回调与公共件）。

// release 版不要弹黑色控制台窗口（调试版保留，方便看 eprintln）
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod auth;
mod boot;
mod cache;
mod changelog;
mod crash;
mod curseforge;
mod error_report;
mod install_log;
mod instance;
mod java;
mod localize;
mod logging;
mod mc;
mod mcmod;
mod model;
mod modrinth;
mod net;
mod paths;
mod prelude;
mod report;
mod runtime;
mod settings;
mod skin;
mod skin3d;
mod ui;
mod update;
mod util;
mod window_state;

use prelude::*;

// net / settings / mc::launch 里按 crate::USER_AGENT 引用，这里保持同一路径
pub(crate) use boot::USER_AGENT;

fn run_bisect_recovery(settings: &settings::Settings) -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.set_ver_text(SharedString::from(concat!("v", env!("CARGO_PKG_VERSION"))));
    ui.set_cfg_theme(SharedString::from(settings.theme.as_str()));
    ui::mods::bind_recovery(&ui);
    let weak = ui.as_weak();
    ui.on_quit(move || {
        let Some(u) = weak.upgrade() else { return };
        if ui::mods::bisect::busy() && !ui::mods::bisect::exit_with_record_allowed() {
            u.set_toast_text(SharedString::from("请先恢复原始状态或明确保留恢复记录后退出"));
            u.set_show_toast(true);
            return;
        }
        let _ = u.hide();
        let _ = slint::quit_event_loop();
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(u) = weak.upgrade() {
            if ui::mods::bisect::busy() && !ui::mods::bisect::exit_with_record_allowed() {
                u.set_toast_text(SharedString::from("请先恢复原始状态或明确保留恢复记录后退出"));
                u.set_show_toast(true);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
        }
        slint::CloseRequestResponse::HideWindow
    });
    ui.show()?;
    ui::mods::bisect::startup_recovery(&ui);
    ui.set_toast_text(SharedString::from("完成辅助排错恢复后，请退出并重新打开 Glaze 进入正常模式"));
    ui.set_show_toast(true);
    window_state::restore(ui.window(), settings);
    ui.run()
}

fn main() -> Result<(), slint::PlatformError> {
    let update_receipt = update::take_receipt();
    let shortcut = match mc::install::shortcut::parse_args(std::env::args_os()) {
        Ok(target) => target,
        Err(err) => {
            boot::shortcut_notice(&format!("快捷方式无效：{err}"));
            return Ok(());
        }
    };
    if shortcut.is_some() && std::env::vars_os().any(|(key, _)| key.to_string_lossy().to_ascii_uppercase().starts_with("GLAZE_")) {
        boot::shortcut_notice("快捷启动不允许与 GLAZE 调试环境变量混用，已取消。");
        return Ok(());
    }
    if !ensure_single_instance(shortcut.is_some()) {
        return Ok(());
    }
    let root = paths::init();
    let mut settings = settings::Settings::load();
    // G12 interrupted transactions take precedence over all normal initialisation.
    // Recovery mode binds only recovery/exit callbacks: do not probe Java, start background
    // downloads or updates, run debug auto-actions, or write the active game root.
    if !matches!(mc::install::bisect::discover(), Ok(records) if records.is_empty()) {
        return run_bisect_recovery(&settings);
    }
    if let Some(target) = shortcut.as_ref() {
        let resolved = match target.resolve(&settings) {
            Ok(resolved) => resolved,
            Err(err) => {
                boot::release_single_instance();
                boot::shortcut_notice(&format!("无法定位快捷方式中的实例：{err}"));
                return Ok(());
            }
        };
        // 用户主动点击的快捷方式已指定注册的游戏根；只允许这个根，不回退到默认根。
        if settings.active_root != resolved.root_id {
            settings.active_root = resolved.root_id;
            if let Err(err) = settings.save() {
                boot::release_single_instance();
                boot::shortcut_notice(&format!("无法切换到快捷方式指定目录：{err}"));
                return Ok(());
            }
        }
    }
    // 调试用：GLAZE_ACC=<序号> 指定当前账号，方便截图不同账号的皮肤页
    if let Ok(i) = std::env::var("GLAZE_ACC") {
        if let Ok(i) = i.parse::<i64>() {
            if i >= 0 && (i as usize) < settings.accounts.len() {
                settings.selected_account = i;
            }
        }
    }
    paths::set_game_root(&settings.active_root_path().to_string_lossy());
    paths::set_cache_dir(&settings.cache_dir);
    let _ = paths::ensure_dirs();
    // 日志要在设置与目录就绪后初始化；panic hook 依赖它，必须排在后面
    logging::init(&settings);
    install_panic_hook();
    let gr = paths::game_dir();

    let manifest = load_manifest(&root);
    // 存一份全局快照，下载页列表统一从这里取（异步拉取成功后会被替换）
    set_manifest(manifest.clone());
    let mut versions = scan_versions(&gr, &manifest);
    // 上次拖拽排好的顺序优先（顺序是按根目录分别记的）
    apply_version_order(&mut versions, settings.version_order_of(&settings.active_root));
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
            let ver = j.version_label();
            (j.path, ver)
        })
        .collect();
    log_info!(
        "启动扫描：{} 个版本，{} 个 Java，{} 个账号",
        versions.len(),
        javas.len(),
        acc_list.len()
    );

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
        res_page: 1,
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
    // 首次打开新版本：弹出更新日志，并记下已经看过的版本
    {
        let current_version = env!("CARGO_PKG_VERSION");
        if settings.seen_version.trim_start_matches(['v', 'V']) != current_version {
            let notes = changelog::current()
                .unwrap_or_else(|| "本次更新暂无更新日志。".into());
            ui.set_changelog_version(SharedString::from(format!("v{current_version}")));
            ui.set_changelog_blocks(ModelRc::new(VecModel::from(changelog::render(&notes))));
            ui.set_show_changelog(true);
            settings.seen_version = current_version.to_string();
            // 重新读取后再写，避免把调试钩子对 settings 的临时修改一起落盘
            let mut cfg = settings::Settings::load();
            cfg.seen_version = current_version.to_string();
            if let Err(e) = cfg.save() {
                log_warn!("保存启动器版本失败：{e}");
            }
        }
    }
    ui.set_cfg_mirror(SharedString::from(settings.mirror.as_str()));
    net::set_proxy(net::ProxyConfig::from_settings(&settings));
    ui.set_cfg_proxy_enabled(settings.proxy_enabled);
    ui.set_cfg_proxy_mode(SharedString::from(settings.proxy_mode.as_str()));
    ui.set_cfg_proxy_url(SharedString::from(settings.proxy_url.as_str()));
    ui.set_cfg_theme(SharedString::from(settings.theme.as_str()));
    // CurseForge Key 来源与个人 key：灌进全局，界面同时记一份「填没填」
    curseforge::set_mode(&settings.curseforge_key_mode);
    curseforge::set_key(&settings.curseforge_key);
    ui.set_cfg_cf_key(SharedString::from(settings.curseforge_key.as_str()));
    ui.set_cfg_cf_mode(SharedString::from(settings.curseforge_key_mode.as_str()));
    ui.set_cf_key_set(curseforge::has_key());
    ui.set_cfg_cache_limit(settings.cache_limit_mib.min(i32::MAX as u32) as i32);
    ui.set_cfg_cache(SharedString::from(settings.cache_dir.as_str()));
    ui.set_cfg_java(SharedString::from(settings.java_path.as_str()));
    ui.set_cfg_threads(SharedString::from(settings.download_threads.to_string()));
    ui.set_cfg_auto_memory(settings.auto_memory);
    ui.set_cfg_memory(settings.memory_mb as i32);
    ui.set_cfg_optimize(settings.optimize_jvm);
    ui.set_cfg_isolation(settings.version_isolation);
    ui.set_cfg_update_dialog(settings.update_dialog);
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


    // 各页回调统一在 src/ui/ 下注册
    ui::home::bind(&ui, state.clone());
    ui::resource::bind(&ui, state.clone());
    ui::account::bind(&ui, state.clone());
    ui::settings::bind(&ui, state.clone());
    ui::version::bind(&ui, state.clone());
    ui::mods::bind(&ui);
    ui::install::bind(&ui, state.clone());
    ui::downloads::bind(&ui);
    ui::error::bind(&ui);
    ui::update::bind(&ui);
    ui::shell::bind(&ui, state.clone());
    ui::servers::bind(&ui, state.clone());

    // 下载页清单是空的（首次运行、挪了启动器目录、清过缓存）就从官方拉一份补上
    if state.borrow().manifest.is_empty() {
        ui::home::fetch_manifest_async(&ui, false);
    }






    // ===== 资源页：搜索 / 筛选 / 下载 =====
















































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
                log_trace!("skin3d 渲染耗时 {:?}", t0.elapsed());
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
        log_info!("[repair] {id} 缺失 {before} 项");
        {
            let rt = tokio::runtime::Runtime::new().expect("build runtime");
            let prog = net::Progress::new("补齐缺失文件");
            match rt.block_on(mc::install::repair(None, &cfg, &id, &prog)) {
                Ok(_) => {
                    let left = mc::install::missing_files(&id);
                    eprintln!("[repair] 完成，剩余缺失 {left}");
                    log_info!("[repair] 完成，剩余缺失 {left}");
                }
                Err(e) => {
                    eprintln!("[repair] 失败：{e}");
                    log_error!("[repair] 失败：{e}");
                }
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
            "error" => {
                // 调试用：直接看错误弹窗（GLAZE_UI=error）
                ui::error::show_error(
                    &ui,
                    error_report::ErrorContext {
                        title: "游戏异常退出".into(),
                        brief: "内存不足（OutOfMemoryError）".into(),
                        detail: "建议：当前分配 4096 MB，到设置里调大内存后重试。\n出处：versions/demo/logs/latest.log".into(),
                        exit_code: Some(1),
                        ..Default::default()
                    },
                );
            }
            "launching" => {
                // 调试用：只看启动遮罩的淡入与徽标呼吸（GLAZE_UI=launching）
                ui.set_sel_name(SharedString::from("故宫"));
                ui.set_launch_stage(SharedString::from("检测 Java 环境"));
                ui.set_launching(true);
            }
            "prog" => {
                // 下载管理预览：GLAZE_PROG / GLAZE_SPEED 控制当前阶段进度与速度。
                ui.set_page(7);
                let progress = std::env::var("GLAZE_PROG")
                    .ok()
                    .and_then(|s| s.parse::<f32>().ok())
                    .unwrap_or(0.42);
                ui.set_install_task(DownloadTask {
                    name: "1.20.2-Forge_48.1.0".into(),
                    kind: "游戏安装".into(),
                    stage: "下载游戏文件".into(),
                    recent: "获取版本信息   ·   准备依赖库   ·   准备资源文件".into(),
                    progress: progress.clamp(0.0, 1.0),
                    speed: std::env::var("GLAZE_SPEED").unwrap_or_else(|_| "8.4 MB/s".into()).into(),
                    volume: format!("{:.1} MB / 500 MB", progress * 500.0).into(),
                    remaining: "136 / 384 个".into(),
                    ..Default::default()
                });
                ui.set_resource_task(DownloadTask {
                    name: "sodium-fabric-0.6.13+mc1.21.4.jar".into(),
                    kind: "资源下载".into(),
                    stage: "下载资源文件".into(),
                    indeterminate: true,
                    ..Default::default()
                });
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
            "syncskin" => {
                // 调试用：直接触发「从皮肤站同步」（GLAZE_UI=syncskin，配 GLAZE_ACC 指定账号）
                ui.set_page(5);
                ui.invoke_sync_skin();
            }
            "export" => {
                // 调试用：直接开导出面板（GLAZE_UI=export，GLAZE_VER 指定版本名）
                ui.set_page(3);
                let name = std::env::var("GLAZE_VER").unwrap_or_else(|_| "catkingdom".into());
                ui.invoke_select_version(SharedString::from(name));
                ui.invoke_open_export();
            }
            "edit" => {
                ui.set_edit_note(false);
                ui.set_edit_title(SharedString::from("重命名版本"));
                ui.set_edit_value(SharedString::from("故宫"));
                ui.set_show_edit(true);
            }
            "del" => ui.set_show_del(true),
            "changelog" => {
                // 调试用：直接看首次打开新版本的更新日志弹窗（GLAZE_UI=changelog）
                let notes = changelog::current()
                    .unwrap_or_else(|| "本次更新暂无更新日志。".into());
                ui.set_changelog_version(SharedString::from(concat!("v", env!("CARGO_PKG_VERSION"))));
                ui.set_changelog_blocks(ModelRc::new(VecModel::from(changelog::render(&notes))));
                ui.set_show_changelog(true);
            }
            "rootedit" => {
                // 调试用：游戏目录改名弹窗（GLAZE_UI=rootedit）
                ui.set_root_edit_id(SharedString::from("r1796044389407"));
                ui.set_root_edit_value(SharedString::from("原版"));
                ui.set_show_root_edit(true);
            }
            "clean" => {
                // 调试用：设置页 + 清理缓存确认弹窗（GLAZE_UI=clean）
                ui.set_page(4);
                ui.set_show_clean(true);
            }
            "update" | "updatedlg" | "updatehome" => {
                // 调试用：设置页更新分区 / 更新确认弹窗 / 首页提示条（GLAZE_UI=update|updatedlg|updatehome）
                ui.set_page(if state == "updatehome" { 0 } else { 4 });
                ui.set_update_status(SharedString::from("available"));
                ui.set_update_version(SharedString::from("v9.9.9"));
                let notes = changelog::current().unwrap_or_else(|| "- 调试用更新说明\n- 修复了一些问题".into());
                ui.set_update_blocks(ModelRc::new(VecModel::from(changelog::render(&notes))));
                ui.set_update_msg(SharedString::from("发现新版本 v9.9.9"));
                if state == "updatedlg" {
                    ui.set_show_update(true);
                }
            }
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
                log_trace!(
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
    if let Some(receipt) = update_receipt {
        update::confirm_startup(receipt);
    }
    crate::ui::pack::bind(&ui);
    if let Some(target) = shortcut {
        // 在窗口与所有普通启动回调就绪后，再核验原证明并启动精确实例。
        ui::shell::dispatch_shortcut(&ui, target);
    }
    // 启动后静默检查更新（调试钩子指定假更新时不覆盖）
    if !matches!(
        std::env::var("GLAZE_UI").as_deref(),
        Ok("update") | Ok("updatedlg") | Ok("updatehome")
    ) {
        ui::update::startup_check(&ui);
    }
    apply_window_icon();
    apply_rounded_corners();
    // 窗口按上次关闭时的尺寸打开，并且每次都摆到屏幕正中
    window_state::restore(ui.window(), &settings);
    window_state::restore_deferred(&ui, settings.clone());
    window_state::watch_close(&ui);
    let result = ui.run();
    log_info!("Glaze 退出");
    result
}
