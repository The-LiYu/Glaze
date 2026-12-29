//! 首页 / 版本列表 / 下载页筛选 / 目录切换

use crate::prelude::*;

/// 拉官方版本清单：缓存没有、或用户点刷新时调用。
/// 线程里只做网络，回到 UI 线程再替换快照并重画下载页列表。
pub(crate) fn fetch_manifest_async(ui: &AppWindow, force: bool) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let res: Result<(), String> = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt.block_on(async {
                let cfg = settings::Settings::load();
                let mirror = net::Mirror::from_settings(&cfg);
                mc::install::fetch_manifest(&mirror, force).await.map(|_| ())
            }),
            Err(e) => Err(e.to_string()),
        };
        BUSY.store(false, Ordering::SeqCst);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            match res {
                Ok(()) => {
                    let list = load_manifest(&paths::root());
                    let n = list.len();
                    set_manifest(list);
                    let filter = u.get_dl_filter().to_string();
                    let q = u.get_dl_search().to_lowercase();
                    let items = dl_items_of(&manifest_snapshot(), &filter, &q);
                    u.set_dl_count(items.len() as i32);
                    u.set_dl_items(ModelRc::new(VecModel::from(items)));
                    u.set_toast_text(SharedString::from(format!("版本列表已更新：{n} 个版本")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("拉取版本列表失败：{e}"));
                }
            }
        });
    });
}

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 导航
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_nav(move |p| {
            if let Some(u) = u.upgrade() {
                // 换页了：详情页「返回」的来路标记不再成立，别把下次返回带歪
                if p != 2 {
                    res_from_mods().store(false, Ordering::Relaxed);
                    u.set_res_back_label(SharedString::from("← 返回资源列表"));
                }
                u.set_page(p);
                // 进皮肤页时重算一遍预览，避免拿着旧图
                if p == 5 {
                    let cfg = settings::Settings::load();
                    refresh_skin(&u, &cfg);
                }
                // 第一次进资源页自动搜一次热门；之后只刷新筛选器文案（选中版本可能变了）
                if p == 2 {
                    {
                        let s = st.borrow();
                        push_res_labels(&u, &s);
                    }
                    if !res_loaded().swap(true, Ordering::Relaxed) {
                        u.invoke_res_search();
                    }
                }
                // 进 Mod 管理页：每次都按当前选中版本重扫 mods
                if p == 6 {
                    crate::ui::mods::enter(&u);
                }
            }
        });
    }
    // 版本列表拖拽排序：把 from 挪到 to，记进配置，下次启动照这个顺序
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_ver_reorder(move |from, to| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            let mut s = st.borrow_mut();
            let from = from.max(0) as usize;
            let to = to.max(0) as usize;
            if from >= s.versions.len() || to >= s.versions.len() || from == to {
                return;
            }
            // 记住选中的是哪个版本，挪完按名字找回来
            let keep = s.sel.and_then(|i| s.versions.get(i)).map(|v| v.name.clone());
            let item = s.versions.remove(from);
            s.versions.insert(to, item);
            s.sel = keep.and_then(|n| s.versions.iter().position(|v| v.name == n));
            u.set_versions(ModelRc::new(VecModel::from(version_items(
                &s.versions,
                s.sel,
            ))));
            let mut cfg = settings::Settings::load();
            // 顺序按根目录各存一份，切目录回来还是自己那套
            let root = cfg.active_root.clone();
            let order: Vec<String> = s.versions.iter().map(|v| v.name.clone()).collect();
            cfg.set_version_order(&root, order);
            let _ = cfg.save();
        });
    }
    // 选版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_select_version(move |name| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::version::health::busy_message_if_busy(&u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u)) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            {
                let mut s = st.borrow_mut();
                let idx = s.versions.iter().position(|v| v.name == name.as_str());
                s.sel = idx;
                let items: Vec<VersionItem> = s
                    .versions
                    .iter()
                    .enumerate()
                    .map(|(i, v)| VersionItem {
                        name: SharedString::from(v.name.as_str()),
                        sub: SharedString::from(version_sub(v)),
                        note: SharedString::from(v.note.as_str()),
                        loader: SharedString::from(type_label(&v.kind)),
                        kind: type_index(&v.kind),
                        active: Some(i) == idx,
                    })
                    .collect();
                u.set_versions(ModelRc::new(VecModel::from(items)));
            }
            let s = st.borrow();
            fill_sel(&u, &s);
            drop(s);
            crate::ui::servers::on_context_changed(&u);
            crate::ui::version::cloning::on_context_changed(&u);
            crate::ui::version::saves::on_context_changed(&u);
            crate::ui::version::upgrade::on_context_changed(&u);
            crate::ui::version::health::on_context_changed(&u);
        });
    }
    // 搜索
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_version_search(move |q| {
            let Some(u) = u.upgrade() else { return };
            let s = st.borrow();
            let q = q.to_lowercase();
            let items: Vec<VersionItem> = s
                .versions
                .iter()
                .enumerate()
                .filter(|(_, v)| q.is_empty() || v.name.to_lowercase().contains(&q))
                .map(|(i, v)| VersionItem {
                    name: SharedString::from(v.name.as_str()),
                    sub: SharedString::from(version_sub(v)),
                    note: SharedString::from(v.note.as_str()),
                    loader: SharedString::from(type_label(&v.kind)),
                    kind: type_index(&v.kind),
                    active: Some(i) == s.sel,
                })
                .collect();
            u.set_versions(ModelRc::new(VecModel::from(items)));
        });
    }
    // 下载列表筛选
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_dl_filter_set(move |f| {
            let Some(u) = u.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.dl_filter = f.to_string();
            s.dl_search = u.get_dl_search().to_lowercase();
            let filter = s.dl_filter.clone();
            let q = s.dl_search.clone();
            let items = dl_items(&s, &filter, &q);
            u.set_dl_filter(f.clone());
            u.set_dl_count(items.len() as i32);
            u.set_dl_items(ModelRc::new(VecModel::from(items)));
        });
    }
    // 下载搜索
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_dl_search_set(move |q| {
            let Some(u) = u.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.dl_search = q.to_lowercase();
            s.dl_filter = u.get_dl_filter().to_string();
            let filter = s.dl_filter.clone();
            let qq = s.dl_search.clone();
            let items = dl_items(&s, &filter, &qq);
            u.set_dl_search(q);
            u.set_dl_count(items.len() as i32);
            u.set_dl_items(ModelRc::new(VecModel::from(items)));
        });
    }
    // 重新扫描已装版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_rescan(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::version::health::busy_message_if_busy(&u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u)) {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            {
                let mut s = st.borrow_mut();
                rescan_into(&u, &mut s);
                refresh_dl(&u, &s);
                let n = s.versions.len();
                u.set_toast_text(SharedString::from(format!("已扫描到 {n} 个版本，正在更新版本表")));
                u.set_show_toast(true);
            }
            crate::ui::version::health::on_context_changed(&u);
            // 顺带强制拉一次官方清单：换了位置 / 清过缓存后也能把下载页填回来
            fetch_manifest_async(&u, true);
        });
    }
    // 切换游戏根目录
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_switch_root(move |id| {
            let Some(u) = u.upgrade() else { return };
            if crate::ui::resource::context_busy(&u) {
                u.set_toast_text("资源下载进行中，请完成或取消后再切换游戏目录".into());
                u.set_show_toast(true);
                return;
            }
            if u.get_launching() {
                u.set_toast_text(SharedString::from("游戏正在准备启动，请稍候再调整游戏目录"));
                u.set_show_toast(true);
                return;
            }
            if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(&u)
                .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，等这次装完再切游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            if cfg.active_root == id.as_str() {
                return;
            }
            if cfg.root_by_id(id.as_str()).is_none() {
                return;
            }
            let pid = id.to_string();
            cfg.active_root = pid.clone();
            let label = cfg
                .root_by_id(&pid)
                .map(|r| r.name.clone())
                .unwrap_or_default();
            if let Err(e) = cfg.save() {
                show_error_brief(&u, format!("保存配置失败：{e}"));
                return;
            }
            paths::set_game_root(&cfg.active_root_path().to_string_lossy());
            let _ = paths::ensure_dirs();
            {
                let mut s = st.borrow_mut();
                s.sel = None;
                rescan_into(&u, &mut s);
                refresh_dl(&u, &s);
            }
            let gr = paths::game_dir();
            u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
            u.set_root_name(SharedString::from(root_name_of(&cfg, &gr)));
            u.set_game_path(SharedString::from(gr.to_string_lossy().to_string()));
            crate::ui::servers::on_context_changed(&u);
            crate::ui::version::cloning::on_context_changed(&u);
            crate::ui::version::saves::on_context_changed(&u);
            crate::ui::version::upgrade::on_context_changed(&u);
            crate::ui::version::health::on_context_changed(&u);
            u.set_toast_text(SharedString::from(format!("已切换到 {label}")));
            u.set_show_toast(true);
        });
    }
    // 打开目录 / 配置文件
    {
        let u = ui.as_weak();
        ui.on_open_dir(move |kind| {
            let Some(u) = u.upgrade() else { return };
            match kind {
                0 => {
                    let n = u.get_sel_name().to_string();
                    if n.trim().is_empty() {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    open_path(&paths::versions_dir().join(n), false);
                }
                1 => open_path(&paths::game_dir(), false),
                2 => open_path(&paths::logs_dir(), false),
                // 3 mods / 5 screenshots：都在实例目录下（按是否版本隔离取根）
                3 | 5 => {
                    let n = u.get_sel_name().to_string();
                    if n.trim().is_empty() {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    let cfg = settings::Settings::load();
                    let base = paths::instance_dir(&n, cfg.version_isolation);
                    let sub = if kind == 3 { "mods" } else { "screenshots" };
                    open_path(&base.join(sub), false);
                }
                // 4 saves：忙时拦截，且仅打开已存在、父链安全的普通目录，绝不自动创建
                4 => {
                    let n = u.get_sel_name().to_string();
                    if n.trim().is_empty() {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    if let Some(msg) = crate::ui::version::saves::busy_message_if_busy(&u)
                        .or_else(|| crate::ui::version::cloning::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::version::health::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
                    {
                        u.set_toast_text(SharedString::from(msg));
                        u.set_show_toast(true);
                        return;
                    }
                    let cfg = instance::effective(&settings::Settings::load(), &n);
                    match crate::ui::version::saves::validated_existing_saves_dir(
                        &paths::game_dir(),
                        &n,
                        cfg.version_isolation,
                    ) {
                        Ok(dir) => open_path(&dir, true),
                        Err(msg) => {
                            u.set_toast_text(SharedString::from(msg));
                            u.set_show_toast(true);
                        }
                    }
                }
                _ => open_path(&paths::config_path(), true),
            }
        });
    }
}
