//! 窗口壳与启动：最小化、最大化、关闭、账号入口、启动 / 停止

use crate::prelude::*;

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, _state: Rc<RefCell<AppState>>) {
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
                if let Some(msg) = crate::ui::resource::busy_message(&u) {
                    u.set_toast_text(msg.into());
                    u.set_show_toast(true);
                    return;
                }
                if u.get_del_busy() {
                    u.set_toast_text(SharedString::from(
                        "正在备份并删除版本，请等待完成后再关闭启动器",
                    ));
                    u.set_show_toast(true);
                    return;
                }
                if u.get_mod_batch_busy() {
                    u.set_toast_text(SharedString::from(
                        "正在执行 Mod 批量更新或回滚，请等待完成后再关闭启动器",
                    ));
                    u.set_show_toast(true);
                    return;
                }
                if u.get_clone_busy() || crate::ui::version::cloning::busy() {
                    u.set_toast_text(SharedString::from(
                        "正在克隆实例，请等待完成或取消后再关闭启动器",
                    ));
                    u.set_show_toast(true);
                    return;
                }
                if u.get_saves_busy() || crate::ui::version::saves::busy() {
                    u.set_toast_text(SharedString::from(
                        "正在执行存档操作，请等待完成或取消后再关闭启动器",
                    ));
                    u.set_show_toast(true);
                    return;
                }
                if u.get_upgrade_busy() || crate::ui::version::upgrade::busy() {
                    u.set_toast_text(SharedString::from(
                        "正在升级整合包，请等待完成或取消后再关闭启动器",
                    ));
                    u.set_show_toast(true);
                    return;
                }
                if u.get_health_busy() || crate::ui::version::health::busy() {
                    u.set_toast_text(SharedString::from("正在检查或修复实例，请等待完成或取消后再关闭启动器"));
                    u.set_show_toast(true);
                    return;
                }
                if crate::ui::mods::bisect::busy() && !crate::ui::mods::bisect::exit_with_record_allowed() {
                    u.set_toast_text(SharedString::from("辅助排错事务未完成，请恢复原始状态或明确保留恢复记录后再退出"));
                    u.set_show_toast(true);
                    return;
                }
                // 自绘关闭按钮不会触发系统的 close_requested，尺寸得自己记
                crate::window_state::capture(u.window());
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
    // 普通启动、服务器直连共享同一真实流程与互斥保护。
    {
        let weak = ui.as_weak();
        ui.on_launch(move || {
            let Some(u) = weak.upgrade() else { return };
            launch_selected(u, None, None);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_server_launch(move |address, expected_root, expected_version| {
            let Some(u) = weak.upgrade() else { return };
            let root = paths::game_dir();
            // 只允许用户刚确认的当前上下文，不将旧对话的服务器目标应用于其他实例。
            if expected_version.is_empty() || u.get_sel_name() != expected_version
                || root.to_string_lossy().as_ref() != expected_root.as_str()
            {
                u.set_toast_text("服务器直连目标已变化，请重新选择实例并确认".into());
                u.set_show_toast(true);
                return;
            }
            let direct = match mc::install::servers::parse_address(address.as_str()) {
                Ok(v) => v,
                Err(err) => {
                    u.set_toast_text(SharedString::from(err));
                    u.set_show_toast(true);
                    return;
                }
            };
            let Some(proof) = crate::ui::servers::take_confirmed_support(address.as_str(), expected_root.as_str(), expected_version.as_str()) else {
                u.set_toast_text("缺少有效直连确认，请重新选择实例和服务器".into());
                u.set_show_toast(true);
                return;
            };
            if let Err(err) = mc::install::servers::verify_support_unchanged(&root, expected_version.as_str(), &proof) {
                u.set_toast_text(SharedString::from(err));
                u.set_show_toast(true);
                return;
            }
            launch_selected(u, Some((direct, proof)), None);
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
                    push_log(&u, &format!("[Glaze] 关闭失败：{e}"));
                    if mc::launch::game_info().is_some() {
                        u.set_toast_text(SharedString::from(format!("结束游戏失败：{e}")));
                    } else {
                        u.set_game_running(false);
                        u.set_game_time(SharedString::from("00:00"));
                        u.set_toast_text(SharedString::from("游戏进程已退出"));
                    }
                }
            }
            u.set_show_toast(true);
        });
    }
}

