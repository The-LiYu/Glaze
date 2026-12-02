//! 版本设置页：改名、备注、修复、加载器、实例设置、删除、整合包、皮肤

use crate::prelude::*;

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 版本管理：重命名 / 改备注（同一个输入弹窗，按 edit-mode 分流）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_edit_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            let mode = u.get_edit_mode();
            let val = u.get_edit_value().trim().to_string();
            // mode 2 是给游戏目录改名，不依赖版本选中
            if mode == 2 {
                let id = u.get_edit_root_id().to_string();
                let mut cfg = settings::Settings::load();
                if val.is_empty() {
                    u.set_toast_text(SharedString::from("名字不能为空"));
                    u.set_show_toast(true);
                    return;
                }
                let Some(root) = cfg.game_roots.iter_mut().find(|r| r.id == id) else {
                    u.set_show_edit(false);
                    u.set_toast_text(SharedString::from("目录已经不存在了"));
                    u.set_show_toast(true);
                    return;
                };
                root.name = val.clone();
                match cfg.save() {
                    Ok(_) => {
                        u.set_show_edit(false);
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
                return;
            }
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
            if mode == 0 {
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
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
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
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] {name} 修复失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("修复失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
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
                    if u.get_loader_kind() != idx || u.get_loader_mc().to_string() != mc_ver {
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
                                u.set_toast_text(SharedString::from(format!("无法创建运行时：{e}")));
                                u.set_show_toast(true);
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
                            if e.contains("取消") && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&name2));
                            }
                            push_log(&u, &format!("[Glaze] {name2} 安装失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("安装失败：{e}")));
                            u.set_show_toast(true);
                        }
                    }
                });
            });
        });
    }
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
            match instance::save(&name, &instance::InstanceSettings::default()) {
                Ok(_) => {
                    u.set_show_ins(false);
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
                    u.set_install_busy(false);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {id} 安装完成"));
                            u.set_toast_text(SharedString::from(format!("{id} 安装完成")));
                        }
                        Err(e) => {
                            // 取消后如果这个版本目录原本不存在，清掉半成品
                            if e.contains("取消") && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&id2));
                            }
                            push_log(&u, &format!("[Glaze] {id} 安装失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("安装失败：{e}")));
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
                    u.set_install_busy(false);
                    match res {
                        Ok(r) => {
                            push_log(&u, &format!("[Glaze] 整合包导入完成：{}", r.name));
                            u.set_toast_text(SharedString::from(format!("已导入 {}", r.name)));
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] 整合包导入失败：{e}"));
                            u.set_toast_text(SharedString::from(format!("导入失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                    u.invoke_rescan();
                });
            });
        });
    }
    // 换肤：选 PNG
    {
        let u = ui.as_weak();
        ui.on_pick_skin(move || {
            let Some(u) = u.upgrade() else { return };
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
