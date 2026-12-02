//! 资源下载页 - search

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 搜索（分类切换、回车、点搜索按钮、筛选变化都走这里）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_search(move || {
            let Some(u) = u.upgrade() else { return };
            let cfg = settings::Settings::load();
            let (src, query) = {
                let mut s = st.borrow_mut();
                s.res_q = u.get_res_q().to_string();
                s.res_cat = u.get_res_cat();
                s.res_src = u.get_res_src();
                push_res_labels(&u, &s);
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
            let ua = modrinth_ua(&cfg);
            {
                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                store.clear();
            }
            u.set_res_items(ModelRc::new(VecModel::from(Vec::<ResItem>::new())));
            u.set_res_state(SharedString::from(if src == 1 {
                "正在查询 CurseForge…"
            } else {
                "正在查询 Modrinth…"
            }));
            let my = res_gen().fetch_add(1, Ordering::Relaxed) + 1;
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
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
                        curseforge::search(&cf, 24).await
                    } else if localize::is_cn(&query.text) {
                        // 中文关键词走本地词表反查英文项目；英文照旧直接交给 Modrinth
                        modrinth::search_cn(&ua, &query, 24).await
                    } else {
                        modrinth::search(&ua, &query, 24).await
                    }
                });
                let _ = slint::invoke_from_event_loop(move || {
                    if res_gen().load(Ordering::Relaxed) != my {
                        return;
                    }
                    let Some(u) = weak.upgrade() else { return };
                    match out {
                        Ok(hits) => {
                            let n = hits.len();
                            let icon_jobs: Vec<(String, String, String)> = hits
                                .iter()
                                .filter_map(|h| {
                                    h.icon_url.as_deref().filter(|s| !s.is_empty()).map(|url| {
                                        // 图标缓存用 project_id 命名；CF 的 id 是纯数字，
                                        // 加前缀免得和 Modrinth 的数字 id 撞名
                                        let key = if src == 1 {
                                            format!("cf-{}", h.project_id)
                                        } else {
                                            h.project_id.clone()
                                        };
                                        (h.project_id.clone(), key, url.to_string())
                                    })
                                })
                                .collect();
                            {
                                let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                store.clear();
                                for h in hits {
                                    store.push(ResEntry { hit: h, icon: None, state: String::new() });
                                }
                            }
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            u.set_res_state(SharedString::from(if n == 0 {
                                "没有匹配结果，换个关键词或放宽筛选".to_string()
                            } else {
                                format!("共 {n} 个结果")
                            }));
                            // 图标第二批补：先让文字结果出来，别等 CDN
                            if !icon_jobs.is_empty() {
                                let weak2 = u.as_weak();
                                let my2 = my;
                                std::thread::spawn(move || {
                                    let Ok(rt2) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                                        return;
                                    };
                                    let icons = rt2.block_on(async {
                                        futures_util::future::join_all(icon_jobs.iter().map(|(id, key, url)| async {
                                            let got = if src == 1 {
                                                curseforge::icon(url, key).await
                                            } else {
                                                modrinth::fetch_icon(url, key).await
                                            };
                                            (id.clone(), got)
                                        }))
                                        .await
                                    });
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if res_gen().load(Ordering::Relaxed) != my2 {
                                            return;
                                        }
                                        let Some(u) = weak2.upgrade() else { return };
                                        {
                                            let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                            for (id, path) in icons {
                                                if let Some(e) = store.iter_mut().find(|e| e.hit.project_id == id) {
                                                    if e.icon.is_none() {
                                                        e.icon = path;
                                                    }
                                                }
                                            }
                                        }
                                        u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                                        // 详情页可能在图标回来之前就点开了，这里顺手补一次
                                        let cur = u.get_res_detail().to_string();
                                        if !cur.is_empty() {
                                            let path = {
                                                let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
                                                store
                                                    .iter()
                                                    .find(|e| e.hit.project_id == cur)
                                                    .and_then(|e| e.icon.clone())
                                            };
                                            if let Some(p) = path {
                                                if let Ok(img) = slint::Image::load_from_path(&p) {
                                                    if img.size().width > 0 {
                                                        u.set_res_d_icon(img);
                                                        u.set_res_d_has_icon(true);
                                                    }
                                                }
                                            }
                                        }
                                    });
                                });
                            }
                        }
                        Err(e) => {
                            u.set_res_state(SharedString::from(format!("搜索失败：{e}")));
                        }
                    }
                });
            });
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
