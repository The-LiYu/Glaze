use super::super::tests::{row, wait_idle};
use super::*;
use slint::Model;
use std::fs;
use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::Instant;

thread_local! {
    pub(super) static CATALOGUE: RefCell<Option<Vec<(ModFile, Spec)>>> = const { RefCell::new(None) };
}

fn item(u: &AppWindow, index: usize) -> QueueItem {
    u.get_queue_items().row_data(index).unwrap()
}

fn select_resource(u: &AppWindow, version: &str, project: &str, url: &str) {
    u.set_sel_name(version.into());
    u.set_res_cat(3);
    open(u, 0, project, 3, version, true);
    u.set_res_detail(project.into());
    *res_vers().lock().unwrap() = vec![row(&format!("{project}.zip"), project, b"new", url, false)];
    u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
    u.invoke_res_dl_ver(0);
}

fn wait_dialog(u: &AppWindow) {
    let timer = slint::Timer::default();
    let weak = u.as_weak();
    let deadline = Instant::now() + Duration::from_secs(15);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(20),
        move || {
            if weak.upgrade().is_none_or(|u| u.get_show_mod_plan()) || Instant::now() > deadline {
                slint::quit_event_loop().unwrap();
            }
        },
    );
    slint::run_event_loop_until_quit().unwrap();
    assert!(u.get_show_mod_plan());
}

