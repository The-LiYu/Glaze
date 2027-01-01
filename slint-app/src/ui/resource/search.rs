//! 资源下载页 - search

use crate::prelude::*;
use futures_util::StreamExt;

/// 一页多少条（两个数据源单次请求上限都是 50，24 条刚好三列八行）
const RES_PAGE: u32 = 24;

fn page_count(total: u32) -> i32 {
    if total == 0 {
        0
    } else {
        total.div_ceil(RES_PAGE) as i32
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 搜索（分类切换、回车、点搜索按钮、筛选变化都走这里）：永远从第 1 页开始
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_search(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_q = u.get_res_q().to_string();
                s.res_cat = u.get_res_cat();
                s.res_src = u.get_res_src();
                push_res_labels(&u, &s);
            }
            {
                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
            u.set_res_items(ModelRc::new(VecModel::from(Vec::<ResItem>::new())));
            fetch_page(&u, &st, 1);
        });
    }
    // 翻页：上一页 / 下一页（delta ±1）。边界在 Rust 里再兜一次，UI 置灰只是手感
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_page_go(move |delta| {
            let Some(u) = u.upgrade() else { return };
            let cur = u.get_res_page().max(1);
            let target = cur + delta;
            if target < 1 {
                return;
            }
            // 已知总页数时别让用户翻出去；未知（中文词表合并）就靠空页自己停住
            let pages = u.get_res_pages();
            if delta > 0 && pages > 0 && target > pages {
                return;
            }
            {
                let mut s = st.borrow_mut();
                s.res_page = target;
            }
            // 不清空列表：等新一页回来再替换，避免翻页时闪一下空白
            fetch_page(&u, &st, target);
        });
    }
    // 数据源切换：Modrinth ↔ CurseForge（换源就重搜一遍，两个源的分类/排序各用各的）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_src_set(move |v| {
            let Some(u) = u.upgrade() else { return };
            let v = v.clamp(0, 1);
            {
                let mut s = st.borrow_mut();
                if s.res_src == v {
                    return;
                }
                s.res_src = v;
            }
            {
                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
            {
                let mut vers = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                vers.clear();
            }
            super::download::close(&u);
            u.set_res_src(v);
            u.set_res_items(ModelRc::new(VecModel::from(Vec::<ResItem>::new())));
            u.invoke_res_search();
        });
    }
    // 版本筛选：跟随当前版本 ↔ 全部版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_mc_toggle(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_all_mc = !s.res_all_mc;
                push_res_labels(&u, &s);
            }
            u.invoke_res_search();
        });
    }
    // 加载器筛选：自动 → Fabric → Forge → NeoForge → Quilt → 全部 → 自动
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_loader_cycle(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_loader = match s.res_loader.as_str() {
                    "auto" => "fabric".into(),
                    "fabric" => "forge".into(),
                    "forge" => "neoforge".into(),
                    "neoforge" => "quilt".into(),
                    "quilt" => "all".into(),
                    _ => "auto".into(),
                };
                push_res_labels(&u, &s);
            }
            u.invoke_res_search();
        });
    }
    // 排序：相关度 → 下载量 → 最新 → 相关度
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_sort_cycle(move || {
            let Some(u) = u.upgrade() else { return };
            {
                let mut s = st.borrow_mut();
                s.res_sort = (s.res_sort + 1) % 3;
                push_res_labels(&u, &s);
            }
            u.invoke_res_search();
        });
    }
}

