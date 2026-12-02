//! 版本设置页 - edit

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 版本管理：重命名 / 改备注（同一个输入弹窗，按 edit-note 分流）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_edit_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            let note = u.get_edit_note();
            let val = u.get_edit_value().trim().to_string();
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
            if !note {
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
    // 游戏目录：重命名（自己一套状态，不跟版本重命名共用 edit-*）
    {
        let u = ui.as_weak();
        ui.on_confirm_root_edit(move || {
            let Some(u) = u.upgrade() else { return };
            let id = u.get_root_edit_id().to_string();
            let val = u.get_root_edit_value().trim().to_string();
            let mut cfg = settings::Settings::load();
            if val.is_empty() {
                u.set_toast_text(SharedString::from("名字不能为空"));
                u.set_show_toast(true);
                return;
            }
            let Some(root) = cfg.game_roots.iter_mut().find(|r| r.id == id) else {
                u.set_show_root_edit(false);
                u.set_toast_text(SharedString::from("目录已经不存在了"));
                u.set_show_toast(true);
                return;
            };
            root.name = val.clone();
            match cfg.save() {
                Ok(_) => {
                    u.set_show_root_edit(false);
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
                    if let Ok(mut s) = install_slot().lock() {
                        *s = None;
                    }
                    u.set_install_busy(false);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {id} 安装完成"));
                            u.set_toast_text(SharedString::from(format!("{id} 安装完成")));
                        }
                        Err(e) => {
                            let cancelled = e.contains("取消");
                            // 取消后如果这个版本目录原本不存在，清掉半成品
                            if cancelled && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&id2));
                            }
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] {id} {}：{e}",
                                    if cancelled { "已取消安装" } else { "安装失败" }
                                ),
                            );
                            u.set_toast_text(SharedString::from(if cancelled {
                                "已取消安装".to_string()
                            } else {
                                format!("安装失败：{e}")
                            }));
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
                    if let Ok(mut s) = install_slot().lock() {
                        *s = None;
                    }
                    u.set_install_busy(false);
                    match res {
                        Ok(r) => {
                            push_log(&u, &format!("[Glaze] 整合包导入完成：{}", r.name));
                            u.set_toast_text(SharedString::from(format!("已导入 {}", r.name)));
                        }
                        Err(e) => {
                            let cancelled = e.contains("取消");
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] 整合包导入{}：{e}",
                                    if cancelled { "已取消" } else { "失败" }
                                ),
                            );
                            u.set_toast_text(SharedString::from(if cancelled {
                                "已取消导入".to_string()
                            } else {
                                format!("导入失败：{e}")
                            }));
                        }
                    }
                    u.set_show_toast(true);
                    u.invoke_rescan();
                });
            });
        });
    }
}