fn optional(u: &AppWindow, project: &str, url: &str) {
    u.set_sel_name("A".into());
    u.set_res_cat(0);
    open(u, 0, project, 0, "A", true);
    u.set_res_detail(project.into());
    let mut selected = row(&format!("{project}.jar"), project, b"new", url, false);
    let file = modrinth::File {
        filename: selected.spec.name.clone(),
        url: url.into(),
        size: 3,
        hashes: [("sha1".into(), selected.spec.sha1.clone())].into(),
        primary: true,
    };
    let v = modrinth::Version {
        id: project.into(),
        project_id: project.into(),
        dependencies: vec![modrinth::Dep {
            project_id: Some("optional".into()),
            dependency_type: "optional".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    selected.mod_file = Some(ModFile::mr(&v, &file));
    *res_vers().lock().unwrap() = vec![selected];
    u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
    u.invoke_res_dl_ver(0);
}

fn setup() -> (AppWindow, PathBuf) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../Temp")
        .join(format!("g16-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    std::env::set_var("GLAZE_ROOT", &root);
    assert_eq!(paths::init(), root);
    paths::set_game_root("");
    let game = paths::game_dir();
    let mut cfg = settings::Settings::load();
    cfg.version_isolation = true;
    cfg.save().unwrap();
    for name in ["A", "B"] {
        fs::create_dir_all(game.join("versions").join(name)).unwrap();
    }
    let u = AppWindow::new().unwrap();
    let state = Rc::new(RefCell::new(AppState {
        root: game.clone(),
        versions: vec![RawVersion {
            name: "A".into(),
            mc: "1.21.1".into(),
            loader_kind: "fabric".into(),
            loader_ver: String::new(),
            pack: String::new(),
            note: String::new(),
            kind: "release".into(),
            dir: game.join("versions/A"),
        }],
        manifest: vec![],
        accounts: vec![],
        sel: Some(0),
        dl_filter: String::new(),
        dl_search: String::new(),
        ip_edited: false,
        res_cat: 3,
        res_q: String::new(),
        res_all_mc: false,
        res_loader: "auto".into(),
        res_sort: 0,
        res_src: 0,
        res_page: 1,
    }));
    super::super::bind(&u, state);
    crate::ui::downloads::bind(&u);
    (u, game)
}

#[test]
#[ignore = "G16 独立 Slint 事件循环，Temp 合成实例和本机回环 HTTP"]
fn g16_queue_callbacks() {
    let (u, game) = setup();
    let a = game.join("versions/A/resourcepacks");
    let b = game.join("versions/B/resourcepacks");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sent, requests) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let fail = Arc::new(AtomicBool::new(true));
    let fail_server = fail.clone();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buf[..n]);
            let path = request.split_whitespace().nth(1).unwrap_or("").to_owned();
            if sent.send(path.clone()).is_err() {
                break;
            }
            if path == "/gate" {
                gate.recv_timeout(Duration::from_secs(15)).unwrap();
            }
            let header = if path == "/retry" && fail_server.load(Ordering::SeqCst) {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {header}\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnew"
            );
        }
    });
    let (install, _) = DownloadSlot::Install.start(&u, "install", "游戏安装", "准备中");
    let (foreign, _) = DownloadSlot::Resource.start(&u, "other", "测试", "准备中");
    select_resource(&u, "A", "blocked", &base);
    assert_eq!(u.get_queue_count(), 0);
    assert!(owns(&foreign.cancel));
    DownloadSlot::Resource.finish_if_owner(&u, &foreign.cancel);
    u.set_exp_busy(true);
    select_resource(&u, "A", "export-blocked", &base);
    assert_eq!(u.get_queue_count(), 0);
    assert!(res_slot().lock().unwrap().is_none());
    u.set_exp_busy(false);
    let missing = crate::ui::version::missing::try_begin_recheck_for_test(&game, "A");
    u.invoke_res_dl_ver(0);
    assert_eq!(u.get_queue_count(), 0);
    crate::ui::version::missing::end_test_op(&game, "A", missing);
    let batch = crate::ui::mods::begin_batch_for_test(&game, "A", &a, 2);
    u.invoke_res_dl_ver(0);
    assert_eq!(u.get_queue_count(), 0);
    crate::ui::mods::end_batch_for_test(batch);
    for blocked in [
        AppWindow::set_clone_busy,
        AppWindow::set_saves_busy,
        AppWindow::set_health_busy,
        AppWindow::set_upgrade_busy,
        AppWindow::set_bisect_busy,
        AppWindow::set_del_busy,
        AppWindow::set_launching,
    ] {
        blocked(&u, true);
        u.invoke_res_dl_ver(0);
        assert_eq!(u.get_queue_count(), 0);
        blocked(&u, false);
    }

    select_resource(&u, "A", "one", &format!("{base}/gate"));
    let first = res_slot().lock().unwrap().as_ref().unwrap().clone();
    u.invoke_res_dl_ver(0);
    select_resource(&u, "B", "two", &format!("{base}/two"));
    select_resource(&u, "B", "three", &format!("{base}/three"));
    assert_eq!(u.get_queue_count(), 3);
    assert_eq!(u.get_queue_items().row_count(), 3);
    assert_eq!(item(&u, 2).state, "waiting");
    assert!(u.get_queue_active() && u.get_res_dl_busy());
    assert!(crate::ui::mods::busy_conflict_for_launch(&u, &game, "B").is_some());
    assert!(crate::ui::mods::busy_conflict_for_instance(&u, &game, "A").is_some());
    assert!(matches!(
        crate::window_state::handle_close_request(&u),
        slint::CloseRequestResponse::KeepWindowShown
    ));
    let second = item(&u, 1);
    u.invoke_queue_cancel(second.task_id, second.attempt);
    u.invoke_res_dl_cancel();
    assert!(owns(&first.cancel) && !first.cancelled());
    assert_eq!(item(&u, 1).state, "cancelled");
    assert_eq!(u.get_queue_count(), 2);
    assert_eq!(
        requests.recv_timeout(Duration::from_secs(10)).unwrap(),
        "/gate"
    );
    assert!(!b.join("three.zip").exists());
    release.send(()).unwrap();
    wait_idle(&u);
    assert_eq!(requests.try_recv().unwrap(), "/three");
    assert!(requests.try_recv().is_err());
    assert_eq!(item(&u, 0).state, "done");
    assert_eq!(item(&u, 2).state, "done");
    assert_eq!(fs::read(a.join("one.zip")).unwrap(), b"new");
    assert_eq!(fs::read(b.join("three.zip")).unwrap(), b"new");
    assert!(!b.join("two.zip").exists() && !a.join("three.zip").exists());
    for dir in [&a, &b] {
        assert!(fs::read_dir(dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".glaze-")
        }));
    }
    assert!(u.get_install_busy() && !install.cancelled());
    assert!(DownloadSlot::Install.finish_if_owner(&u, &install.cancel));

    // Quick resolution happens once. Replacing every visible row cannot change a retry.
    u.set_sel_name("A".into());
    u.set_res_src(0);
    let selected = row("pinned.zip", "pin", b"new", &format!("{base}/retry"), false);
    let file = modrinth::File {
        filename: selected.spec.name.clone(),
        size: 3,
        url: selected.url,
        hashes: [("sha1".into(), selected.spec.sha1.clone())].into(),
        primary: true,
    };
    let version = modrinth::Version {
        id: "pin".into(),
        project_id: "quick".into(),
        ..Default::default()
    };
    CATALOGUE.set(Some(vec![(ModFile::mr(&version, &file), selected.spec)]));
    u.invoke_res_download("quick".into());
    let old = res_slot().lock().unwrap().as_ref().unwrap().clone();
    wait_idle(&u);
    let failed = item(&u, 3);
    assert_eq!(failed.state, "failed");
    assert!(!a.join("pinned.zip").exists());
    fail.store(false, Ordering::SeqCst);
    u.set_show_error(false);
    res_vers().lock().unwrap().clear();
    u.set_sel_name("B".into());
    u.invoke_queue_retry(failed.task_id, failed.attempt);
    let retry = item(&u, 3);
    assert_eq!(retry.task_id, failed.task_id);
    assert_eq!(retry.attempt, failed.attempt + 1);
    let current = res_slot().lock().unwrap().as_ref().unwrap().clone();
    assert!(!Arc::ptr_eq(&current.cancel, &old.cancel));
    u.invoke_queue_cancel(failed.task_id, failed.attempt);
    u.invoke_queue_retry(failed.task_id, failed.attempt);
    finish(
        &u,
        (failed.task_id, failed.attempt),
        &old.cancel,
        Err("过时".into()),
    );
    running(&u.as_weak(), &old);
    assert!(owns(&current.cancel) && !current.cancelled());
    wait_idle(&u);
    assert_eq!(item(&u, 3).state, "done");
    assert_eq!(fs::read(a.join("pinned.zip")).unwrap(), b"new");
    assert!(!b.join("pinned.zip").exists());
    assert!(requests.try_iter().all(|path| path == "/retry"));

    select_resource(&u, "A", "stop", &format!("{base}/gate"));
    assert_eq!(
        requests.recv_timeout(Duration::from_secs(10)).unwrap(),
        "/gate"
    );
    let active = item(&u, 4);
    let stop = res_slot().lock().unwrap().as_ref().unwrap().clone();
    optional(&u, "opt1", &format!("{base}/not-downloaded"));
    optional(&u, "opt2", &format!("{base}/confirmed"));
    assert!(!u.get_show_mod_plan());
    u.invoke_queue_cancel(active.task_id, active.attempt);
    assert_eq!(item(&u, 4).state, "cancelling");
    assert!(owns(&stop.cancel) && stop.cancelled());
    release.send(()).unwrap();
    wait_dialog(&u);
    assert_eq!(item(&u, 4).state, "cancelled");
    assert!(!a.join("stop.zip").exists());
    assert!(u.get_mod_plan_text().contains("opt1.jar"));
    let stale = u.get_mod_plan_token();
    u.invoke_mod_plan_choice(stale, 0);
    wait_dialog(&u);
    assert_eq!(item(&u, 5).state, "cancelled");
    assert_ne!(u.get_mod_plan_token(), stale);
    u.invoke_mod_plan_choice(stale, 2);
    u.invoke_mod_plan_toggle(stale, "optional".into());
    assert!(u.get_show_mod_plan() && !u.get_mod_plan_busy());
    assert!(u.get_mod_plan_text().contains("opt2.jar"));
    u.invoke_mod_plan_choice(u.get_mod_plan_token(), 2);
    wait_idle(&u);
    assert_eq!(item(&u, 6).state, "done");
    assert_eq!(requests.try_recv().unwrap(), "/confirmed");
    assert!(!game.join("versions/A/mods/opt1.jar").exists());
    assert_eq!(
        fs::read(game.join("versions/A/mods/opt2.jar")).unwrap(),
        b"new"
    );
    assert!(!u.get_queue_active() && !u.get_show_mod_plan());
    assert_eq!(u.get_queue_count(), 0);
}