/// 拉第 page 页（1 起）并刷到界面
fn fetch_page(ui: &AppWindow, state: &Rc<RefCell<AppState>>, page: i32) {
    let page = page.max(1);
    let my = res_gen().fetch_add(1, Ordering::Relaxed) + 1;
    ui.set_res_loading(true);
    ui.set_res_items(ModelRc::new(VecModel::from(Vec::<ResItem>::new())));
    {
        let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
        store.clear();
    }
    let cfg = settings::Settings::load();
    let (src, query) = {
        let mut s = state.borrow_mut();
        s.res_page = page;
        (
            s.res_src,
            modrinth::Query {
                cat: s.res_cat,
                text: s.res_q.clone(),
                mc: res_mc_of(&s, s.res_all_mc),
                loader: res_loader_of(&s),
                sort: s.res_sort,
            },
        )
    };
    let offset = (page as u32 - 1).saturating_mul(RES_PAGE);
    // 个人 Key 模式下没填 key 就不发请求，状态栏直接说清怎么办
    if src == 1 && !curseforge::has_key() {
        ui.set_res_page(page);
        ui.set_res_pages(0);
        ui.set_res_has_next(false);
        ui.set_res_loading(false);
        ui.set_res_state(SharedString::from(curseforge::NO_KEY));
        return;
    }
    let ua = modrinth_ua(&cfg);
    ui.set_res_page(page);
    ui.set_res_state(SharedString::from(if src == 1 {
        "正在查询 CurseForge…"
    } else {
        "正在查询 Modrinth…"
    }));
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if res_gen().load(Ordering::Relaxed) != my {
                        return;
                    }
                    let Some(u) = weak.upgrade() else { return };
                    u.set_res_loading(false);
                    u.set_res_state(SharedString::from(format!("启动资源搜索失败：{e}")));
                });
                return;
            }
        };
        let out = rt.block_on(async {
            if src == 1 {
                let cf = curseforge::Query {
                    cat: query.cat,
                    text: query.text.clone(),
                    mc: query.mc.clone(),
                    loader: query.loader.clone(),
                    sort: query.sort,
                };
                curseforge::search_page(&cf, RES_PAGE, offset).await
            } else if localize::is_cn(&query.text) {
                // 中文关键词走本地词表反查英文项目；英文照旧直接交给 Modrinth
                modrinth::search_cn_page(&ua, &query, RES_PAGE, offset).await
            } else {
                modrinth::search_page(&ua, &query, RES_PAGE, offset)
                    .await
                    .map(|(hits, total)| (hits, Some(total)))
            }
        });
        let _ = slint::invoke_from_event_loop(move || {
            if res_gen().load(Ordering::Relaxed) != my {
                return;
            }
            let Some(u) = weak.upgrade() else { return };
            match out {
                Ok((hits, total)) => apply_results(&u, src, my, page, offset, hits, total),
                Err(e) => {
                    u.set_res_loading(false);
                    u.set_res_state(SharedString::from(format!("搜索失败：{e}")));
                }
            }
        });
    });
}

/// 结果落到界面：列表、图标、页码、状态文字
fn apply_results(
    u: &AppWindow,
    src: i32,
    my: u64,
    page: i32,
    offset: u32,
    hits: Vec<modrinth::Hit>,
    total: Option<u32>,
) {
    let n = hits.len();
    let icon_jobs: Vec<(String, String, String)> = hits
        .iter()
        .filter_map(|h| {
            h.icon_url.as_deref().filter(|s| !s.is_empty()).map(|url| {
                // 图标缓存用 project_id 命名；CF 的 id 是纯数字，加前缀免得和 Modrinth 的数字 id 撞名
                let key = if src == 1 {
                    format!("cf-{}", h.project_id)
                } else {
                    h.project_id.clone()
                };
                (h.project_id.clone(), key, url.to_string())
            })
        })
        .collect();
    let desc_jobs: Vec<String> = hits
        .iter()
        .map(|h| h.project_id.clone())
        .filter(|id| !id.is_empty())
        .collect();
    {
        let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
        store.clear();
        for h in hits {
            store.push(ResEntry {
                src,
                hit: h,
                icon: None,
                icon_pixels: None,
                state: String::new(),
            });
        }
    }
    u.set_res_loading(false);
    u.set_res_scroll_y(0.0);
    u.set_res_page(page);
    let pages = total.map(page_count).unwrap_or(0);
    u.set_res_pages(pages);
    // 总数未知时（中文词表合并）用「本页是否满页」判断还有没有下一页
    let has_next = match total {
        Some(t) => (offset as u64) + (n as u64) < t as u64,
        None => n as u32 >= RES_PAGE,
    };
    u.set_res_has_next(has_next);
    u.set_res_items(ModelRc::new(VecModel::from(res_items())));
    u.set_res_state(SharedString::from(if n == 0 {
        if page > 1 {
            format!("第 {page} 页没有更多结果，可以回上一页")
        } else {
            "没有匹配结果，换个关键词或放宽筛选".to_string()
        }
    } else if let Some(t) = total {
        format!("共 {t} 个结果 · 第 {page} 页")
    } else {
        format!("第 {page} 页 · 本页 {n} 条")
    }));
    // 图标与简介翻译异步补：先让文字结果出来，别等 CDN / 翻译服务
    if !icon_jobs.is_empty() {
        spawn_icons(u.as_weak(), src, my, icon_jobs);
    }
    if !desc_jobs.is_empty() {
        spawn_translations(u.as_weak(), src, my, desc_jobs);
    }
}

