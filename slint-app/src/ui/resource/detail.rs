//! 资源下载页 - detail

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 点卡片 → 进详情页（顶部信息 + 三个外链 + 当前版本可用的全部版本）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_open(move |id| {
            let Some(u) = u.upgrade() else { return };
            let id = id.to_string();
            if id.is_empty() {
                return;
            }
            let cfg = settings::Settings::load();
            let (cat, mc, loader, version, src) = {
                let s = st.borrow();
                (
                    s.res_cat,
                    res_mc_of(&s, s.res_all_mc),
                    res_loader_of(&s),
                    res_version_of(&s),
                    s.res_src,
                )
            };
            // 先用列表里已有的信息把详情页铺上，别让页面空着
            let (title, sub, icon) = {
                let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                match store.iter().find(|e| e.hit.project_id == id) {
                    Some(e) => {
                        let zh = localize::zh_of(&e.hit.slug);
                        (
                            zh.unwrap_or(&e.hit.title).to_string(),
                            if zh.is_some() { e.hit.title.clone() } else { String::new() },
                            e.icon.clone(),
                        )
                    }
                    None => (String::new(), String::new(), None),
                }
            };
            let (has_icon, img) = match icon {
                Some(p) => match slint::Image::load_from_path(&p) {
                    Ok(i) if i.size().width > 0 => (true, i),
                    _ => (false, slint::Image::default()),
                },
                None => (false, slint::Image::default()),
            };
            u.set_res_d_tip(SharedString::from(if version.is_empty() {
                "未选择版本：下面列出全部文件".to_string()
            } else {
                format!("只显示 {version}（MC {mc}{}）可用的版本", if loader.is_empty() { "".to_string() } else { format!(" · {loader}") })
            }));
            u.set_res_d_title(SharedString::from(title));
            u.set_res_d_sub(SharedString::from(sub));
            u.set_res_d_tags(SharedString::from(""));
            u.set_res_d_desc(SharedString::from(""));
            u.set_res_d_meta(SharedString::from(""));
            u.set_res_d_icon(img);
            u.set_res_d_has_icon(has_icon);
            u.set_res_d_state(SharedString::from("正在读取项目信息…"));
            u.set_res_d_vers(ModelRc::new(VecModel::from(Vec::<ResVerItem>::new())));
            u.set_res_detail(SharedString::from(id.as_str()));
            {
                let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                *cur = if src == 1 {
                    Some(ResDetail::Cf { m: curseforge::Mod { id: id.parse().unwrap_or(0), ..Default::default() }, cat })
                } else {
                    Some(ResDetail::Mr(modrinth::Project { id: id.clone(), ..Default::default() }))
                };
                let mut vers = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                vers.clear();
            }

            // CurseForge 分支：项目详情 + 文件列表（只留当前版本/加载器能用的）
            if src == 1 {
                let weak = u.as_weak();
                std::thread::spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                        return;
                    };
                    let out = rt.block_on(async {
                        let project = curseforge::project(&id).await;
                        let files = curseforge::files(&id, &mc, &loader, cat).await;
                        (project, files)
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        if u.get_res_detail().as_str() != id {
                            return;
                        }
                        match out.0 {
                            Ok(m) => {
                                let zh = localize::zh_of(&m.slug);
                                let tags = m
                                    .categories
                                    .iter()
                                    .filter_map(|c| {
                                        let z = localize::cf_cat_zh(&c.slug);
                                        if z.is_empty() { None } else { Some(z) }
                                    })
                                    .take(4)
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                let mut meta = format!("{} 次下载", fmt_count(m.download_count));
                                let upd = m.date_modified.get(0..10).unwrap_or("");
                                if !upd.is_empty() {
                                    meta.push_str(&format!(" · 更新于 {upd}"));
                                }
                                meta.push_str(" · 来源 CurseForge");
                                u.set_res_d_title(SharedString::from(zh.unwrap_or(&m.name)));
                                u.set_res_d_sub(SharedString::from(if zh.is_some() { m.name.clone() } else { String::new() }));
                                u.set_res_d_tags(SharedString::from(tags));
                                u.set_res_d_desc(SharedString::from(short_text(&m.summary, 220)));
                                u.set_res_d_meta(SharedString::from(meta));
                                {
                                    let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                                    *cur = Some(ResDetail::Cf { m, cat });
                                }
                            }
                            Err(e) => {
                                u.set_res_d_state(SharedString::from(format!("项目信息读取失败：{e}")));
                            }
                        }
                        match out.1 {
                            Ok(list) => {
                                let rows: Vec<ResVer> = list.into_iter().filter_map(cf_ver_row).collect();
                                u.set_res_d_state(SharedString::from(if rows.is_empty() {
                                    "这个项目没有适配当前版本/加载器的文件".to_string()
                                } else {
                                    format!("共 {} 个可用版本", rows.len())
                                }));
                                {
                                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                    *store = rows;
                                }
                                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                            }
                            Err(e) => {
                                u.set_res_d_state(SharedString::from(format!("版本列表读取失败：{e}")));
                            }
                        }
                    });
                });
                return;
            }

            let ua = modrinth_ua(&cfg);
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                let out = rt.block_on(async {
                    let project = modrinth::project(&ua, &id).await;
                    let versions = modrinth::version_list(&ua, &id, &mc, &loader, cat).await;
                    (project, versions)
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if u.get_res_detail().as_str() != id {
                        // 用户已经点去别的项目了
                        return;
                    }
                    match out.0 {
                        Ok(p) => {
                            let zh = localize::zh_of(&p.slug);
                            let tags = p
                                .categories
                                .iter()
                                .filter_map(|c| {
                                    let z = localize::cat_zh(c);
                                    if z.is_empty() { None } else { Some(z) }
                                })
                                .take(4)
                                .collect::<Vec<_>>()
                                .join(" · ");
                            let mut meta = format!("{} 次下载", fmt_count(p.downloads));
                            if p.followers > 0 {
                                meta.push_str(&format!(" · {} 人关注", fmt_count(p.followers)));
                            }
                            if !p.updated.is_empty() {
                                meta.push_str(&format!(" · 更新于 {}", p.updated.get(0..10).unwrap_or(&p.updated)));
                            }
                            meta.push_str(" · 来源 Modrinth");
                            u.set_res_d_title(SharedString::from(zh.unwrap_or(&p.title)));
                            u.set_res_d_sub(SharedString::from(if zh.is_some() { p.title.clone() } else { String::new() }));
                            u.set_res_d_tags(SharedString::from(tags));
                            u.set_res_d_desc(SharedString::from(short_text(&p.description, 220)));
                            u.set_res_d_meta(SharedString::from(meta));
                            {
                                let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                                *cur = Some(ResDetail::Mr(p));
                            }
                        }
                        Err(e) => {
                            u.set_res_d_state(SharedString::from(format!("项目信息读取失败：{e}")));
                        }
                    }
                    match out.1 {
                        Ok(list) => {
                            let mut rows: Vec<ResVer> = Vec::new();
                            for v in list {
                                let Some(f) = modrinth::file_of(&v) else { continue };
                                let name = f
                                    .filename
                                    .rsplit(['/', '\\'])
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if name.is_empty() {
                                    continue;
                                }
                                rows.push(ResVer {
                                    number: if v.version_number.is_empty() { v.name.clone() } else { v.version_number.clone() },
                                    kind: v.version_type.clone(),
                                    date: v.date_published.get(0..10).unwrap_or(&v.date_published).to_string(),
                                    loader: v.loaders.join("/"),
                                    game: v.game_versions.first().cloned().unwrap_or_default(),
                                    filename: name,
                                    size: f.size,
                                    url: f.url,
                                    sha1: f.hashes.get("sha1").cloned().unwrap_or_default(),
                                    file_id: 0,
                                    state: String::new(),
                                });
                            }
                            u.set_res_d_state(SharedString::from(if rows.is_empty() {
                                "这个项目没有适配当前版本/加载器的文件".to_string()
                            } else {
                                format!("共 {} 个可用版本", rows.len())
                            }));
                            {
                                let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                *store = rows;
                            }
                            u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                        }
                        Err(e) => {
                            u.set_res_d_state(SharedString::from(format!("版本列表读取失败：{e}")));
                        }
                    }
                });
            });
        });
    }
    // 详情页：返回列表
    {
        let u = ui.as_weak();
        ui.on_res_back(move || {
            let Some(u) = u.upgrade() else { return };
            u.set_res_detail(SharedString::from(""));
            {
                let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
        });
    }
    // 详情页：外链（0 Modrinth / 1 MC 百科 / 2 CurseForge）
    {
        let u = ui.as_weak();
        ui.on_res_link(move |kind| {
        let Some(u) = u.upgrade() else { return };
        let cur = {
            let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let Some(cur) = cur else { return };
        match kind {
            1 => {
                // MC 百科：先按名字反查 class 编号，查到就跳项目主页，查不到退回搜索页
                let (slug, title) = match &cur {
                    ResDetail::Mr(p) => (p.slug.clone(), p.title.clone()),
                    ResDetail::Cf { m, .. } => (m.slug.clone(), m.name.clone()),
                };
                let zh = localize::zh_of(&slug).unwrap_or("").to_string();
                let en = if title.is_empty() { slug } else { title };
                let key = if zh.is_empty() { en.clone() } else { zh.clone() };
                let ua = modrinth_ua(&settings::Settings::load());
                u.set_toast_text(SharedString::from(format!("正在 MC 百科查找「{key}」…")));
                u.set_show_toast(true);
                let weak = u.as_weak();
                let no_open = std::env::var("GLAZE_NO_OPEN").is_ok();
                std::thread::spawn(move || {
                    let mut id = None;
                    let mut err = String::new();
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        match rt.block_on(mcmod::find(&ua, &key, &en, &zh)) {
                            Ok(v) => id = v,
                            Err(e) => err = e,
                        }
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        match id {
                            Some(i) => {
                                let url = mcmod::page_url(i);
                                if no_open {
                                    u.set_res_d_state(SharedString::from(format!("(测试) {url}")));
                                } else {
                                    open_url(&url);
                                }
                                u.set_show_toast(false);
                            }
                            None => {
                                let url = mcmod::search_url(&key);
                                if no_open {
                                    u.set_res_d_state(SharedString::from(format!("(测试·未命中) {url}")));
                                } else {
                                    open_url(&url);
                                }
                                u.set_toast_text(SharedString::from(if err.is_empty() {
                                    "MC 百科里没找到这个项目，已打开搜索页".to_string()
                                } else {
                                    format!("MC 百科查找失败：{err}")
                                }));
                                u.set_show_toast(true);
                            }
                        }
                    });
                });
            }
            2 => {
                match &cur {
                    // 详情页开着 CurseForge 的项目：直接跳 CF 项目主页
                    ResDetail::Cf { m, cat } => open_url(&curseforge::mod_url(*cat, &m.slug, m.id)),
                    // Modrinth 的项目在 CF 上可能没有同款，退回站内搜索
                    ResDetail::Mr(p) => {
                        open_url(&curseforge::search_url(if p.title.is_empty() { &p.slug } else { &p.title }))
                    }
                }
            }
            _ => match &cur {
                ResDetail::Mr(p) => open_url(&modrinth_url(p)),
                // CF 的项目按名字去 Modrinth 搜
                ResDetail::Cf { m, .. } => open_url(&format!(
                    "https://modrinth.com/mods?q={}",
                    url_escape(if m.name.is_empty() { &m.slug } else { &m.name })
                )),
            },
        }
        });
    }
    // 详情页：复制名称
    {
        let u = ui.as_weak();
        ui.on_res_copy(move || {
            let Some(u) = u.upgrade() else { return };
            let cur = {
                let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                g.clone()
            };
            let Some(cur) = cur else { return };
            let title = match &cur {
                ResDetail::Mr(p) => p.title.clone(),
                ResDetail::Cf { m, .. } => m.name.clone(),
            };
            copy_text(&title);
            u.set_toast_text(SharedString::from(format!("已复制 {title}")));
            u.set_show_toast(true);
        });
    }
}
