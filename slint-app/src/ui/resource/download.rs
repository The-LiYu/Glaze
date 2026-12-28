//! 资源详情只在点击时读取行号。确认、解析直链和提交都绑定同一个项目和安装位置。
use super::mod_install::{self, Source};
use crate::mc::resource_file::{self, Plan, Spec};
use crate::prelude::*;

thread_local! {
    static DETAIL: RefCell<Option<Session>> = const { RefCell::new(None) };
    static PENDING: RefCell<Option<(Job, crate::ResDeliveryRow)>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub(super) struct Session {
    generation: u64,
    src: i32,
    project: String,
    cat: i32,
    root: PathBuf,
    version: String,
    isolation: bool,
    dir: PathBuf,
}

impl Session {
    fn new(src: i32, project: &str, cat: i32, version: &str, isolation: bool) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            src,
            project: project.to_owned(),
            cat,
            root: paths::game_dir(),
            version: version.to_owned(),
            isolation,
            dir: modrinth::dest_dir(cat, version, isolation),
        }
    }

    fn visible(&self, u: &AppWindow) -> bool {
        u.get_res_detail().as_str() == self.project
            && DETAIL.with_borrow(|s| s.as_ref().is_some_and(|s| s.generation == self.generation))
    }

    fn target_current(&self, u: &AppWindow) -> bool {
        self.cat == u.get_res_cat()
            && self.root == paths::game_dir()
            && self.version == u.get_sel_name().as_str()
            && self.isolation == settings::Settings::load().version_isolation
            && self.dir == modrinth::dest_dir(self.cat, &self.version, self.isolation)
    }

    pub(super) fn current(&self, u: &AppWindow) -> bool {
        self.visible(u) && self.target_current(u)
    }
}

pub(super) fn close(u: &AppWindow) {
    DETAIL.take();
    PENDING.take();
    u.set_show_res_replace(false);
    u.set_resource_delivery_candidate(Default::default());
}

pub(super) fn open(
    u: &AppWindow,
    src: i32,
    project: &str,
    cat: i32,
    version: &str,
    isolation: bool,
) -> Session {
    close(u);
    let session = Session::new(src, project, cat, version, isolation);
    DETAIL.set(Some(session.clone()));
    session
}

pub(super) struct Job {
    session: Session,
    plan: Plan,
    file_id: String,
    url: String,
    quick: bool,
}

fn toast(u: &AppWindow, text: impl Into<SharedString>) {
    u.set_toast_text(text.into());
    u.set_show_toast(true);
}

fn busy(u: &AppWindow) -> bool {
    if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(u)
        .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
    {
        toast(u, msg);
        return true;
    }
    if u.get_res_dl_busy() {
        toast(u, "已有资源下载正在进行");
        return true;
    }
    false
}