#[test]
#[ignore = "G16 独立 Slint 事件循环，排队期间替换目录、旧文件和隔离配置"]
fn g16_revalidates_waiting_targets_and_retry() {
    let (u, game) = setup();
    let instance = game.join("versions/B");
    let dir = instance.join("resourcepacks");
    fs::create_dir_all(&dir).unwrap();
    let original = dir.join("old.zip");
    fs::write(&original, b"old").unwrap();
    let url = "http://127.0.0.1:0/must-not-start";

    optional(&u, "hold", url);
    wait_dialog(&u);
    u.set_sel_name("B".into());
    u.set_res_cat(3);
    open(&u, 0, "replace", 3, "B", true);
    u.set_res_detail("replace".into());
    *res_vers().lock().unwrap() = vec![
        row("old.zip", "old", b"old", "", true),
        row("new.zip", "new", b"new", url, false),
    ];
    u.invoke_res_dl_ver(1);
    assert!(u.get_show_res_replace());
    u.invoke_res_replace_confirm(u.get_res_replace_token());
    assert_eq!(item(&u, 1).state, "waiting");
    fs::rename(&original, dir.join("saved.zip")).unwrap();
    fs::write(&original, b"old").unwrap();
    u.invoke_mod_plan_choice(u.get_mod_plan_token(), 0);
    wait_idle(&u);
    let replaced = item(&u, 1);
    assert_eq!(replaced.state, "failed");
    assert!(replaced.message.contains("旧文件"));
    assert_eq!(fs::read(&original).unwrap(), b"old");
    assert_eq!(fs::read(dir.join("saved.zip")).unwrap(), b"old");
    assert!(!dir.join("new.zip").exists());
    assert!(fs::read_dir(&dir).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".glaze-")
    }));
    // Failed history released its handles; retry still re-verifies and never adopts
    // a same-name replacement of the target directory.
    let moved_dir = instance.join("resourcepacks.failed-moved");
    fs::rename(&dir, &moved_dir).unwrap();
    fs::create_dir(&dir).unwrap();
    u.invoke_queue_retry(replaced.task_id, replaced.attempt);
    wait_idle(&u);
    let retried = item(&u, 1);
    assert_eq!(retried.state, "failed");
    assert!(retried.message.contains("替换"));
    assert!(!dir.join("new.zip").exists());
    fs::remove_dir(&dir).unwrap();
    fs::rename(&moved_dir, &dir).unwrap();
    u.set_show_error(false);

    // Use a separate instance so the retained failed replacement has no open files in this tree.
    let instance = game.join("versions/C");
    let dir = instance.join("resourcepacks");
    fs::create_dir_all(&instance).unwrap();
    fs::write(instance.join("kept.txt"), b"old").unwrap();
    optional(&u, "hold2", url);
    wait_dialog(&u);
    select_resource(&u, "C", "identity", url);
    let old_dir = game.join("versions/C.saved");
    fs::rename(&instance, &old_dir).unwrap();
    fs::create_dir(&instance).unwrap();
    u.invoke_mod_plan_choice(u.get_mod_plan_token(), 0);
    wait_idle(&u);
    let lost = item(&u, 3);
    assert_eq!(lost.state, "failed");
    assert!(lost.message.contains("替换"));
    u.invoke_queue_retry(lost.task_id, lost.attempt);
    assert_eq!(item(&u, 3).attempt, lost.attempt + 1);
    assert_eq!(item(&u, 3).state, "failed");
    assert!(!dir.exists());
    assert_eq!(fs::read(old_dir.join("kept.txt")).unwrap(), b"old");
    u.set_show_error(false);

    for change in ["isolation", "root", "roundtrip", "registration", "missing"] {
        let index = u.get_queue_items().row_count();
        optional(&u, "waiting", url);
        wait_dialog(&u);
        select_resource(&u, "C", change, url);
        assert_eq!(item(&u, index + 1).state, "waiting");
        let mut cfg = settings::Settings::load();
        let original_id = cfg.active_root.clone();
        let other = game.join("other");
        match change {
            "isolation" => cfg.version_isolation = false,
            "root" => paths::set_game_root(&other.to_string_lossy()),
            "roundtrip" => {
                paths::set_game_root(&other.to_string_lossy());
                paths::set_game_root("");
            }
            "registration" => {
                cfg.active_root = "other".into();
                cfg.game_roots[0].id = "other".into();
            }
            _ => fs::rename(&instance, game.join("versions/C.missing")).unwrap(),
        }
        cfg.save().unwrap();
        u.invoke_mod_plan_choice(u.get_mod_plan_token(), 0);
        wait_idle(&u);
        assert_eq!(item(&u, index + 1).state, "failed");
        assert!(!dir.exists() && !other.exists() && !game.join("resourcepacks").exists());
        assert!(!u.get_queue_active() && !u.get_show_mod_plan());
        paths::set_game_root("");
        cfg.version_isolation = true;
        cfg.game_roots[0].id.clone_from(&original_id);
        cfg.active_root = original_id;
        cfg.save().unwrap();
        u.set_show_error(false);
    }
    assert!(!instance.exists());
}

