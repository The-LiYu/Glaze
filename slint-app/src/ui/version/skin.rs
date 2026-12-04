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
