//! 资源下载页

use crate::prelude::*;
mod search;
mod detail;
mod download;
mod mod_install;

pub(crate) use detail::open_mod;

pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    search::bind(ui, state.clone());
    detail::bind(ui, state.clone());
    download::bind(ui, state);
}

pub(crate) fn busy_message(u: &AppWindow) -> Option<String> {
    (u.get_queue_count() > 0).then(|| "资源下载队列未结束，请等待完成或取消后再操作".into())
}

/// Block changes to the active resource context and pack export for both a
/// queued resource task and the legacy single-resource-slot operations.
pub(crate) fn context_busy(u: &AppWindow) -> bool {
    u.get_res_dl_busy()
        || res_slot().lock().unwrap_or_else(|e| e.into_inner()).is_some()
}


#[cfg(test)]
mod context_tests {
    use super::*;

    #[test]
    #[ignore = "G16 实际 Slint 回调：资源队列与目录配置、整合包导出互斥"]
    fn g16_context_guard_callbacks() {
        let root = crate::util::temp_test_dir("g16-context-guards");
        std::env::set_var("GLAZE_ROOT", &root);
        assert_eq!(paths::init(), root);
        let a = root.join("game-a");
        let b = root.join("game-b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mut cfg = settings::Settings::load();
        cfg.game_roots = vec![
            settings::GameRoot { id: "a".into(), name: "A".into(), path: a.to_string_lossy().into_owned() },
            settings::GameRoot { id: "b".into(), name: "B".into(), path: b.to_string_lossy().into_owned() },
        ];
        cfg.active_root = "a".into();
        cfg.version_isolation = false;
        cfg.save().unwrap();
        paths::set_game_root(a.to_str().unwrap());
        let u = AppWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState {
            root: a,
            versions: vec![],
            manifest: vec![],
            accounts: vec![],
            sel: None,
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
        crate::ui::home::bind(&u, state.clone());
        crate::ui::settings::bind(&u, state.clone());
        crate::ui::version::bind(&u, state);
        u.set_queue_count(1);
        assert!(context_busy(&u));

        // Actual callbacks stop before configuration changes or native dialogs.
        u.invoke_switch_root("b".into());
        assert_eq!(settings::Settings::load().active_root, "a");
        assert!(u.get_toast_text().contains("资源下载"));
        u.invoke_remove_root("b".into());
        assert_eq!(settings::Settings::load().game_roots.len(), 2);
        assert!(u.get_toast_text().contains("资源下载"));
        u.set_cfg_isolation(true);
        u.invoke_cfg_changed();
        assert!(!settings::Settings::load().version_isolation);
        assert!(!u.get_cfg_isolation());
        u.invoke_open_export();
        assert!(!u.get_exp_open());
        assert!(u.get_toast_text().contains("资源下载"));
        u.invoke_exp_start();
        assert!(!u.get_exp_busy());
        assert!(u.get_toast_text().contains("资源下载"));

        u.set_queue_count(0);
        assert!(!context_busy(&u));
        let (progress, _) = crate::ui::downloads::DownloadSlot::Resource.start(&u, "legacy", "测试", "测试");
        assert!(context_busy(&u));
        u.invoke_switch_root("b".into());
        assert_eq!(settings::Settings::load().active_root, "a");
        assert!(crate::ui::downloads::DownloadSlot::Resource.finish_if_owner(&u, &progress.cancel));
        assert!(!context_busy(&u));
    }
}
