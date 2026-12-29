//! 自动更新：启动静默检查、设置页手动检查、确认后下载并替换重启。

use crate::prelude::*;
use crate::update;

static BUSY: AtomicBool = AtomicBool::new(false);
static INSTALLING: AtomicBool = AtomicBool::new(false);
static LATEST: Mutex<Option<update::Release>> = Mutex::new(None);

/// 当前是否正在下载或安装启动器更新（完成后可能替换 exe 并重启进程）。
pub(crate) fn is_installing(u: &AppWindow) -> bool {
    INSTALLING.load(Ordering::SeqCst)
        || (u.get_update_busy()
            && matches!(u.get_update_status().as_str(), "downloading" | "installing"))
}

fn show_available(ui: &AppWindow, rel: &update::Release) {
    ui.set_update_status(SharedString::from("available"));
    ui.set_update_version(SharedString::from(rel.tag.as_str()));
    ui.set_update_blocks(ModelRc::new(VecModel::from(crate::changelog::render(&rel.notes))));
    ui.set_update_msg(SharedString::from(format!("发现新版本 {}", rel.tag)));
}

/// 启动后的静默检查：发现新版本才提示，出错不打扰
pub(crate) fn startup_check(ui: &AppWindow) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(2500));
        let res = update::check_latest();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            match res {
                Ok(rel) => {
                    if update::is_newer(&rel.version, env!("CARGO_PKG_VERSION")) {
                        log_info!("发现新版本 {}（当前 {}）", rel.tag, env!("CARGO_PKG_VERSION"));
                        {
                            let mut g = LATEST.lock().unwrap_or_else(|e| e.into_inner());
                            *g = Some(rel.clone());
                        }
                        show_available(&u, &rel);
                        if u.get_cfg_update_dialog() {
                            u.set_show_update(true);
                        } else {
                            u.set_toast_text(SharedString::from(format!(
                                "发现新版本 {}，可在设置页更新",
                                rel.tag
                            )));
                            u.set_show_toast(true);
                        }
                    }
                }
                Err(e) => {
                    log_info!("启动时检查更新跳过：{e}");
                }
            }
        });
    });
}