impl Job {
    pub(super) fn old_name(&self) -> Option<String> {
        self.plan
            .old
            .as_ref()
            .and_then(|(p, _)| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
    }

    fn visible(&self, u: &AppWindow) -> bool {
        if !self.session.target_current(u) {
            return false;
        }
        if self.quick {
            self.session.generation == res_gen().load(Ordering::Relaxed)
                && self.session.src == u.get_res_src()
        } else {
            self.session.visible(u)
        }
    }

    fn update(&self, u: &AppWindow, state: &str) {
        if !self.visible(u) {
            return;
        }
        if self.quick {
            set_res_state_of(&self.session.project, state);
            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
        } else {
            let mut rows = res_vers().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(row) = rows
                .iter_mut()
                .find(|r| r.file_id == self.file_id && r.spec == self.plan.new)
            {
                row.state = state.into();
            }
            drop(rows);
            u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
        }
    }

    async fn check(&self, weak: &slint::Weak<AppWindow>) -> Result<(), String> {
        let session = self.session.clone();
        let quick = self.quick;
        let (tx, rx) = tokio::sync::oneshot::channel();
        weak.upgrade_in_event_loop(move |u| {
            let ok = if quick {
                session.target_current(&u)
                    && session.src == u.get_res_src()
                    && session.generation == res_gen().load(Ordering::Relaxed)
            } else {
                session.current(&u)
            };
            let _ = tx.send(ok);
        })
        .map_err(|e| e.to_string())?;
        if rx.await.unwrap_or(false) {
            Ok(())
        } else {
            Err("资源详情或目标已变化，已取消下载，请重新选择".into())
        }
    }

    pub(super) async fn run(
        &mut self,
        weak: &slint::Weak<AppWindow>,
        prog: &net::Progress,
        emitter: &report::Emitter,
    ) -> Result<(), String> {
        let _report = prog.keep_reporting(Some(emitter.clone()), "install-progress");
        if self.url.trim().is_empty() && self.session.src == 1 {
            if let Ok(id) = self.file_id.parse::<u64>() {
                self.url = curseforge::download_url(&self.session.project, id)
                    .await
                    .unwrap_or_default();
            }
        }
        prog.ensure_not_cancelled()?;
        self.check(weak).await?;
        self.plan
            .install(&self.url, prog, emitter, self.check(weak))
            .await
    }

    pub(super) fn finish_ui(&self, u: &AppWindow, result: Result<Option<String>, String>) {
        let s = &self.session;
        match result {
            Ok(custom) => {
                if !self.quick && s.current(u) {
                    refresh_installed(s.cat, &s.version, s.isolation);
                }
                self.update(u, if self.quick { "已下载" } else { "" });
                let msg = custom.unwrap_or_else(|| {
                    let action = if self.plan.old.is_some() {
                        "已替换"
                    } else {
                        "已下载"
                    };
                    let name = self
                        .plan
                        .dest
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy();
                    format!("{action}到 {}\\{name}", modrinth::dir_label(s.cat))
                });
                toast(u, msg);
            }
            Err(e) if e.contains("取消") && !e.contains("恢复失败") => {
                self.update(u, "");
                toast(u, e);
            }
            Err(e) if self.url.trim().is_empty() && s.src == 1 && s.current(u) => {
                self.update(u, "无直链");
                if let Some(ResDetail::Cf { m, .. }) =
                    &*res_detail_cur().lock().unwrap_or_else(|e| e.into_inner())
                {
                    open_url(&curseforge::mod_url(s.cat, &m.slug, m.id));
                }
                toast(u, format!("{e}，请到 CurseForge 项目页下载"));
            }
            Err(e) => {
                self.update(u, "失败");
                show_error_brief(u, format!("下载失败：{e}"));
            }
        }
    }

    fn start(mut self, u: &AppWindow, candidate: crate::ResDeliveryRow) {
        if busy(u) {
            return;
        }
        if !self.visible(u) || !self.session.target_current(u) {
            toast(u, "目标已变化，请重新打开资源详情");
            return;
        }
        let (prog, emitter) =
            DownloadSlot::Resource.start(u, &self.plan.new.name, "资源下载", "检查资源文件");
        self.update(u, "下载中…");
        if !self.quick && candidate.project.as_str() == self.session.project {
            u.invoke_deliver_resource_row(candidate);
        }
        toast(u, format!("开始下载 {}", self.plan.new.name));
        let weak = u.as_weak();
        std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| rt.block_on(self.run(&weak, &prog, &emitter)));
            let _ = slint::invoke_from_event_loop(move || {
                let Some(u) = weak.upgrade() else { return };
                DownloadSlot::Resource.finish(&u);
                self.finish_ui(&u, result.map(|()| None));
            });
        });
    }
}