/// 冷启动快捷方式只接受原真实身份，任何错误都不调用普通启动。
pub(crate) fn dispatch_shortcut(ui: &AppWindow, target: mc::install::shortcut::ShortcutTarget) {
    let cfg = settings::Settings::load();
    let resolved = match target.resolve(&cfg) {
        Ok(resolved) => resolved,
        Err(err) => {
            show_error_brief(ui, format!("快捷启动目标不可用：{err}"));
            return;
        }
    };
    if cfg.active_root != resolved.root_id {
        show_error_brief(ui, "快捷启动目录已变化，请重试");
        return;
    }
    // 比较经句柄核实的实际目录身份，不使用原始路径文本判断大小写或规范化路径。
    if let Err(err) = target.verify_selected(&cfg, &resolved.root, &resolved.version).and_then(|()| target.verify_selected(&cfg, &paths::game_dir(), &resolved.version)) {
        show_error_brief(ui, format!("快捷启动目标已变化：{err}"));
        return;
    }
    ui.invoke_select_version(SharedString::from(resolved.version.as_str()));
    if ui.get_sel_name().as_str() != resolved.version.as_str() {
        show_error_brief(ui, "未能选中快捷方式指定实例，已取消启动");
        return;
    }
    if let Err(err) = target.verify_selected(&cfg, &paths::game_dir(), &resolved.version) {
        show_error_brief(ui, format!("快捷启动目标已变化：{err}"));
        return;
    }
    if cfg.current_account().is_none() {
        ui.set_show_account(true);
        ui.set_toast_text("请先登录或选择账号，再手动启动指定实例".into());
        ui.set_show_toast(true);
        return;
    }
    launch_selected(ui.clone_strong(), None, Some(target));
}

/// 普通启动、直连与快捷启动共享已有保护；附加目标仅本次请求持有，不持久化或复用。
fn launch_selected(u: AppWindow, direct: Option<(mc::install::servers::ServerAddress, Box<mc::install::servers::SupportProof>)>, shortcut: Option<mc::install::shortcut::ShortcutTarget>) {
    let name = u.get_sel_name().to_string();
    if name.is_empty() {
        u.set_toast_text(SharedString::from("先从左侧选一个版本"));
        u.set_show_toast(true);
        return;
    }
    if u.get_del_busy()
        || crate::ui::version::missing::busy_reason(&paths::game_dir(), &name)
            == Some(crate::ui::version::missing::BusyReason::Delete)
    {
        u.set_toast_text(SharedString::from("正在备份并删除版本，请等待完成后再启动"));
        u.set_show_toast(true);
        return;
    }
    if let Some(msg) =
        crate::ui::mods::busy_conflict_for_launch(&u, &paths::game_dir(), &name)
    {
        u.set_toast_text(SharedString::from(msg));
        u.set_show_toast(true);
        return;
    }
    if let Some(msg) =
        crate::ui::version::cloning::busy_conflict_for_launch(&u, &paths::game_dir(), &name)
            .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
            .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
            .or_else(|| crate::ui::version::health::busy_message_if_busy(&u))
            .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
    {
        u.set_toast_text(SharedString::from(msg));
        u.set_show_toast(true);
        return;
    }
    if u.get_launching() || u.get_game_running() {
        u.set_toast_text(SharedString::from("游戏正在启动或已经运行"));
        u.set_show_toast(true);
        return;
    }
    u.set_launching(true);
    u.set_launch_stage(SharedString::from("正在准备 Java 与启动参数…"));
    push_log(&u, &format!("[Glaze] 准备启动 {name}"));
    if let Ok(mut g) = LAST_EXIT.lock() {
        *g = None;
    }

    let game_root = paths::game_dir();
    let request_generation = next_launch_request();
    let weak = u.as_weak();
    let emitter = make_emitter(weak.clone(), request_generation);
    let ver = SharedString::from(name.as_str());
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if !launch_request_current(request_generation) { return; }
                    if let Some(u) = weak.upgrade() {
                        u.set_launching(false);
                        show_error_brief(&u, format!("无法创建运行时：{e}"));
                    }
                });
                return;
            }
        };
        let settings = instance::effective(&settings::Settings::load(), &name);
        let res = if shortcut.is_some() && settings.current_account().is_none() {
            Err("快捷启动所需账号不可用，请重新登录".to_string())
        } else {
            let account = pick_account(&settings);
            rt.block_on(mc::launch::launch(Some(emitter), &settings, &account, &name, &game_root, direct.as_ref().map(|(addr, proof)| (addr, proof.as_ref())), shortcut.as_ref()))
        };
        let _ = slint::invoke_from_event_loop(move || {
            if !launch_request_current(request_generation) { return; }
            if let Some(u) = weak.upgrade() {
                u.set_launching(false);
                match res {
                    Ok(r) => {
                        // 进程可能已经崩了（依赖冲突、缺文件），退出事件先到就别再画"运行中"
                        let early = LAST_EXIT.lock().ok().and_then(|g| *g);
                        log_info!("游戏启动成功：pid={} early-exit={early:?}", r.pid);
                        if let Some(code) = early {
                            log_warn!("游戏启动后立刻退出：pid={} code={code}", r.pid);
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
                        log_error!("启动游戏失败：{e}");
                        push_log(&u, &format!("[Glaze] 启动失败：{e}"));
                        show_error_brief(&u, format!("启动失败：{e}"));
                    }
                }
            }
        });
    });
}
