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
}
