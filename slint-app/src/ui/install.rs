//! 下载页安装弹窗：选加载器、选版本、填名、开始安装、取消

use crate::prelude::*;

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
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
                    if u.get_ip_kind() != idx || u.get_ip_mc() != mc_id {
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
                    .join(&name)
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
                    // 收尾时把槽位清空，否则下一次点取消会命中上一次的残影，假装"正在取消"
                    if let Ok(mut s) = install_slot().lock() {
                        *s = None;
                    }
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
                            let cancelled = e.contains("取消");
                            if cancelled && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&name2));
                            }
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] {name2} {}：{e}",
                                    if cancelled { "已取消安装" } else { "安装失败" }
                                ),
                            );
                            u.set_toast_text(SharedString::from(if cancelled {
                                "已取消安装".to_string()
                            } else {
                                format!("安装失败：{e}")
                            }));
                            u.set_show_toast(true);
                        }
                    }
                });
            });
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
                        // 进度上报每 220ms 把 prog 里的阶段名刷到界面，只改 UI 属性会被立刻盖掉，
                        // 所以这里连 prog 的标签一起改，用户才看得见「正在取消…」。
                        p.set_label("正在取消…");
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
}
