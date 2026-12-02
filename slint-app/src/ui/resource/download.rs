//! 资源下载页 - download

use crate::prelude::*;

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 点卡片上的下载：挑一个匹配当前版本的文件，落到对应文件夹
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_download(move |id| {
            let Some(u) = u.upgrade() else { return };
            let id = id.to_string();
            if id.is_empty() {
                return;
            }
            let cfg = settings::Settings::load();
            let (cat, mc, loader, version, title) = {
                let s = st.borrow();
                (
                    s.res_cat,
                    res_mc_of(&s, s.res_all_mc),
                    res_loader_of(&s),
                    res_version_of(&s),
                    res_title_of(&id),
                )
            };
            set_res_state_of(&id, "下载中…");
            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
            u.set_toast_text(SharedString::from(format!("开始下载 {title}")));
            u.set_show_toast(true);

            let ua = modrinth_ua(&cfg);
            let dir = modrinth::dest_dir(cat, &version, cfg.version_isolation);
            let dir_name = modrinth::dir_label(cat);
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let pid = id.clone();
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                let res = rt.block_on(async move {
                    let file = modrinth::pick_file(&ua, &pid, &mc, &loader, cat).await?;
                    // 远端文件名只取最后一段，防止带路径
                    let name = file
                        .filename
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if name.is_empty() {
                        return Err("远端没给文件名".to_string());
                    }
                    let dest = dir.join(&name);
                    let mirror = net::Mirror::new("official", "");
                    let prog = net::Progress::new(&name);
                    let sha1 = file.hashes.get("sha1").cloned().filter(|s| !s.is_empty());
                    let task = net::DlTask::new(&mirror, &file.url, dest.clone(), sha1, file.size);
                    net::download_all(None, vec![task], &prog, 2).await?;
                    Ok::<String, String>(name)
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    match res {
                        Ok(name) => {
                            set_res_state_of(&id, "已下载");
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            u.set_toast_text(SharedString::from(format!("已下载到 {dir_name}\\{name}")));
                        }
                        Err(e) => {
                            set_res_state_of(&id, "失败");
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            u.set_toast_text(SharedString::from(format!("下载失败：{e}")));
                        }
                    }
                    u.set_show_toast(true);
                });
            });
        });
    }
    // 详情页进度条上的「取消」：打断当前这一份文件的下载（.part 留着，下次能续传）
    {
        let u = ui.as_weak();
        ui.on_res_dl_cancel(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_res_dl_busy() {
                u.set_toast_text(SharedString::from("当前没有正在下载的文件"));
                u.set_show_toast(true);
                return;
            }
            let hit = {
                let slot = res_slot().lock().unwrap_or_else(|e| e.into_inner());
                match slot.as_ref() {
                    Some(p) => {
                        p.cancel.store(true, Ordering::Relaxed);
                        // 上报线程每 220ms 用 prog 的标签刷界面，只改 UI 属性会被盖掉
                        p.set_label("正在取消…");
                        true
                    }
                    None => false,
                }
            };
            if hit {
                u.set_res_dl_stage(SharedString::from("正在取消…"));
                u.set_toast_text(SharedString::from("正在取消下载…"));
            } else {
                u.set_toast_text(SharedString::from("当前没有正在下载的文件"));
            }
            u.set_show_toast(true);
        });
    }
    // 详情页：下载某一行的版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_dl_ver(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let idx = idx.max(0) as usize;
            let cfg = settings::Settings::load();
            let (cat, version) = {
                let s = st.borrow();
                (s.res_cat, res_version_of(&s))
            };
            let (filename, url, sha1, size, file_id) = {
                let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                match store.get_mut(idx) {
                    Some(v) => {
                        v.state = "下载中…".into();
                        (v.filename.clone(), v.url.clone(), v.sha1.clone(), v.size, v.file_id)
                    }
                    None => return,
                }
            };
            // CurseForge 里作者禁止第三方分发时没有直链：现问一次 download-url，还拿不到就让人去网页下
            if url.trim().is_empty() {
                let (mid, slug) = {
                    let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                    match &*g {
                        Some(ResDetail::Cf { m, .. }) => (m.id, m.slug.clone()),
                        _ => (0, String::new()),
                    }
                };
                if mid == 0 || file_id == 0 {
                    u.set_toast_text(SharedString::from("这个文件没有直链，请到项目页下载".to_string()));
                    u.set_show_toast(true);
                    return;
                }
                let weak = u.as_weak();
                let ver = version.clone();
                let iso = cfg.version_isolation;
                let (name, sha, sz) = (filename.clone(), sha1.clone(), size);
                std::thread::spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                        return;
                    };
                    let got = rt.block_on(curseforge::download_url(&mid.to_string(), file_id));
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        match got {
                            Some(link) => {
                                {
                                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(v) = store.get_mut(idx) {
                                        v.url = link.clone();
                                        v.state = String::new();
                                    }
                                }
                                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                                u.set_toast_text(SharedString::from(format!("开始下载 {name}")));
                                u.set_show_toast(true);
                                spawn_res_file_download(
                                    &u,
                                    ResFileJob {
                                        cat,
                                        version_name: ver,
                                        isolation: iso,
                                        filename: name,
                                        url: link,
                                        sha1: sha,
                                        size: sz,
                                        ver_idx: Some(idx),
                                    },
                                );
                            }
                            None => {
                                {
                                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(v) = store.get_mut(idx) {
                                        v.state = "无直链".into();
                                    }
                                }
                                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                                open_url(&curseforge::mod_url(cat, &slug, mid));
                                u.set_toast_text(SharedString::from("这个文件只能去 CurseForge 网页下载，已打开项目页".to_string()));
                                u.set_show_toast(true);
                            }
                        }
                    });
                });
                return;
            }
            u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
            u.set_toast_text(SharedString::from(format!("开始下载 {filename}")));
            u.set_show_toast(true);
            spawn_res_file_download(
                &u,
                ResFileJob {
                    cat,
                    version_name: version,
                    isolation: cfg.version_isolation,
                    filename,
                    url,
                    sha1,
                    size,
                    ver_idx: Some(idx),
                },
            );
        });
    }
}
