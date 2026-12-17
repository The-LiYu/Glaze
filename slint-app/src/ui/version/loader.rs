//! 版本设置页 - loader

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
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
                                show_error_brief(&u, format!("无法创建运行时：{e}"));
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
                            u.set_show_toast(true);
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] {name} 修复失败：{e}"));
                            show_error_brief(&u, format!("修复失败：{e}"));
                        }
                    }
                    u.invoke_rescan();
                });
            });
        });
    }
    // 版本管理：校验文件（SHA1 深查，发现缺失/损坏自动修复）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_verify_version(move || {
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
            u.set_install_stage(SharedString::from("校验文件（SHA1）"));
            u.set_install_prog(0.0);
            u.set_install_speed(SharedString::from(""));
            push_log(&u, &format!("[Glaze] 开始校验 {name} 的文件"));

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
                                show_error_brief(&u, format!("无法创建运行时：{e}"));
                            }
                        });
                        return;
                    }
                };
                // 深查要读一遍所有库、资源与客户端 jar，放后台线程慢慢算
                let report = mc::install::verify_files(&name, true);
                let (checked, missing, corrupt) = (report.checked, report.missing, report.corrupt);
                let res = if report.bad() == 0 {
                    Ok(0usize)
                } else {
                    let _ = report.remove_corrupt();
                    let prog = net::Progress::new("修复缺失与损坏文件");
                    *install_slot().lock().unwrap() = Some(prog.clone());
                    rt.block_on(mc::install::install(Some(&emitter), &cfg, &name, &name, &prog))
                        .map(|_| report.bad())
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_install_busy(false);
                    match res {
                        Ok(0) => {
                            push_log(&u, &format!("[Glaze] {name} 校验通过：{checked} 个文件完整"));
                            u.set_toast_text(SharedString::from(format!("{name} 校验通过：{checked} 个文件完整")));
                            u.set_show_toast(true);
                        }
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {name} 校验发现 {missing} 个缺失、{corrupt} 个损坏，已修复"));
                            u.set_toast_text(SharedString::from(format!("{name} 校验完成：修复 {missing} 个缺失、{corrupt} 个损坏")));
                            u.set_show_toast(true);
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] {name} 校验后修复失败：{e}"));
                            show_error_brief(&u, format!("校验后修复失败：{e}"));
                        }
                    }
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
                    if u.get_loader_kind() != idx || u.get_loader_mc() != mc_ver {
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
                                show_error_brief(&u, format!("无法创建运行时：{e}"));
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
                            if cancelled {
                                u.set_toast_text(SharedString::from("已取消安装"));
                                u.set_show_toast(true);
                            } else {
                                show_error_brief(&u, format!("安装失败：{e}"));
                            }
                        }
                    }
                });
            });
        });
    }
}