#[test]
fn g16_fifo_cancelling_retains_owner_and_retry_goes_last() {
    let mut queue = ["one", "two", "three"]
        .into_iter()
        .map(|name| {
            let session = Session {
                generation: 1,
                src: 0,
                project: name.into(),
                cat: 3,
                root: "fixture".into(),
                version: "A".into(),
                isolation: true,
                dir: "fixture/versions/A/resourcepacks".into(),
            };
            Entry::new(session, name.into(), false).unwrap()
        })
        .collect::<Vec<_>>();
    let first = next_waiting(&mut queue).unwrap();
    assert_eq!(first.row.name, "one");
    let key = first.key();
    let frozen = first.frozen.clone();
    let owner = Arc::new(AtomicBool::new(false));
    first.owner = Some(owner.clone());
    first.row.state = "running".into();
    queue[1].cancel_waiting();
    assert_eq!(queue.iter().filter(|e| e.live()).count(), 2);
    assert!(!owner.load(Ordering::Relaxed));
    queue[0].row.state = "cancelling".into();
    assert!(next_waiting(&mut queue).is_none());
    assert!(take_retry(&mut queue, key).is_none());
    queue[0].row.state = "failed".into();
    queue[0].owner = None;
    let retry = take_retry(&mut queue, key).unwrap();
    assert_eq!(retry.key(), (key.0, key.1 + 1));
    assert!(Arc::ptr_eq(&frozen, &retry.frozen));
    queue.push(retry);
    assert!(take_retry(&mut queue, key).is_none());
    assert_eq!(next_waiting(&mut queue).unwrap().row.name, "three");
}
