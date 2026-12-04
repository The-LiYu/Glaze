//! 版本设置页 - skin

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, _state: Rc<RefCell<AppState>>) {
    // 换肤：选 PNG
    {
        let u = ui.as_weak();
        ui.on_pick_skin(move || {
            let Some(u) = u.upgrade() else { return };
            // 外置账号的皮肤来自皮肤站，本机选图会和服务端不一致，直接挡掉
            let kind = settings::Settings::load()
                .current_account()
                .map(|a| a.kind.clone())
                .unwrap_or_default();
            if kind == "authlib" {
                u.set_toast_text(SharedString::from("外置账号的皮肤请在皮肤站修改"));
                u.set_show_toast(true);
                return;
            }
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .add_filter("PNG 皮肤", &["png"])
                    .pick_file();
                let Some(src) = picked else { return };
                let bytes = std::fs::read(&src).unwrap_or_default();
                let is_png = bytes.len() > 8 && &bytes[1..4] == b"PNG";
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if !is_png {
                        u.set_toast_text(SharedString::from("不是有效的 PNG"));
                        u.set_show_toast(true);
                        return;
                    }
                    let mut cfg = settings::Settings::load();
                    let idx = cfg.selected_account;
                    if idx < 0 || idx as usize >= cfg.accounts.len() {
                        u.set_toast_text(SharedString::from("先选一个账号"));
                        u.set_show_toast(true);
                        return;
                    }
                    let dir = paths::root().join("skins");
                    let _ = std::fs::create_dir_all(&dir);
                    let fname = format!("{}.png", sanitize_name(&cfg.accounts[idx as usize].name));
                    let dst = dir.join(fname);
                    if let Err(e) = std::fs::write(&dst, &bytes) {
                        u.set_toast_text(SharedString::from(format!("写入皮肤失败：{e}")));
                        u.set_show_toast(true);
                        return;
                    }
                    cfg.accounts[idx as usize].skin_path = dst.to_string_lossy().to_string();
                    cfg.accounts[idx as usize].skin_url.clear();
                    // 新图还没上传，模型等本地判定/上传结果再填
                    cfg.accounts[idx as usize].skin_variant.clear();
                    match cfg.save() {
                        Ok(_) => {
                            refresh_skin(&u, &cfg);
                            // 选完就自动传，不再单独给上传按钮
                            start_skin_upload(&u);
                        }
                        Err(e) => {
                            u.set_toast_text(SharedString::from(format!("保存失败：{e}")));
                            u.set_show_toast(true);
                        }
                    }
                });
            });
        });
    }
    // 外置账号：从皮肤站重新拉一次，省得为了换皮肤再登录一遍
    {
        let u = ui.as_weak();
        ui.on_sync_skin(move || {
            let Some(u) = u.upgrade() else { return };
            let cfg = settings::Settings::load();
            let Some(acc) = cfg.current_account().cloned() else {
                u.set_toast_text(SharedString::from("先选择一个账号"));
                u.set_show_toast(true);
                return;
            };
            if acc.kind != "authlib" {
                return;
            }
            if acc.auth_server.is_empty() || acc.uuid.is_empty() {
                u.set_toast_text(SharedString::from("这个账号没记录皮肤站地址，请重新登录一次"));
                u.set_show_toast(true);
                return;
            }
            u.set_toast_text(SharedString::from("正在从皮肤站同步皮肤…"));
            u.set_show_toast(true);
            let idx = cfg.selected_account;
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
                            }
                        });
                        return;
                    }
                };
                let res = rt.block_on(async {
                    let s = auth::fetch_ygg_skin(&acc.auth_server, &acc.uuid).await?;
                    if s.skin_url.is_empty() {
                        return Ok::<Option<Vec<u8>>, String>(None);
                    }
                    let png = auth::download_png(&s.skin_url).await?;
                    Ok(Some(png))
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    match res {
                        Ok(Some(png)) => {
                            let Some((path, variant)) = save_synced_skin(&acc.name, &png) else {
                                u.set_toast_text(SharedString::from("皮肤图写入失败"));
                                u.set_show_toast(true);
                                return;
                            };
                            let mut cfg = settings::Settings::load();
                            if idx >= 0 && (idx as usize) < cfg.accounts.len() {
                                let a = &mut cfg.accounts[idx as usize];
                                a.skin_path = path;
                                a.skin_variant = variant;
                            }
                            let _ = cfg.save();
                            refresh_accounts(&u, &cfg);
                            refresh_skin(&u, &cfg);
                            u.set_toast_text(SharedString::from("皮肤已从皮肤站同步"));
                        }
                        Ok(None) => {
                            u.set_toast_text(SharedString::from("皮肤站上这个角色还没有设置皮肤"));
                        }
                        Err(e) => {
                            u.set_toast_text(SharedString::from(format!("同步失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                });
            });
        });
    }
    // 换肤：清除
    {
        let u = ui.as_weak();
        ui.on_clear_skin(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            let idx = cfg.selected_account;
            if idx < 0 || idx as usize >= cfg.accounts.len() {
                return;
            }
            if cfg.accounts[idx as usize].kind == "authlib" {
                u.set_toast_text(SharedString::from("外置账号的皮肤请在皮肤站修改"));
                u.set_show_toast(true);
                return;
            }
            let p = cfg.accounts[idx as usize].skin_path.clone();
            if !p.is_empty() {
                let _ = std::fs::remove_file(&p);
            }
            cfg.accounts[idx as usize].skin_path.clear();
            cfg.accounts[idx as usize].skin_url.clear();
            cfg.accounts[idx as usize].skin_variant.clear();
            match cfg.save() {
                Ok(_) => {
                    refresh_skin(&u, &cfg);
                    u.set_toast_text(SharedString::from("已清除本地皮肤"));
                }
                Err(e) => u.set_toast_text(SharedString::from(format!("保存失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    }
}