/// 注册更新相关回调
pub fn bind(ui: &AppWindow) {
    // 检查更新
    {
        let weak = ui.as_weak();
        ui.on_check_update(move || {
            let Some(u) = weak.upgrade() else { return };
            if BUSY.swap(true, Ordering::SeqCst) {
                return;
            }
            u.set_update_busy(true);
            u.set_update_status(SharedString::from("checking"));
            u.set_update_msg(SharedString::from("正在检查更新…"));
            let w = u.as_weak();
            std::thread::spawn(move || {
                let res = update::check_latest();
                let _ = slint::invoke_from_event_loop(move || {
                    BUSY.store(false, Ordering::SeqCst);
                    let Some(u) = w.upgrade() else { return };
                    u.set_update_busy(false);
                    match res {
                        Ok(rel) => {
                            if update::is_newer(&rel.version, env!("CARGO_PKG_VERSION")) {
                                {
                                    let mut g = LATEST.lock().unwrap_or_else(|e| e.into_inner());
                                    *g = Some(rel.clone());
                                }
                                show_available(&u, &rel);
                            } else {
                                u.set_update_status(SharedString::from("latest"));
                                u.set_update_version(SharedString::default());
                                u.set_update_blocks(ModelRc::default());
                                u.set_update_msg(SharedString::from(format!(
                                    "已是最新版本（v{}）",
                                    env!("CARGO_PKG_VERSION")
                                )));
                            }
                        }
                        Err(e) => {
                            log_warn!("检查更新失败：{e}");
                            u.set_update_status(SharedString::from("error"));
                            u.set_update_msg(SharedString::from(format!("检查更新失败：{e}")));
                        }
                    }
                });
            });
        });
    }
    // 下载并安装更新
    {
        let weak = ui.as_weak();
        ui.on_install_update(move || {
            let Some(u) = weak.upgrade() else { return };
            if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(&u)
                .or_else(|| crate::ui::resource::busy_message(&u))
                .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if BUSY.swap(true, Ordering::SeqCst) {
                return;
            }
            let rel = {
                let g = LATEST.lock().unwrap_or_else(|e| e.into_inner());
                g.clone()
            };
            let Some(rel) = rel else {
                BUSY.store(false, Ordering::SeqCst);
                u.set_update_msg(SharedString::from("没有可安装的更新，请先检查更新"));
                return;
            };
            INSTALLING.store(true, Ordering::SeqCst);
            u.set_update_busy(true);
            u.set_update_status(SharedString::from("downloading"));
            u.set_update_prog(0.0);
            u.set_update_msg(SharedString::from("正在下载更新包…"));
            let w = u.as_weak();
            std::thread::spawn(move || {
                let prog_w = w.clone();
                let last_pct = Rc::new(std::cell::Cell::new(-1i32));
                let res = update::download_and_stage(&rel, move |got, total| {
                    let pct = if total > 0 { ((got as f64 / total as f64) * 100.0) as i32 } else { 0 };
                    if pct == last_pct.get() {
                        return;
                    }
                    last_pct.set(pct);
                    let text = if total > 0 {
                        format!("正在下载更新包… {} / {}", human_size(got), human_size(total))
                    } else {
                        format!("正在下载更新包… {}", human_size(got))
                    };
                    let prog = if total > 0 { (got as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
                    let pw = prog_w.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = pw.upgrade() {
                            u.set_update_prog(prog);
                            u.set_update_msg(SharedString::from(text));
                        }
                    });
                });
                let staged = match res {
                    Ok(p) => p,
                    Err(e) => {
                        finish_install_err(&w, e);
                        return;
                    }
                };
                let _ = slint::invoke_from_event_loop({
                    let w = w.clone();
                    move || {
                        if let Some(u) = w.upgrade() {
                            u.set_update_status(SharedString::from("installing"));
                            u.set_update_msg(SharedString::from("正在替换启动器并重启…"));
                        }
                    }
                });
                let exe = match update::apply_update(&staged) {
                    Ok(p) => p,
                    Err(e) => {
                        finish_install_err(&w, e);
                        return;
                    }
                };
                // 先放掉单实例互斥体，新进程才能正常启动
                crate::boot::release_single_instance();
                match std::process::Command::new(&exe).spawn() {
                    Ok(_) => {
                        log_info!("更新完成，已启动新版本：{}", exe.display());
                        let _ = slint::invoke_from_event_loop(move || {
                            INSTALLING.store(false, Ordering::SeqCst);
                            BUSY.store(false, Ordering::SeqCst);
                            if let Some(u) = w.upgrade() {
                                crate::window_state::capture(u.window());
                                let _ = u.hide();
                            }
                            let _ = slint::quit_event_loop();
                        });
                    }
                    Err(e) => finish_install_err(&w, format!("新版本已写入，但自动重启失败，请手动打开：{e}")),
                }
            });
        });
    }
    // 关闭更新弹窗
    {
        let weak = ui.as_weak();
        ui.on_dismiss_update(move || {
            if let Some(u) = weak.upgrade() {
                if !u.get_update_busy() {
                    u.set_show_update(false);
                }
            }
        });
    }
}

fn finish_install_err(weak: &slint::Weak<AppWindow>, msg: String) {
    log_error!("安装更新失败：{msg}");
    let w = weak.clone();
    let text = msg.clone();
    let _ = slint::invoke_from_event_loop(move || {
        INSTALLING.store(false, Ordering::SeqCst);
        BUSY.store(false, Ordering::SeqCst);
        if let Some(u) = w.upgrade() {
            u.set_update_busy(false);
            u.set_update_status(SharedString::from("error"));
            u.set_update_msg(SharedString::from(format!("更新失败：{text}")));
        }
    });
}