pub(super) fn build_row_job(
    session: Session,
    rows: &[ResVer],
    idx: usize,
) -> Result<(Job, String, String), String> {
    let row = rows.get(idx).ok_or("请刷新版本列表")?;
    let names: Vec<_> = rows
        .iter()
        .map(|v| v.spec.name.to_ascii_lowercase())
        .collect();
    let found = resource_file::candidates(&session.dir, &names)?;
    let installed: Vec<_> = rows.iter().filter(|r| r.installed).collect();
    let (old, number) = match (&found[..], &installed[..]) {
        ([], []) => (None, String::new()),
        ([path], [v]) if v.spec.candidate(path) => {
            (Some((path.clone(), v.spec.clone())), v.number.clone())
        }
        _ => {
            return Err("旧文件有变化、身份不明或存在多个候选，已保留原件，请手动核对并刷新".into())
        }
    };
    let plan = Plan::new(session.dir.clone(), row.spec.clone(), old, names)?;
    let job = Job {
        session,
        plan,
        file_id: row.file_id.clone(),
        url: row.url.clone(),
        quick: false,
    };
    Ok((job, number, row.number.clone()))
}

fn select(u: &AppWindow, state: &AppState, idx: usize) -> Result<(), String> {
    PENDING.take();
    if busy(u) {
        return Ok(());
    }
    let session = DETAIL
        .with_borrow(Clone::clone)
        .filter(|s| s.current(u))
        .ok_or("目标已变化，请重新打开资源详情")?;
    let rows = res_vers().lock().unwrap_or_else(|e| e.into_inner());
    let row = rows.get(idx).ok_or("请刷新版本列表")?;
    if row.file_id.is_empty() || row.file_id == "0" {
        return Err("缺少资源文件标识，请刷新版本列表".into());
    }
    if row.installed {
        toast(u, "这个版本已经安装过了，不用重复安装");
        return Ok(());
    }
    if session.cat == 0 {
        if let Some(file) = row.mod_file.as_ref().filter(|f| f.has_deps()) {
            let single = build_row_job(session.clone(), &rows, idx).map(|(job, _, _)| job);
            let source = Source::Row {
                file: Box::new(file.clone()),
                previous: rows.iter().filter_map(|v| v.mod_file.clone()).collect(),
                session,
                single: Box::new(single),
            };
            drop(rows);
            mod_install::start(u, state, source);
            return Ok(());
        }
    }
    let candidate = u.get_resource_delivery_candidate();
    u.set_resource_delivery_candidate(Default::default());
    let (job, number, new_number) = build_row_job(session, &rows, idx)?;
    drop(rows);
    if let Some((path, _)) = &job.plan.old {
        u.set_res_replace_tip(format!("旧版  {number}（{}）\n新版  {new_number}（{}）\n目标  {}\n\n新文件下载并校验通过后才会替换旧版。",
            path.file_name().unwrap_or_default().to_string_lossy(),
            job.plan.dest.file_name().unwrap_or_default().to_string_lossy(),job.session.dir.display()).into());
        PENDING.set(Some((job, candidate)));
        u.set_show_res_replace(true);
    } else {
        job.start(u, candidate);
    }
    Ok(())
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    let u = ui.as_weak();
    let st = state.clone();
    ui.on_res_download(move |id| {
        let Some(u) = u.upgrade() else { return };
        if id.is_empty() || busy(&u) {
            return;
        }
        let id = id.to_string();
        let s = st.borrow();
        if s.res_cat == 0 {
            mod_install::start(
                &u,
                &s,
                Source::Quick {
                    project: id,
                    cf: s.res_src == 1,
                },
            );
            return;
        }
        let cfg = settings::Settings::load();
        let mut session = Session::new(
            s.res_src,
            &id,
            s.res_cat,
            &res_version_of(&s),
            cfg.version_isolation,
        );
        session.generation = res_gen().load(Ordering::Relaxed);
        let mc = res_mc_of(&s, s.res_all_mc);
        let loader = res_loader_of(&s);
        let weak = u.as_weak();
        std::thread::spawn(move || {
            let picked = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| {
                    rt.block_on(modrinth::pick_file(
                        &modrinth_ua(&cfg),
                        &id,
                        &mc,
                        &loader,
                        session.cat,
                    ))
                });
            let _ = slint::invoke_from_event_loop(move || {
                let Some(u) = weak.upgrade() else { return };
                if !session.target_current(&u)
                    || session.generation != res_gen().load(Ordering::Relaxed)
                {
                    return;
                }
                let result = picked.and_then(|file| {
                    let spec = Spec::mr(&file);
                    let names = vec![spec.name.to_ascii_lowercase()];
                    let plan = Plan::new(session.dir.clone(), spec, None, names)?;
                    Ok(Job {
                        session,
                        plan,
                        url: file.url,
                        file_id: String::new(),
                        quick: true,
                    })
                });
                match result {
                    Ok(job) => job.start(&u, Default::default()),
                    Err(e) => show_error_brief(&u, format!("下载失败：{e}")),
                }
            });
        });
    });
    let u = ui.as_weak();
    ui.on_res_dl_ver(move |idx| {
        let Some(u) = u.upgrade() else { return };
        if let Ok(i) = usize::try_from(idx) {
            if let Err(e) = select(&u, &state.borrow(), i) {
                show_error_brief(&u, e);
            }
        }
        u.set_resource_delivery_candidate(Default::default());
    });
    let u = ui.as_weak();
    ui.on_res_replace_cancel(move || {
        PENDING.take();
        if let Some(u) = u.upgrade() {
            u.set_show_res_replace(false);
        }
    });
    let u = ui.as_weak();
    ui.on_res_replace_confirm(move || {
        let Some(u) = u.upgrade() else { return };
        u.set_show_res_replace(false);
        if let Some((job, candidate)) = PENDING.take() {
            job.start(&u, candidate);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    fn row(name: &str, id: &str, data: &[u8], url: &str, installed: bool) -> ResVer {
        ResVer {
            mod_file: None,
            number: id.into(),
            kind: "release".into(),
            date: String::new(),
            loader: String::new(),
            game: "1.21.1".into(),
            spec: Spec {
                name: name.into(),
                size: data.len() as u64,
                sha1: format!("{:x}", Sha1::digest(data)),
                sha512: None,
            },
            url: url.into(),
            file_id: id.into(),
            state: String::new(),
            installed,
        }
    }

    fn http_fixture() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0; 4096];
                let _ = stream.read(&mut request);
                let response = if request.starts_with(b"GET /404") {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnew"
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        url
    }

    fn wait_idle(ui: &AppWindow) {
        let deadline = Instant::now() + Duration::from_secs(45);
        let timer = slint::Timer::default();
        let weak = ui.as_weak();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(25), move || {
            if weak.upgrade().is_none_or(|u| !u.get_res_dl_busy()) || Instant::now() >= deadline {
                slint::quit_event_loop().unwrap();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(!ui.get_res_dl_busy(), "任务在超时后仍未释放");
        assert!(res_slot().lock().unwrap().is_none(), "资源取消句柄未释放");
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调和本地 HTTP，使用临时游戏根"]
    fn replacement_callbacks_preserve_files_and_release_slot() {
        let root = std::env::temp_dir().join(format!("glaze-callback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        assert_eq!(paths::init(), root);
        paths::set_game_root("");
        let ui = AppWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState {
            root, versions: Vec::new(), manifest: Vec::new(), accounts: Vec::new(),
            sel: None, dl_filter: String::new(), dl_search: String::new(), ip_edited: false,
            res_cat: 3, res_q: String::new(), res_all_mc: false, res_loader: "auto".into(),
            res_sort: 0, res_src: 0, res_page: 1,
        }));
        bind(&ui, state);
        crate::ui::downloads::bind(&ui);
        let server = http_fixture();
        let version = "Fabric-1.21.1";
        for isolation in [true, false] {
            let mut cfg = settings::Settings::load();
            cfg.version_isolation = isolation;
            cfg.save().unwrap();
            ui.set_res_cat(3);
            ui.set_sel_name(version.into());
            let session = open(&ui, 0, "fixture", 3, version, isolation);
            ui.set_res_detail("fixture".into());
            let path = session.dir.join("old.zip");
            std::fs::create_dir_all(&session.dir).unwrap();
            std::fs::write(&path, b"old").unwrap();
            *res_vers().lock().unwrap() = vec![
                row("old.zip", "old-version", b"old", "", true),
                row("new.zip", "new-version", b"new", &format!("{server}/404"), false),
            ];
            ui.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));

            ui.invoke_res_dl_ver(1);
            assert!(ui.get_show_res_replace());
            assert!(ui.get_res_replace_tip().contains("old.zip"));
            assert!(ui.get_res_replace_tip().contains("new.zip"));
            ui.invoke_res_replace_cancel();
            assert!(!ui.get_show_res_replace());
            assert!(!ui.get_res_dl_busy());
            assert_eq!(std::fs::read(&path).unwrap(), b"old");

            let (existing, _) = DownloadSlot::Resource.start(&ui, "existing", "测试", "测试");
            ui.invoke_res_dl_ver(1);
            assert!(!ui.get_show_res_replace());
            assert!(ui.get_res_dl_busy());
            assert!(res_slot().lock().unwrap().as_ref().is_some_and(|p| std::sync::Arc::ptr_eq(&p.cancel, &existing.cancel)));
            DownloadSlot::Resource.finish(&ui);

            ui.invoke_res_dl_ver(1);
            ui.set_sel_name("other".into());
            ui.invoke_res_replace_confirm();
            assert!(!ui.get_res_dl_busy());
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            ui.set_sel_name(version.into());

            ui.invoke_res_dl_ver(1);
            ui.invoke_res_replace_confirm();
            assert!(ui.get_res_dl_busy());
            wait_idle(&ui);
            assert!(ui.get_show_error());
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            ui.set_show_error(false);

            // 同一个详情页的旧异步返回不能确认新实例、游戏根或隔离配置。
            let alternate_root = session.dir.join("other-root");
            ui.invoke_res_dl_ver(1);
            paths::set_game_root(&alternate_root.to_string_lossy());
            ui.invoke_res_replace_confirm();
            assert!(!ui.get_res_dl_busy());
            assert!(!alternate_root.exists());
            paths::set_game_root("");
            assert_eq!(std::fs::read(&path).unwrap(), b"old");

            res_vers().lock().unwrap()[1].url = format!("{server}/success");
            ui.invoke_res_dl_ver(1);
            ui.invoke_res_replace_confirm();
            assert!(ui.get_res_dl_busy());
            // 异步工作已启动，切到另一个项目（即使行下标相同）。
            open(&ui, 1, "other-project", 3, version, isolation);
            ui.set_res_detail("other-project".into());
            *res_vers().lock().unwrap() = vec![row("unrelated.zip", "other-row", b"x", "", false)];
            wait_idle(&ui);
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
            assert!(!session.dir.join("new.zip").exists());
            assert_eq!(res_vers().lock().unwrap()[0].file_id, "other-row");
            assert!(res_vers().lock().unwrap()[0].state.is_empty());
            open(&ui, 0, "fixture", 3, version, isolation);
            ui.set_res_detail("fixture".into());
            *res_vers().lock().unwrap() = vec![
                row("old.zip", "old-version", b"old", "", true),
                row("new.zip", "new-version", b"new", &format!("{server}/success"), false),
            ];
            ui.invoke_res_dl_ver(1);
            ui.invoke_res_replace_confirm();
            ui.invoke_res_dl_cancel();
            wait_idle(&ui);
            assert_eq!(std::fs::read(&path).unwrap(), b"old");

            ui.invoke_res_dl_ver(1);
            ui.invoke_res_replace_confirm();
            wait_idle(&ui);
            assert!(!path.exists());
            assert_eq!(std::fs::read(session.dir.join("new.zip")).unwrap(), b"new");
            assert!(res_vers().lock().unwrap()[1].installed);
            assert!(!res_vers().lock().unwrap()[0].installed);
            eprintln!("真实回调通过：隔离={isolation}，取消、忙碌、目标变化、失败、成功，任务均释放");
        }
    }
}
