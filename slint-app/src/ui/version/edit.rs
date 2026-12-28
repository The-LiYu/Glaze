//! 版本设置页 - edit

use crate::prelude::*;
use super::missing::BusyReason;

struct DeleteUiState {
    plan_gen: u64,
    plan: Option<mc::install::DeletePlan>,
    active_op_gen: Option<u64>,
    skip_next_show_prepare: bool,
}

impl DeleteUiState {
    const fn new() -> Self {
        Self {
            plan_gen: 0,
            plan: None,
            active_op_gen: None,
            skip_next_show_prepare: false,
        }
    }
}

thread_local! {
    static DELETE_STATE: RefCell<DeleteUiState> = const { RefCell::new(DeleteUiState::new()) };
    static EDIT_APP_STATE: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

fn selected_version(st: &Rc<RefCell<AppState>>) -> Option<String> {
    let s = st.borrow();
    s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
}

fn selected_version_from_tls() -> Option<String> {
    EDIT_APP_STATE.with_borrow(|weak| {
        let rc = weak.as_ref()?.upgrade()?;
        let s = rc.borrow();
        s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
    })
}

fn clear_app_sel() {
    EDIT_APP_STATE.with_borrow(|weak| {
        if let Some(rc) = weak.as_ref().and_then(std::rc::Weak::upgrade) {
            rc.borrow_mut().sel = None;
        }
    });
}

fn reset_delete_dialog_ui(u: &AppWindow) {
    u.set_del_saves(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_del_backup_saves(true);
    u.set_del_target(SharedString::default());
    u.set_del_ready(false);
    u.set_del_error(SharedString::default());
}

fn cancel_pending_plan(u: &AppWindow) {
    DELETE_STATE.with_borrow_mut(|ds| {
        ds.plan_gen = ds.plan_gen.wrapping_add(1);
        ds.plan = None;
        ds.skip_next_show_prepare = false;
    });
    reset_delete_dialog_ui(u);
}

fn delete_is_busy(u: &AppWindow) -> bool {
    u.get_del_busy() || DELETE_STATE.with_borrow(|ds| ds.active_op_gen.is_some())
}

fn target_game_state(u: &AppWindow, game_root: &Path, id: &str) -> Option<&'static str> {
    if u.get_launching() {
        let game_ver = u.get_game_ver();
        let sel_name = u.get_sel_name();
        if game_ver.as_str() == id || sel_name.as_str() == id || game_ver.is_empty() {
            return Some("正在启动");
        }
    }
    match mc::launch::game_info() {
        Some(info) => {
            if info.version == id {
                let same_root = match mc::launch::last_game_dir() {
                    Some(dir) => dir == game_root || dir == game_root.join("versions").join(id),
                    None => true,
                };
                if same_root {
                    return Some("正在运行");
                }
            }
        }
        None => {
            if u.get_game_running() && u.get_game_ver().as_str() == id {
                return Some("正在运行");
            }
        }
    }
    None
}

fn busy_delete_msg(name: &str, reason: BusyReason) -> String {
    match reason {
        BusyReason::Missing => {
            format!("「{name}」正在补全或检测缺失文件，请等待完成或取消后再删除")
        }
        BusyReason::Delete => format!("「{name}」正在删除，请稍候"),
    }
}

struct DeleteWorkerGuard {
    weak: slint::Weak<AppWindow>,
    game_root: PathBuf,
    id: String,
    op_gen: u64,
    disarmed: bool,
}

impl DeleteWorkerGuard {
    fn new(
        weak: slint::Weak<AppWindow>,
        game_root: PathBuf,
        id: String,
        op_gen: u64,
    ) -> Self {
        Self {
            weak,
            game_root,
            id,
            op_gen,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for DeleteWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let weak = self.weak.clone();
        let game_root = self.game_root.clone();
        let id = self.id.clone();
        let op_gen = self.op_gen;
        let _ = slint::invoke_from_event_loop(move || {
            let u = weak.upgrade();
            super::missing::end_delete(u.as_ref(), &game_root, &id, op_gen);
            DELETE_STATE.with_borrow_mut(|ds| {
                if ds.active_op_gen == Some(op_gen) {
                    ds.active_op_gen = None;
                }
            });
            if let Some(u) = u {
                u.set_del_busy(false);
                reset_delete_dialog_ui(&u);
                u.set_show_del(false);
            }
        });
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    EDIT_APP_STATE.set(Some(Rc::downgrade(&state)));
    // 版本管理：重命名 / 改备注（同一个输入弹窗，按 edit-note 分流）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_edit_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            let note = u.get_edit_note();
            let val = u.get_edit_value().trim().to_string();
            let cur = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = cur else {
                u.set_show_edit(false);
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            if !note {
                if val == name {
                    u.set_show_edit(false);
                    return;
                }
                let game_root = paths::game_dir();
                if let Some(msg) = super::cloning::busy_conflict_for_instance(&u, &game_root, &name)
                    .or_else(|| super::cloning::busy_conflict_for_instance(&u, &game_root, &val))
                    .or_else(|| super::saves::busy_message_if_busy(&u))
                    .or_else(|| super::upgrade::busy_message_if_busy(&u))
                    .or_else(|| super::health::busy_message_if_busy(&u))
                    .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
                {
                    u.set_show_edit(false);
                    u.set_toast_text(SharedString::from(msg));
                    u.set_show_toast(true);
                    return;
                }
                if let Some(msg) = crate::ui::mods::busy_conflict_for_instance(&u, &game_root, &name)
                    .or_else(|| crate::ui::mods::busy_conflict_for_instance(&u, &game_root, &val))
                {
                    u.set_show_edit(false);
                    u.set_toast_text(SharedString::from(msg));
                    u.set_show_toast(true);
                    return;
                }
                if let Some(reason) = super::missing::busy_reason(&game_root, &name)
                    .or_else(|| super::missing::busy_reason(&game_root, &val))
                {
                    u.set_show_edit(false);
                    let msg = match reason {
                        BusyReason::Delete => format!("「{name}」正在删除，无法重命名"),
                        BusyReason::Missing => format!(
                            "「{name}」正在补全或检测缺失文件，请等待完成或取消后再重命名"
                        ),
                    };
                    u.set_toast_text(SharedString::from(msg));
                    u.set_show_toast(true);
                    return;
                }
                if let Err(e) = mc::install::validate_name(&val) {
                    u.set_toast_text(SharedString::from(e));
                    u.set_show_toast(true);
                    return;
                }
                if paths::versions_dir().join(&val).exists() {
                    u.set_toast_text(SharedString::from("同名版本已存在"));
                    u.set_show_toast(true);
                    return;
                }
                match mc::install::rename_version(&name, &val) {
                    Ok(_) => {
                        // last_version 跟着改，免得下次启动指向旧名
                        let mut cfg = settings::Settings::load();
                        if cfg.last_version == name {
                            cfg.last_version = val.clone();
                            let _ = cfg.save();
                        }
                        u.set_show_edit(false);
                        u.invoke_rescan();
                        u.invoke_select_version(SharedString::from(val.as_str()));
                        u.set_toast_text(SharedString::from(format!("已重命名为 {val}")));
                        push_log(&u, &format!("[Glaze] 版本 {name} 重命名为 {val}"));
                        u.set_show_toast(true);
                    }
                    Err(e) => {
                        show_error_brief(&u, format!("重命名失败：{e}"));
                    }
                }
            } else {
                if let Some(msg) =
                    super::cloning::busy_conflict_for_instance(&u, &paths::game_dir(), &name)
                        .or_else(|| super::saves::busy_message_if_busy(&u))
                        .or_else(|| super::upgrade::busy_message_if_busy(&u))
                        .or_else(|| super::health::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
                {
                    u.set_show_edit(false);
                    u.set_toast_text(SharedString::from(msg));
                    u.set_show_toast(true);
                    return;
                }
                if super::missing::busy_reason(&paths::game_dir(), &name)
                    == Some(BusyReason::Delete)
                {
                    u.set_show_edit(false);
                    u.set_toast_text(SharedString::from(format!("「{name}」正在删除，无法保存备注")));
                    u.set_show_toast(true);
                    return;
                }
                match mc::install::set_note(&name, &val) {
                    Ok(_) => {
                        u.set_show_edit(false);
                        u.set_sel_note(SharedString::from(val.as_str()));
                        u.invoke_rescan();
                        u.invoke_select_version(SharedString::from(name.as_str()));
                        u.set_toast_text(SharedString::from("备注已保存"));
                        u.set_show_toast(true);
                    }
                    Err(e) => {
                        show_error_brief(&u, format!("保存备注失败：{e}"));
                    }
                }
            }
        });
    }
    // 游戏目录：重命名（自己一套状态，不跟版本重命名共用 edit-*）
    {
        let u = ui.as_weak();
        ui.on_confirm_root_edit(move || {
            let Some(u) = u.upgrade() else { return };
            let id = u.get_root_edit_id().to_string();
            let val = u.get_root_edit_value().trim().to_string();
            let mut cfg = settings::Settings::load();
            if val.is_empty() {
                u.set_toast_text(SharedString::from("名字不能为空"));
                u.set_show_toast(true);
                return;
            }
            let Some(root) = cfg.game_roots.iter_mut().find(|r| r.id == id) else {
                u.set_show_root_edit(false);
                u.set_toast_text(SharedString::from("目录已经不存在了"));
                u.set_show_toast(true);
                return;
            };
            root.name = val.clone();
            match cfg.save() {
                Ok(_) => {
                    u.set_show_root_edit(false);
                    u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
                    let gr = paths::game_dir();
                    u.set_root_name(SharedString::from(root_name_of(&cfg, &gr)));
                    u.set_toast_text(SharedString::from(format!("目录已改名为 {val}")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 版本管理：打开删除弹窗前后台扫描存档并固定删除计划
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_prepare_delete(move || {
            let Some(u) = u.upgrade() else { return };
            let skip = DELETE_STATE.with_borrow_mut(|ds| {
                let s = ds.skip_next_show_prepare && u.get_show_del();
                ds.skip_next_show_prepare = false;
                s
            });
            if skip || delete_is_busy(&u) {
                return;
            }
            let Some(name) = selected_version(&st) else {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            let game_root = paths::game_dir();
            if let Some(msg) = super::cloning::busy_conflict_for_instance(&u, &game_root, &name)
                .or_else(|| super::saves::busy_message_if_busy(&u))
                .or_else(|| super::upgrade::busy_message_if_busy(&u))
                .or_else(|| super::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(msg) = crate::ui::mods::busy_conflict_for_instance(&u, &game_root, &name) {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(reason) = super::missing::busy_reason(&game_root, &name) {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(busy_delete_msg(&name, reason)));
                u.set_show_toast(true);
                return;
            }
            if let Some(stage) = target_game_state(&u, &game_root, &name) {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(format!(
                    "「{name}」{stage}，请先结束游戏后再删除"
                )));
                u.set_show_toast(true);
                return;
            }

            let plan_gen = DELETE_STATE.with_borrow_mut(|ds| {
                ds.plan_gen = ds.plan_gen.wrapping_add(1);
                ds.plan = None;
                if !u.get_show_del() {
                    ds.skip_next_show_prepare = true;
                }
                ds.plan_gen
            });
            u.set_del_target(SharedString::from(name.as_str()));
            u.set_del_saves(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            u.set_del_backup_saves(true);
            u.set_del_ready(false);
            u.set_del_busy(false);
            u.set_del_error(SharedString::default());
            if !u.get_show_del() {
                u.set_show_del(true);
            }

            let weak = u.as_weak();
            let game_root_bg = game_root.clone();
            let name_bg = name.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let res = mc::install::plan_delete_version(&game_root_bg, &name_bg);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    let still_valid = DELETE_STATE.with_borrow_mut(|ds| {
                        ds.skip_next_show_prepare = false;
                        ds.plan_gen == plan_gen && ds.active_op_gen.is_none()
                    }) && u.get_show_del()
                        && !u.get_del_busy();
                    if !still_valid {
                        return;
                    }
                    if paths::game_dir() != game_root_bg
                        || selected_version_from_tls().as_deref() != Some(name_bg.as_str())
                    {
                        DELETE_STATE.with_borrow_mut(|ds| {
                            if ds.plan_gen == plan_gen {
                                ds.plan = None;
                            }
                        });
                        u.set_del_ready(false);
                        u.set_del_saves(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
                        u.set_del_error(SharedString::from(
                            "当前选中的版本或游戏目录已变更，请关闭后重新打开",
                        ));
                        return;
                    }
                    match res {
                        Ok(plan) => {
                            if plan.game_root() != game_root_bg.as_path()
                                || plan.id() != name_bg.as_str()
                            {
                                u.set_del_ready(false);
                                u.set_del_error(SharedString::from("删除计划与目标实例不匹配"));
                                return;
                            }
                            let saves: Vec<SharedString> = plan
                                .saves()
                                .iter()
                                .map(|s| SharedString::from(s.as_str()))
                                .collect();
                            let target_id = plan.id().to_owned();
                            DELETE_STATE.with_borrow_mut(|ds| {
                                if ds.plan_gen == plan_gen {
                                    ds.plan = Some(plan);
                                }
                            });
                            u.set_del_target(SharedString::from(target_id.as_str()));
                            u.set_del_saves(ModelRc::new(VecModel::from(saves)));
                            u.set_del_error(SharedString::default());
                            u.set_del_ready(true);
                        }
                        Err(e) => {
                            DELETE_STATE.with_borrow_mut(|ds| {
                                if ds.plan_gen == plan_gen {
                                    ds.plan = None;
                                }
                            });
                            u.set_del_saves(ModelRc::new(VecModel::from(
                                Vec::<SharedString>::new(),
                            )));
                            u.set_del_ready(false);
                            u.set_del_error(SharedString::from(e.as_str()));
                            push_log(&u, &format!("[Glaze] 检查版本 {name_bg} 存档失败：{e}"));
                        }
                    }
                });
            });
            if let Err(e) = spawned {
                let msg = format!("无法启动存档检查：{e}");
                u.set_del_ready(false);
                u.set_del_error(SharedString::from(msg.as_str()));
                push_log(&u, &format!("[Glaze] {msg}"));
            }
        });
    }
    // 版本管理：取消删除确认并丢弃待执行计划（删除进行中禁止取消/关闭）
    {
        let u = ui.as_weak();
        ui.on_cancel_delete(move || {
            let Some(u) = u.upgrade() else { return };
            if delete_is_busy(&u) {
                if !u.get_show_del() {
                    u.set_show_del(true);
                }
                return;
            }
            cancel_pending_plan(&u);
            if u.get_show_del() {
                u.set_show_del(false);
            }
        });
    }
    // 版本管理：确认删除版本目录（按本次选择备份存档，后台执行，不占全局安装槽）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_delete_version(move || {
            let Some(u) = u.upgrade() else { return };
            if delete_is_busy(&u) {
                u.set_toast_text(SharedString::from("正在删除版本，请稍候"));
                u.set_show_toast(true);
                return;
            }
            let Some(name) = selected_version(&st) else {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            let game_root = paths::game_dir();
            if let Some(msg) = super::cloning::busy_conflict_for_instance(&u, &game_root, &name)
                .or_else(|| super::saves::busy_message_if_busy(&u))
                .or_else(|| super::upgrade::busy_message_if_busy(&u))
                .or_else(|| super::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(msg) = crate::ui::mods::busy_conflict_for_instance(&u, &game_root, &name) {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(reason) = super::missing::busy_reason(&game_root, &name) {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(busy_delete_msg(&name, reason)));
                u.set_show_toast(true);
                return;
            }
            if let Some(stage) = target_game_state(&u, &game_root, &name) {
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from(format!(
                    "「{name}」{stage}，请先结束游戏后再删除"
                )));
                u.set_show_toast(true);
                return;
            }
            if !u.get_del_ready() {
                u.set_toast_text(SharedString::from("删除计划尚未就绪，请等待检查完成或重新打开"));
                u.set_show_toast(true);
                return;
            }
            let Some(plan) = DELETE_STATE.with_borrow_mut(|ds| ds.plan.take()) else {
                u.set_del_ready(false);
                u.set_toast_text(SharedString::from("删除计划已失效，请重新打开删除确认"));
                u.set_show_toast(true);
                return;
            };
            if plan.game_root() != game_root.as_path()
                || plan.id() != name.as_str()
                || u.get_del_target().as_str() != name.as_str()
            {
                drop(plan);
                cancel_pending_plan(&u);
                u.set_show_del(false);
                u.set_toast_text(SharedString::from("当前选中的版本或游戏目录已变更，已取消删除"));
                u.set_show_toast(true);
                return;
            }
            let backup_saves = u.get_del_backup_saves();
            let skipped_backup = !backup_saves && !plan.saves().is_empty();
            let op_gen = match super::missing::try_begin_delete(&game_root, &name) {
                Ok(g) => g,
                Err(reason) => {
                    drop(plan);
                    cancel_pending_plan(&u);
                    u.set_show_del(false);
                    u.set_toast_text(SharedString::from(busy_delete_msg(&name, reason)));
                    u.set_show_toast(true);
                    return;
                }
            };

            DELETE_STATE.with_borrow_mut(|ds| {
                ds.plan_gen = ds.plan_gen.wrapping_add(1);
                ds.active_op_gen = Some(op_gen);
                ds.skip_next_show_prepare = false;
            });
            u.set_del_busy(true);
            u.set_del_ready(false);
            u.set_del_error(SharedString::default());

            let weak = u.as_weak();
            let game_root_bg = game_root.clone();
            let name_bg = name.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = DeleteWorkerGuard::new(
                    weak.clone(),
                    game_root_bg.clone(),
                    name_bg.clone(),
                    op_gen,
                );
                let res = if backup_saves {
                    mc::install::delete_version(plan)
                } else {
                    mc::install::delete_version_without_backup(plan)
                };
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    let u = weak.upgrade();
                    super::missing::end_delete(u.as_ref(), &game_root_bg, &name_bg, op_gen);
                    DELETE_STATE.with_borrow_mut(|ds| {
                        if ds.active_op_gen == Some(op_gen) {
                            ds.active_op_gen = None;
                        }
                    });
                    let Some(u) = u else { return };
                    u.set_del_busy(false);
                    reset_delete_dialog_ui(&u);
                    u.set_show_del(false);

                    let same_root = paths::game_dir() == game_root_bg;
                    let cur_sel = selected_version_from_tls();
                    let same_sel = same_root && cur_sel.as_deref() == Some(name_bg.as_str());

                    match res {
                        Ok(Some(backup_dir)) => {
                            let backup_str = backup_dir.to_string_lossy().to_string();
                            if same_sel {
                                clear_app_sel();
                                clear_sel(&u);
                            }
                            if same_root {
                                let keep_other = if same_sel { None } else { cur_sel };
                                u.invoke_rescan();
                                if let Some(other) = keep_other {
                                    u.invoke_select_version(SharedString::from(other.as_str()));
                                }
                            }
                            push_log(
                                &u,
                                &format!("[Glaze] 已备份存档到 {backup_str} 并删除版本 {name_bg}"),
                            );
                            u.set_toast_text(SharedString::from(format!(
                                "已删除 {name_bg}，存档已备份至 {backup_str}"
                            )));
                            u.set_show_toast(true);
                        }
                        Ok(None) => {
                            if same_sel {
                                clear_app_sel();
                                clear_sel(&u);
                            }
                            if same_root {
                                let keep_other = if same_sel { None } else { cur_sel };
                                u.invoke_rescan();
                                if let Some(other) = keep_other {
                                    u.invoke_select_version(SharedString::from(other.as_str()));
                                }
                            }
                            let msg = if skipped_backup {
                                format!("已删除 {name_bg}（未备份存档）")
                            } else {
                                format!("已删除 {name_bg}")
                            };
                            push_log(&u, &format!("[Glaze] {msg}"));
                            u.set_toast_text(SharedString::from(msg));
                            u.set_show_toast(true);
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] 删除版本 {name_bg} 失败：{e}"));
                            show_error_brief(&u, format!("删除失败：{e}"));
                        }
                    }
                });
            });
            if let Err(e) = spawned {
                super::missing::end_delete(Some(&u), &game_root, &name, op_gen);
                DELETE_STATE.with_borrow_mut(|ds| {
                    if ds.active_op_gen == Some(op_gen) {
                        ds.active_op_gen = None;
                    }
                });
                u.set_del_busy(false);
                reset_delete_dialog_ui(&u);
                u.set_show_del(false);
                show_error_brief(&u, format!("启动删除任务失败：{e}"));
            }
        });
    }
    // 安装原版版本
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_install_version(move |id| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = super::cloning::busy_message_if_busy(&u)
                .or_else(|| super::saves::busy_message_if_busy(&u))
                .or_else(|| super::upgrade::busy_message_if_busy(&u))
                .or_else(|| super::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在装另一个版本，等它完成"));
                u.set_show_toast(true);
                return;
            }
            let id = id.to_string();
            {
                let mut s = st.borrow_mut();
                s.dl_filter = u.get_dl_filter().to_string();
                s.dl_search = u.get_dl_search().to_lowercase();
                let filter = s.dl_filter.clone();
                let q = s.dl_search.clone();
                let items = dl_items(&s, &filter, &q);
                u.set_dl_items(ModelRc::new(VecModel::from(items)));
            }
            let (prog, emitter) = DownloadSlot::Install.start(&u, &id, "游戏安装", "准备中");
            push_log(&u, &format!("[Glaze] 开始安装 {id}"));

            let cfg = settings::Settings::load();
            let weak = u.as_weak();

            let fresh = !paths::versions_dir().join(&id).exists();
            let id2 = id.clone();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                DownloadSlot::Install.finish(&u);
                                show_error_brief(&u, format!("无法创建运行时：{e}"));
                            }
                        });
                        return;
                    }
                };
                let res = rt.block_on(mc::install::install(Some(&emitter), &cfg, &id, &id, &prog));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    DownloadSlot::Install.finish(&u);
                    match res {
                        Ok(_) => {
                            push_log(&u, &format!("[Glaze] {id} 安装完成"));
                            u.set_toast_text(SharedString::from(format!("{id} 安装完成")));
                        }
                        Err(e) => {
                            let cancelled = e.contains("取消");
                            // 取消后如果这个版本目录原本不存在，清掉半成品
                            if cancelled && fresh {
                                let _ = std::fs::remove_dir_all(paths::versions_dir().join(&id2));
                            }
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] {id} {}：{e}",
                                    if cancelled { "已取消安装" } else { "安装失败" }
                                ),
                            );
                            u.set_toast_text(SharedString::from(if cancelled {
                                "已取消安装".to_string()
                            } else {
                                format!("安装失败：{e}")
                            }));
                        }
                    }
                    u.set_show_toast(true);
                    u.invoke_rescan();
                });
            });
        });
    }
    // 导入整合包（.mrpack / .zip，含拖拽入口）
    {
        let u = ui.as_weak();
        ui.on_pick_pack(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = super::cloning::busy_message_if_busy(&u)
                .or_else(|| super::saves::busy_message_if_busy(&u))
                .or_else(|| super::upgrade::busy_message_if_busy(&u))
                .or_else(|| super::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，先等它完成"));
                u.set_show_toast(true);
                return;
            }
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let Some(path) = crate::ui::pack::pick_pack_file("选择整合包") else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = weak.upgrade() {
                        crate::ui::pack::start(&u, path);
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::modpack::missing::Target;
    use slint::Model;
    use std::time::Instant;

    fn reset_delete_test_state() {
        DELETE_STATE.with_borrow_mut(|ds| {
            ds.plan_gen = 0;
            ds.plan = None;
            ds.active_op_gen = None;
            ds.skip_next_show_prepare = false;
        });
        super::super::missing::reset_test_state();
        super::super::cloning::reset_test_state();
        super::super::saves::reset_test_state();
    }

    fn wait_until(
        ui: &AppWindow,
        predicate: impl Fn(&AppWindow) -> bool + 'static,
        timeout: Duration,
        message: &str,
    ) {
        let predicate = Rc::new(predicate);
        if predicate(ui) {
            return;
        }
        let deadline = Instant::now() + timeout;
        let timer = slint::Timer::default();
        let weak = ui.as_weak();
        let pred_timer = Rc::clone(&predicate);
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(25), move || {
            if weak.upgrade().is_none_or(|u| pred_timer(&u)) || Instant::now() >= deadline {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(predicate(ui), "{message}");
    }

    fn create_test_instance(game_root: &Path, id: &str, saves: &[(&str, &[u8])]) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(&vdir).unwrap();
        std::fs::write(
            vdir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","type":"release","mainClass":"net.minecraft.client.main.Main","libraries":[]}}"#
            ),
        )
        .unwrap();
        std::fs::write(vdir.join(format!("{id}.jar")), b"PKclient").unwrap();
        for (world, data) in saves {
            let wdir = vdir.join("saves").join(world);
            std::fs::create_dir_all(&wdir).unwrap();
            std::fs::write(wdir.join("level.dat"), data).unwrap();
        }
    }

    fn del_save_list(ui: &AppWindow) -> Vec<String> {
        let model = ui.get_del_saves();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i).map(|s| s.to_string()))
            .collect()
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证删除存档保护"]
    fn delete_saves_callbacks() {
        reset_delete_test_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-delete-saves-{}", uuid::Uuid::new_v4()));
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        paths::set_game_root(&game_root_a.to_string_lossy());
        paths::ensure_dirs().unwrap();

        // 共享存档目录（位于 game_root_a/saves，删除无独立存档实例时必须完好）
        let shared_world = game_root_a.join("saves").join("SharedWorld");
        std::fs::create_dir_all(&shared_world).unwrap();
        std::fs::write(shared_world.join("level.dat"), b"shared-world-bytes").unwrap();

        create_test_instance(
            &game_root_a,
            "InstWithSaves",
            &[("WorldAlpha", b"alpha-world"), ("WorldBeta", b"beta-world")],
        );
        create_test_instance(&game_root_a, "InstNoSaves", &[]);
        create_test_instance(&game_root_a, "InstSkipBackup", &[("SkipWorld", b"skip-world")]);
        create_test_instance(&game_root_a, "InstCancel", &[("CancelWorld", b"cancel-world")]);
        create_test_instance(&game_root_a, "InstBusy", &[("BusyWorld", b"busy-world")]);
        create_test_instance(&game_root_a, "InstKeep", &[]);
        create_test_instance(&game_root_a, "InstSwitchA", &[("SwitchWorld", b"switch-a")]);
        create_test_instance(&game_root_a, "InstSwitchB", &[]);
        create_test_instance(&game_root_a, "InstSame", &[("SameRootA", b"same-a")]);
        create_test_instance(&game_root_b, "InstSame", &[("SameRootB", b"same-b")]);
        create_test_instance(&game_root_a, "InstRunning", &[("RunWorld", b"run-world")]);
        create_test_instance(&game_root_a, "InstFail", &[("OrigWorld", b"orig-world")]);

        let ui = AppWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState {
            root: root.clone(),
            versions: Vec::new(),
            manifest: Vec::new(),
            accounts: Vec::new(),
            sel: None,
            dl_filter: String::new(),
            dl_search: String::new(),
            ip_edited: false,
            res_cat: 0,
            res_q: String::new(),
            res_all_mc: false,
            res_loader: "auto".into(),
            res_sort: 0,
            res_src: 0,
            res_page: 1,
        }));

        {
            let weak = ui.as_weak();
            let st = state.clone();
            ui.on_rescan(move || {
                if let Some(u) = weak.upgrade() {
                    let mut s = st.borrow_mut();
                    rescan_into(&u, &mut s);
                }
            });
        }
        {
            let weak = ui.as_weak();
            let st = state.clone();
            ui.on_select_version(move |name| {
                let Some(u) = weak.upgrade() else { return };
                {
                    let mut s = st.borrow_mut();
                    s.sel = s.versions.iter().position(|v| v.name == name.as_str());
                    let items = version_items(&s.versions, s.sel);
                    u.set_versions(ModelRc::new(VecModel::from(items)));
                }
                fill_sel(&u, &st.borrow());
            });
        }
        super::super::missing::bind(&ui, state.clone());
        bind(&ui, state.clone());
        crate::ui::downloads::bind(&ui);
        crate::ui::shell::bind(&ui, state.clone());

        ui.invoke_rescan();

        // 1. 有存档：通过 show-del 打开自动触发 prepare-delete，展示清单并备份后删除
        ui.invoke_select_version("InstWithSaves".into());
        ui.set_show_del(true);
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "有存档实例 prepare-delete 超时",
        );
        assert_eq!(ui.get_del_target().as_str(), "InstWithSaves");
        assert!(ui.get_del_backup_saves(), "每次打开默认备份");
        let saves = del_save_list(&ui);
        assert_eq!(saves.len(), 2);
        assert!(saves.iter().any(|s| s == "WorldAlpha"));
        assert!(saves.iter().any(|s| s == "WorldBeta"));

        ui.invoke_delete_version();
        wait_until(
            &ui,
            |u| !u.get_del_busy(),
            Duration::from_secs(20),
            "有存档实例备份并删除超时",
        );
        assert!(!ui.get_show_del());
        assert!(!ui.get_del_ready());
        assert!(!game_root_a.join("versions").join("InstWithSaves").exists());
        assert!(!super::super::missing::instance_busy(&game_root_a, "InstWithSaves"));
        assert!(install_slot().lock().unwrap().is_none());
        let toast = ui.get_toast_text().to_string();
        let backup_str = toast
            .split_once("存档已备份至 ")
            .map(|(_, path)| path)
            .expect("成功删除含存档实例后应在 Toast 中提示备份路径");
        let backup_dir = Path::new(backup_str);
        assert_eq!(
            std::fs::read(backup_dir.join("saves").join("WorldAlpha").join("level.dat")).unwrap(),
            b"alpha-world"
        );
        assert_eq!(
            std::fs::read(backup_dir.join("saves").join("WorldBeta").join("level.dat")).unwrap(),
            b"beta-world"
        );

        // 1b. 用户主动关闭备份开关：直接删除自己的实例，既有备份和共享存档保持完好。
        let backups = game_root_a.join("backups/Glaze");
        let before = std::fs::read_dir(&backups).unwrap().count();
        ui.invoke_select_version("InstSkipBackup".into());
        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "关闭备份测试 prepare-delete 超时",
        );
        assert!(ui.get_del_backup_saves());
        ui.set_del_backup_saves(false);
        ui.invoke_delete_version();
        wait_until(
            &ui,
            |u| !u.get_del_busy(),
            Duration::from_secs(20),
            "不备份直接删除超时",
        );
        assert!(!game_root_a.join("versions/InstSkipBackup").exists());
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), before);
        assert!(ui.get_toast_text().contains("未备份存档"));
        assert_eq!(std::fs::read(shared_world.join("level.dat")).unwrap(), b"shared-world-bytes");
        assert!(ui.get_del_backup_saves(), "不记住危险的关闭状态");

        // 2. 无存档：仅删除实例，无备份提示，且共享存档保持完好
        ui.invoke_select_version("InstNoSaves".into());
        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "无存档实例 prepare-delete 超时",
        );
        assert_eq!(ui.get_del_target().as_str(), "InstNoSaves");
        assert!(del_save_list(&ui).is_empty());

        ui.invoke_delete_version();
        wait_until(
            &ui,
            |u| !u.get_del_busy(),
            Duration::from_secs(20),
            "无存档实例删除超时",
        );
        assert!(!ui.get_show_del());
        assert!(!game_root_a.join("versions").join("InstNoSaves").exists());
        assert!(ui.get_toast_text().contains("已删除 InstNoSaves"));
        assert!(!ui.get_toast_text().contains("备份"));
        assert_eq!(
            std::fs::read(shared_world.join("level.dat")).unwrap(),
            b"shared-world-bytes"
        );

        // 3. 扫描中守卫 + 取消丢弃 plan（取消后再次触发 delete-version 不得删除）
        ui.invoke_select_version("InstCancel".into());
        ui.invoke_prepare_delete();
        assert!(!ui.get_del_ready(), "后台扫描完成前 del-ready 必须为 false");
        ui.invoke_delete_version();
        assert!(!ui.get_del_busy(), "扫描未完成时不得进入删除");
        assert!(!super::super::missing::instance_busy(&game_root_a, "InstCancel"));

        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "InstCancel prepare-delete 超时",
        );
        assert_eq!(del_save_list(&ui), ["CancelWorld"]);

        ui.invoke_cancel_delete();
        assert!(!ui.get_show_del());
        assert!(!ui.get_del_ready());
        assert!(del_save_list(&ui).is_empty());
        assert!(ui.get_del_target().is_empty());
        assert!(DELETE_STATE.with_borrow(|ds| ds.plan.is_none()));
        ui.invoke_delete_version();
        assert!(!ui.get_del_busy());
        assert!(game_root_a.join("versions").join("InstCancel").is_dir());
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("versions")
                    .join("InstCancel")
                    .join("saves")
                    .join("CancelWorld")
                    .join("level.dat")
            )
            .unwrap(),
            b"cancel-world"
        );

        // 4. 重复确认、忙时禁关、反向互斥（重命名/重检/重试）、不占全局安装槽、迟到结果不清其他选择及释放
        ui.invoke_select_version("InstBusy".into());
        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "InstBusy prepare-delete 超时",
        );

        ui.invoke_delete_version();
        assert!(ui.get_del_busy());
        assert!(ui.get_show_del());
        assert!(super::super::missing::instance_busy(&game_root_a, "InstBusy"));
        assert!(!super::super::missing::instance_busy(&game_root_b, "InstBusy"));
        assert!(install_slot().lock().unwrap().is_none(), "删除不得占用全局安装槽");

        // 重复确认与关闭取消在忙时均被阻止
        ui.invoke_delete_version();
        assert!(ui.get_del_busy());
        assert!(ui.get_show_del());
        ui.invoke_cancel_delete();
        assert!(ui.get_del_busy());
        assert!(ui.get_show_del());

        // 反向互斥：删除期间阻止启动游戏（真实 launch 回调不置 launching、不启动后台线程）
        ui.set_log_text(SharedString::from("steady-log"));
        ui.set_launching(false);
        ui.invoke_launch();
        assert!(!ui.get_launching(), "删除进行中不得进入启动状态或启动线程");
        assert!(!ui.get_game_running());
        assert_eq!(ui.get_log_text().as_str(), "steady-log");
        assert!(ui.get_toast_text().contains("删除"));

        // 忙时禁止自绘关闭按钮和系统 Alt+F4 终止备份/删除
        ui.set_toast_text(SharedString::default());
        ui.set_show_toast(false);
        ui.invoke_quit();
        assert!(ui.get_del_busy());
        assert!(ui.get_show_del());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("关闭启动器"));

        ui.set_toast_text(SharedString::default());
        ui.set_show_toast(false);
        assert!(matches!(
            crate::window_state::handle_close_request(&ui),
            slint::CloseRequestResponse::KeepWindowShown
        ));
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("关闭启动器"));

        // 反向互斥：删除期间阻止重命名
        ui.set_edit_note(false);
        ui.set_edit_value("InstBusyRenamed".into());
        ui.set_show_edit(true);
        ui.invoke_edit_confirm();
        assert!(!ui.get_show_edit());
        assert!(ui.get_toast_text().contains("正在删除"));
        assert!(!game_root_a.join("versions").join("InstBusyRenamed").exists());

        // 反向互斥：删除期间阻止缺失文件重检与重试
        super::super::missing::open_target(
            &ui,
            Target {
                game_root: game_root_a.clone(),
                name: "InstBusy".into(),
                isolated: true,
            },
        );
        assert!(ui.get_pack_missing_busy());
        assert!(!ui.get_pack_missing_can_cancel());
        ui.invoke_recheck_pack_missing();
        assert!(ui.get_toast_text().contains("正在删除"));
        ui.invoke_retry_pack_missing();
        assert!(ui.get_toast_text().contains("正在删除"));
        assert!(!ui.get_install_busy());

        // 在后台删除结果回传前切换到其他实例：迟到结果不得清空新选择
        ui.invoke_select_version("InstKeep".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstKeep");

        wait_until(
            &ui,
            |u| !u.get_del_busy(),
            Duration::from_secs(20),
            "InstBusy 删除完成超时",
        );
        assert!(!ui.get_show_del());
        assert!(!super::super::missing::instance_busy(&game_root_a, "InstBusy"));
        assert!(!ui.get_pack_missing_busy());
        assert!(!game_root_a.join("versions").join("InstBusy").exists());
        assert_eq!(
            ui.get_sel_name().as_str(),
            "InstKeep",
            "迟到的删除结果不得清空当前选中的其他版本"
        );
        ui.set_show_pack_missing(false);

        // 单独验证同目标 OpKind::Delete 占用（即使 del-busy=false）同样阻止反向启动，且非忙时恢复正常关闭语义
        let held_gen = super::super::missing::try_begin_delete(&game_root_a, "InstKeep").unwrap();
        ui.set_log_text(SharedString::from("steady-log-2"));
        ui.set_launching(false);
        ui.invoke_launch();
        assert!(!ui.get_launching(), "同目标存在 Delete 占用时不得启动游戏线程");
        assert_eq!(ui.get_log_text().as_str(), "steady-log-2");
        assert!(ui.get_toast_text().contains("删除"));
        super::super::missing::end_delete(Some(&ui), &game_root_a, "InstKeep", held_gen);
        assert!(!super::super::missing::instance_busy(&game_root_a, "InstKeep"));

        assert!(matches!(
            crate::window_state::handle_close_request(&ui),
            slint::CloseRequestResponse::HideWindow
        ));

        // 5. 切换选择后确认：必须校验失败且不删任一实例
        ui.invoke_select_version("InstSwitchA".into());
        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "InstSwitchA prepare-delete 超时",
        );
        ui.invoke_select_version("InstSwitchB".into());
        ui.invoke_delete_version();
        assert!(!ui.get_del_busy());
        assert!(!ui.get_show_del());
        assert!(ui.get_toast_text().contains("已变更"));
        assert!(game_root_a.join("versions").join("InstSwitchA").is_dir());
        assert!(game_root_a.join("versions").join("InstSwitchB").is_dir());

        // 6. 切换游戏根后确认（两根下存在同名实例 InstSame）：必须校验根不匹配并拒绝删除
        ui.invoke_select_version("InstSame".into());
        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "InstSame prepare-delete 超时",
        );
        paths::set_game_root(&game_root_b.to_string_lossy());
        ui.invoke_delete_version();
        assert!(!ui.get_del_busy());
        assert!(!ui.get_show_del());
        assert!(ui.get_toast_text().contains("已变更"));
        assert!(game_root_a.join("versions").join("InstSame").is_dir());
        assert!(game_root_b.join("versions").join("InstSame").is_dir());
        paths::set_game_root(&game_root_a.to_string_lossy());

        // 7. 拒绝正在运行与正在启动的目标
        ui.invoke_select_version("InstRunning".into());
        ui.set_game_running(true);
        ui.set_game_ver("InstRunning".into());
        ui.invoke_prepare_delete();
        assert!(!ui.get_show_del());
        assert!(ui.get_toast_text().contains("正在运行"));
        assert!(game_root_a.join("versions").join("InstRunning").is_dir());
        ui.set_game_running(false);
        ui.set_game_ver(SharedString::default());

        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "InstRunning prepare-delete 超时",
        );
        ui.set_launching(true);
        ui.invoke_delete_version();
        assert!(!ui.get_del_busy());
        assert!(!ui.get_show_del());
        assert!(ui.get_toast_text().contains("正在启动"));
        assert!(game_root_a.join("versions").join("InstRunning").is_dir());
        assert!(!super::super::missing::instance_busy(&game_root_a, "InstRunning"));
        ui.set_launching(false);

        // 8. 删除/备份失败：原实例与存档不被删除、保留当前选择、释放占用后可恢复重命名
        ui.invoke_select_version("InstFail".into());
        ui.invoke_prepare_delete();
        wait_until(
            &ui,
            |u| u.get_del_ready(),
            Duration::from_secs(15),
            "InstFail prepare-delete 超时",
        );
        assert_eq!(del_save_list(&ui), ["OrigWorld"]);
        // 生成 plan 后修改存档快照，触发 delete_version 校验失败
        let added_world = game_root_a
            .join("versions")
            .join("InstFail")
            .join("saves")
            .join("AddedAfterPlan");
        std::fs::create_dir_all(&added_world).unwrap();
        std::fs::write(added_world.join("level.dat"), b"new-world").unwrap();

        ui.set_show_error(false);
        ui.invoke_delete_version();
        wait_until(
            &ui,
            |u| !u.get_del_busy(),
            Duration::from_secs(20),
            "InstFail 失败返回超时",
        );
        assert!(!ui.get_show_del());
        assert!(ui.get_show_error(), "删除失败时应弹出错误提示");
        assert!(game_root_a.join("versions").join("InstFail").is_dir());
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("versions")
                    .join("InstFail")
                    .join("saves")
                    .join("OrigWorld")
                    .join("level.dat")
            )
            .unwrap(),
            b"orig-world"
        );
        assert_eq!(
            std::fs::read(added_world.join("level.dat")).unwrap(),
            b"new-world"
        );
        assert_eq!(
            ui.get_sel_name().as_str(),
            "InstFail",
            "删除失败时应保留当前选择"
        );
        assert!(state.borrow().sel.is_some());
        assert!(
            !super::super::missing::instance_busy(&game_root_a, "InstFail"),
            "删除失败后必须按原代次释放目标占用"
        );

        // 验证释放后重命名恢复可用
        ui.set_edit_note(false);
        ui.set_edit_value("InstFailRenamed".into());
        ui.set_show_edit(true);
        ui.invoke_edit_confirm();
        assert!(!ui.get_show_edit());
        assert!(game_root_a.join("versions").join("InstFailRenamed").is_dir());

        reset_delete_test_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