/// 异步批量补齐 MCIM 中文简介（失败静默降级为原英文简介）
fn spawn_translations(weak: slint::Weak<AppWindow>, src: i32, my: u64, ids: Vec<String>) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        let added = rt.block_on(localize::fetch_desc_batch(src, &ids));
        if added == 0 {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if res_gen().load(Ordering::Relaxed) != my {
                return;
            }
            let Some(u) = weak.upgrade() else { return };
            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
            let cur = u.get_res_detail().to_string();
            if !cur.is_empty() {
                if let Some(desc) = localize::cached_desc(src, &cur) {
                    u.set_res_d_desc(SharedString::from(short_text(&desc, 220)));
                }
            }
        });
    });
}

/// 图标异步补齐（第一屏先出文字，图标回来再刷一次列表）
fn spawn_icons(weak: slint::Weak<AppWindow>, src: i32, my: u64, jobs: Vec<(String, String, String)>) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        rt.block_on(async {
            futures_util::stream::iter(jobs)
                .map(|(id, key, url)| async move {
                    if res_gen().load(Ordering::Relaxed) != my {
                        return (id, None);
                    }
                    let got = if src == 1 {
                        curseforge::icon(&url, &key).await
                    } else {
                        modrinth::fetch_icon(&url, &key).await
                    };
                    let decoded = got.and_then(|path| {
                        let img = image::open(&path).ok()?.into_rgba8();
                        let (width, height) = img.dimensions();
                        Some((
                            path,
                            ResIconPixels {
                                width,
                                height,
                                rgba: img.into_raw(),
                            },
                        ))
                    });
                    (id, decoded)
                })
                .buffer_unordered(8)
                .chunks(4)
                .for_each(|icons| {
                    let weak = weak.clone();
                    async move {
                        let icons: Vec<(String, PathBuf, ResIconPixels)> = icons
                            .into_iter()
                            .filter_map(|(id, decoded)| {
                                decoded.map(|(path, pixels)| (id, path, pixels))
                            })
                            .collect();
                        if icons.is_empty() {
                            return;
                        }
                        let _ = slint::invoke_from_event_loop(move || {
                            if res_gen().load(Ordering::Relaxed) != my {
                                return;
                            }
                            let Some(u) = weak.upgrade() else { return };
                            {
                                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                for (id, path, pixels) in icons {
                                    if let Some(e) = store.iter_mut().find(|e| e.hit.project_id == id) {
                                        if e.icon.is_none() {
                                            e.icon = Some(path);
                                            e.icon_pixels = Some(pixels);
                                        }
                                    }
                                }
                            }
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            // 详情页可能在图标回来之前就点开了，这里顺手补一次
                            let cur = u.get_res_detail().to_string();
                            if !cur.is_empty() {
                                let pixels = {
                                    let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                    store
                                        .iter()
                                        .find(|e| e.hit.project_id == cur)
                                        .and_then(|e| e.icon_pixels.clone())
                                };
                                if let Some(img) = pixels.as_ref().and_then(res_icon_image) {
                                    u.set_res_d_icon(img);
                                    u.set_res_d_has_icon(true);
                                }
                            }
                        });
                    }
                })
                .await;
        });
    });
}
