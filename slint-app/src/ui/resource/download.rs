//! 资源下载页 - download

use crate::prelude::*;
use super::mod_install::{self, Source};

/// 真正开始下载详情页的某一版本（确认过「先卸载再安装」之后也走这里）
fn start_ver_download(u: &AppWindow, st: &Rc<RefCell<AppState>>, idx: usize) {
    // 消费点击时的行快照，异步取得直链之后仍对应同一次点击。
    let candidate = u.get_resource_delivery_candidate();
    u.set_resource_delivery_candidate(Default::default());
    let delivery = (candidate.index == idx as i32
        && !candidate.project.is_empty()
        && candidate.project == u.get_res_detail())
        .then_some(candidate);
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
                                delivery,
                                project_id: None,
                                sha512: None,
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
        u,
        ResFileJob {
            cat,
            version_name: version,
            isolation: cfg.version_isolation,
            filename,
            url,
            sha1,
            size,
            ver_idx: Some(idx),
            delivery,
                                project_id: None,
                                sha512: None,
        },
    );
}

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
            if cat == 0 {
                let s = st.borrow();
                mod_install::start(&u, &s, Source::Quick { project: id, cf: s.res_src == 1 });
                return;
            }
            set_res_state_of(&id, "下载中…");
            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
            u.set_toast_text(SharedString::from(format!("开始下载 {title}")));
            u.set_show_toast(true);

            let ua = modrinth_ua(&cfg);
            let isolation = cfg.version_isolation;
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let pid = id.clone();
                let res = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt.block_on(modrinth::pick_file(&ua, &pid, &mc, &loader, cat)),
                    Err(e) => Err(format!("创建运行时失败：{e}")),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    match res {
                        Ok(file) => {
                            let filename = file.filename.rsplit(['/', '\\']).next().unwrap_or("").trim().to_string();
                            if filename.is_empty() || filename == "." || filename == ".." {
                                set_res_state_of(&id, "失败");
                                u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                                show_error_brief(&u, "远端文件名无效".to_string());
                                return;
                            }
                            spawn_res_file_download(&u, ResFileJob {
                                cat,
                                version_name: version,
                                isolation,
                                filename,
                                url: file.url,
                                sha1: file.hashes.get("sha1").cloned().unwrap_or_default(),
                                sha512: file.hashes.get("sha512").cloned().filter(|h| !h.is_empty()),
                                size: file.size,
                                ver_idx: None,
                                delivery: None,
                                project_id: Some(id),
                            });
                        }
                        Err(e) => {
                            set_res_state_of(&id, "失败");
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                            show_error_brief(&u, format!("下载失败：{e}"));
                        }
                    }
                });
            });
        });
    }
    // 详情页：下载某一行的版本。
    // 已经装了同一版本 → 直接拦；装了别的版本 → 弹确认，确认后先卸载旧的再装
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_dl_ver(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let idx = idx.max(0) as usize;
            let (this_installed, installed_at) = {
                let store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                (
                    store.get(idx).map(|v| v.installed).unwrap_or(false),
                    store.iter().position(|v| v.installed),
                )
            };
            if this_installed {
                u.set_toast_text(SharedString::from("这个版本已经安装过了，不用重复安装".to_string()));
                u.set_show_toast(true);
                return;
            }
            if st.borrow().res_cat == 0 {
                let source = {
                    let rows = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                    rows.get(idx).and_then(|row| row.mod_file.as_ref())
                        .filter(|file| file.has_deps())
                        .map(|file| Source::Row {
                            file: Box::new(file.clone()),
                            previous: rows.iter().filter_map(|row| row.mod_file.clone()).collect(),
                        })
                };
                if let Some(source) = source {
                    mod_install::start(&u, &st.borrow(), source);
                    return;
                }
            }
            let Some(old_idx) = installed_at else {
                *res_pending().lock().unwrap_or_else(|e| e.into_inner()) = None;
                start_ver_download(&u, &st, idx);
                return;
            };
            // 已装的是另一个版本：把两个版本号都写进确认文案，用户能对上
            let (new_num, new_file, old_num, old_file) = {
                let store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                let new = store.get(idx);
                let old = store.get(old_idx);
                match (new, old) {
                    (Some(new), Some(old)) => (
                        new.number.clone(),
                        new.filename.clone(),
                        old.number.clone(),
                        old.filename.clone(),
                    ),
                    _ => return,
                }
            };
            *res_pending().lock().unwrap_or_else(|e| e.into_inner()) = Some(idx);
            u.set_res_replace_tip(SharedString::from(format!(
                "当前实例已经装了「{old_num}」版本（{old_file}）。继续会先把这个已安装的版本卸载，再安装「{new_num}」版本（{new_file}）。"
            )));
            u.set_show_res_replace(true);
        });
    }
    // 「卸载并安装」确认后：删掉旧版本文件，接着下载选中的版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_replace_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            let Some(idx) = res_pending().lock().unwrap_or_else(|e| e.into_inner()).take() else {
                return;
            };
            let cfg = settings::Settings::load();
            let (cat, version) = {
                let s = st.borrow();
                (s.res_cat, res_version_of(&s))
            };
            match remove_installed(cat, &version, cfg.version_isolation) {
                Ok(names) => {
                    refresh_installed(cat, &version, cfg.version_isolation);
                    u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                    if names.is_empty() {
                        u.set_toast_text(SharedString::from(
                            "没找到要卸载的旧文件，直接安装选中的版本".to_string(),
                        ));
                    } else {
                        u.set_toast_text(SharedString::from(format!(
                            "已卸载旧版本（{}），开始安装新版本",
                            names.join("、")
                        )));
                    }
                    u.set_show_toast(true);
                    start_ver_download(&u, &st, idx);
                }
                Err(e) => {
                    show_error_brief(&u, format!("卸载旧版本失败：{e}"));
                }
            }
        });
    }
}
