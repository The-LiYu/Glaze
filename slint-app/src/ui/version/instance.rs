//! 版本设置页 - instance

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 实例设置：打开（读该版本的覆盖项）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_ins(move || {
            let Some(u) = u.upgrade() else { return };
            let name = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = name else {
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            let ins = instance::load(&name);
            let g = settings::Settings::load();
            u.set_ins_name(SharedString::from(name.as_str()));
            u.set_ins_mem(SharedString::from(
                ins.memory_mb.map(|v| v.to_string()).unwrap_or_default(),
            ));
            u.set_ins_jvm(SharedString::from(ins.jvm_args.clone().unwrap_or_default()));
            u.set_ins_java(SharedString::from(ins.java_path.clone().unwrap_or_default()));
            u.set_ins_w(SharedString::from(
                ins.width.map(|v| v.to_string()).unwrap_or_default(),
            ));
            u.set_ins_h(SharedString::from(
                ins.height.map(|v| v.to_string()).unwrap_or_default(),
            ));
            u.set_ins_fullscreen(ins.fullscreen.unwrap_or(false));
            let global = if g.auto_memory {
                format!("全局：自动（目标 {} MB）", g.memory_mb)
            } else {
                format!("全局：固定 {} MB", g.memory_mb)
            };
            u.set_ins_hint(SharedString::from(format!(
                "{global} · 改完点保存，只影响这个版本"
            )));
            u.set_show_ins(true);
        });
    }
    // 实例设置：保存
    {
        let u = ui.as_weak();
        ui.on_save_ins(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_ins_name().to_string();
            if name.trim().is_empty() {
                u.set_show_ins(false);
                return;
            }
            if let Some(msg) =
                super::cloning::busy_conflict_for_instance(&u, &paths::game_dir(), &name)
                    .or_else(|| super::saves::busy_message_if_busy(&u))
                    .or_else(|| super::upgrade::busy_message_if_busy(&u))
                    .or_else(|| super::health::busy_message_if_busy(&u))
                    .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            let num = |t: SharedString, label: &str| -> Result<Option<u32>, String> {
                let t = t.trim().to_string();
                if t.is_empty() {
                    return Ok(None);
                }
                t.parse::<u32>()
                    .map(Some)
                    .map_err(|_| format!("{label}要填数字，收到「{t}」"))
            };
            let mem = match num(u.get_ins_mem(), "内存") {
                Ok(v) => v,
                Err(e) => {
                    u.set_ins_hint(SharedString::from(e));
                    return;
                }
            };
            let w = match num(u.get_ins_w(), "窗口宽度") {
                Ok(v) => v,
                Err(e) => {
                    u.set_ins_hint(SharedString::from(e));
                    return;
                }
            };
            let h = match num(u.get_ins_h(), "窗口高度") {
                Ok(v) => v,
                Err(e) => {
                    u.set_ins_hint(SharedString::from(e));
                    return;
                }
            };
            let jvm = u.get_ins_jvm().trim().to_string();
            let java = u.get_ins_java().trim().to_string();
            let ins = instance::InstanceSettings {
                schema: 1,
                memory_mb: mem,
                // 填了具体内存就关掉"自动内存"，否则自动模式会覆盖这个值
                auto_memory: if mem.is_some() { Some(false) } else { None },
                optimize_jvm: None,
                jvm_args: if jvm.is_empty() { None } else { Some(jvm) },
                java_path: if java.is_empty() { None } else { Some(java) },
                width: w,
                height: h,
                fullscreen: if u.get_ins_fullscreen() { Some(true) } else { None },
            };
            match instance::save(&name, &ins) {
                Ok(_) => {
                    u.set_show_ins(false);
                    super::health::on_context_changed(&u);
                    push_log(&u, &format!("[Glaze] 已保存 {name} 的实例设置"));
                    u.set_toast_text(SharedString::from(format!("已保存 {name} 的实例设置")));
                }
                Err(e) => u.set_ins_hint(SharedString::from(format!("保存失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    }
    // 实例设置：清除覆盖
    {
        let u = ui.as_weak();
        ui.on_clear_ins(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_ins_name().to_string();
            if name.trim().is_empty() {
                u.set_show_ins(false);
                return;
            }
            if let Some(msg) =
                super::cloning::busy_conflict_for_instance(&u, &paths::game_dir(), &name)
                    .or_else(|| super::saves::busy_message_if_busy(&u))
                    .or_else(|| super::upgrade::busy_message_if_busy(&u))
                    .or_else(|| super::health::busy_message_if_busy(&u))
                    .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            match instance::save(&name, &instance::InstanceSettings::default()) {
                Ok(_) => {
                    u.set_show_ins(false);
                    super::health::on_context_changed(&u);
                    push_log(&u, &format!("[Glaze] 已清除 {name} 的实例设置"));
                    u.set_toast_text(SharedString::from(format!("{name} 已回到跟随全局")));
                }
                Err(e) => u.set_ins_hint(SharedString::from(format!("清除失败：{e}"))),
            }
            u.set_show_toast(true);
        });
    }
    // 实例设置：指定 Java
    {
        let u = ui.as_weak();
        ui.on_pick_ins_java(move || {
            let Some(u) = u.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .set_title("选择 java.exe")
                .add_filter("Java 可执行文件", &["exe"])
                .pick_file();
            if let Some(p) = picked {
                u.set_ins_java(SharedString::from(p.to_string_lossy().to_string()));
            }
        });
    }
}
