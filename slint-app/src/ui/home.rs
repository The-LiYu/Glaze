//! 首页 / 版本列表 / 下载页筛选 / 目录切换

use crate::prelude::*;

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 导航
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_nav(move |p| {
            if let Some(u) = u.upgrade() {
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
    // 选版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_select_version(move |name| {
            let Some(u) = u.upgrade() else { return };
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
            let mut s = st.borrow_mut();
            rescan_into(&u, &mut s);
            refresh_dl(&u, &s);
            let n = s.versions.len();
            u.set_toast_text(SharedString::from(format!("已扫描到 {n} 个版本")));
            u.set_show_toast(true);
        });
    }
    // 切换游戏根目录
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_switch_root(move |id| {
            let Some(u) = u.upgrade() else { return };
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
                u.set_toast_text(SharedString::from(format!("保存配置失败：{e}")));
                u.set_show_toast(true);
                return;
            }
            paths::set_game_root(&cfg.active_root_path().to_string_lossy());
            paths::set_cache_dir(&cfg.cache_dir);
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
            clear_sel(&u);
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
                    if n.trim().is_empty() || n == "未选择版本" {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    open_path(&paths::versions_dir().join(n), false);
                }
                1 => open_path(&paths::game_dir(), false),
                2 => open_path(&paths::logs_dir(), false),
                // 3 mods / 4 saves / 5 screenshots：都在实例目录下（按是否版本隔离取根）
                3..=5 => {
                    let n = u.get_sel_name().to_string();
                    if n.trim().is_empty() || n == "未选择版本" {
                        u.set_toast_text(SharedString::from("先在左边选一个版本"));
                        u.set_show_toast(true);
                        return;
                    }
                    let cfg = settings::Settings::load();
                    let base = paths::instance_dir(&n, cfg.version_isolation);
                    let sub = match kind {
                        3 => "mods",
                        4 => "saves",
                        _ => "screenshots",
                    };
                    open_path(&base.join(sub), false);
                }
                _ => open_path(&paths::config_path(), true),
            }
        });
    }
}
