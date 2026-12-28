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
    static SHORTCUT_BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct ShortcutBusyGuard;

impl ShortcutBusyGuard {
    fn try_acquire() -> Option<Self> {
        SHORTCUT_BUSY.with(|flag| {
            if flag.get() {
                None
            } else {
                flag.set(true);
                Some(Self)
            }
        })
    }
}

impl Drop for ShortcutBusyGuard {
    fn drop(&mut self) {
        SHORTCUT_BUSY.with(|flag| flag.set(false));
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct FakeShortcutTarget {
    token_id: u64,
    root: PathBuf,
    version: String,
}

enum ShortcutTargetHandle {
    Real(mc::install::shortcut::ShortcutTarget),
    #[cfg(test)]
    Fake(FakeShortcutTarget),
}

#[cfg(test)]
type ShortcutPlatformHook = Rc<dyn Fn() -> bool>;
#[cfg(test)]
type ShortcutCaptureHook =
    Rc<dyn Fn(&settings::Settings, &Path, &str) -> Result<FakeShortcutTarget, String>>;
#[cfg(test)]
type ShortcutSaveDialogHook = Rc<dyn Fn(&str) -> Option<PathBuf>>;
#[cfg(test)]
type ShortcutVerifyHook =
    Rc<dyn Fn(&FakeShortcutTarget, &settings::Settings, &Path, &str) -> Result<(), String>>;
#[cfg(test)]
type ShortcutWriteHook = Rc<dyn Fn(&FakeShortcutTarget, &Path) -> Result<(), String>>;

#[cfg(test)]
#[derive(Clone)]
struct TestShortcutHooks {
    platform_supported: ShortcutPlatformHook,
    capture: ShortcutCaptureHook,
    pick_save_path: ShortcutSaveDialogHook,
    verify_selected: ShortcutVerifyHook,
    write_shortcut: ShortcutWriteHook,
}

#[cfg(test)]
thread_local! {
    static TEST_SHORTCUT_HOOK: RefCell<Option<TestShortcutHooks>> = const { RefCell::new(None) };
}

#[cfg(test)]
fn get_test_shortcut_hook() -> Option<TestShortcutHooks> {
    TEST_SHORTCUT_HOOK.with_borrow(Clone::clone)
}

fn shortcut_platform_supported() -> bool {
    #[cfg(test)]
    if let Some(hook) = get_test_shortcut_hook() {
        return (hook.platform_supported)();
    }
    cfg!(windows)
}

fn run_shortcut_capture(
    cfg: &settings::Settings,
    root: &Path,
    version: &str,
) -> Result<ShortcutTargetHandle, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_shortcut_hook() {
        return (hook.capture)(cfg, root, version).map(ShortcutTargetHandle::Fake);
    }
    mc::install::shortcut::ShortcutTarget::capture(cfg, root, version)
        .map(ShortcutTargetHandle::Real)
}

fn run_pick_shortcut_save_path(default_file_name: &str) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(hook) = get_test_shortcut_hook() {
        return (hook.pick_save_path)(default_file_name);
    }
    rfd::FileDialog::new()
        .set_title("保存实例快捷方式")
        .set_file_name(default_file_name)
        .add_filter("Windows 快捷方式", &["lnk"])
        .save_file()
}

fn run_shortcut_verify_selected(
    target: &ShortcutTargetHandle,
    cfg: &settings::Settings,
    root: &Path,
    version: &str,
) -> Result<(), String> {
    match target {
        ShortcutTargetHandle::Real(real) => real.verify_selected(cfg, root, version),
        #[cfg(test)]
        ShortcutTargetHandle::Fake(fake) => get_test_shortcut_hook()
            .ok_or_else(|| "测试快捷方式钩子未注册".to_string())
            .and_then(|hook| (hook.verify_selected)(fake, cfg, root, version)),
    }
}

fn run_shortcut_write(target: &ShortcutTargetHandle, destination: &Path) -> Result<(), String> {
    match target {
        ShortcutTargetHandle::Real(real) => {
            mc::install::shortcut::write_shortcut(real, destination)
        }
        #[cfg(test)]
        ShortcutTargetHandle::Fake(fake) => get_test_shortcut_hook()
            .ok_or_else(|| "测试快捷方式钩子未注册".to_string())
            .and_then(|hook| (hook.write_shortcut)(fake, destination)),
    }
}

fn shortcut_toast(u: &AppWindow, msg: impl Into<SharedString>) {
    u.set_toast_text(msg.into());
    u.set_show_toast(true);
}

fn current_shortcut_selection(
    u: &AppWindow,
    st: &Rc<RefCell<AppState>>,
) -> Result<String, String> {
    let ui_sel = u.get_sel_name().to_string();
    let (has_loaded_versions, state_sel) = {
        let s = st.borrow();
        (
            !s.versions.is_empty(),
            s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone())),
        )
    };
    if ui_sel.trim().is_empty() {
        return Err("先在左边选一个版本".to_string());
    }
    match state_sel {
        Some(name) if name == ui_sel => Ok(ui_sel),
        Some(_) => Err("当前选中的版本状态不一致，请重新选择后再试".to_string()),
        None if has_loaded_versions => Err("先在左边选一个版本".to_string()),
        None => Ok(ui_sel),
    }
}

fn shortcut_busy_reason(u: &AppWindow, game_root: &Path, name: &str) -> Option<String> {
    if u.get_launching() {
        return Some("游戏正在启动，请等待完成后再创建快捷方式".to_string());
    }
    if delete_is_busy(u) {
        return Some("正在备份并删除版本，请等待完成后再创建快捷方式".to_string());
    }
    if let Some(msg) = super::cloning::busy_conflict_for_instance(u, game_root, name)
        .or_else(|| super::saves::busy_message_if_busy(u))
        .or_else(|| super::upgrade::busy_message_if_busy(u))
        .or_else(|| super::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::busy_conflict_for_instance(u, game_root, name))
    {
        return Some(msg);
    }
    if let Some(reason) = super::missing::busy_reason(game_root, name) {
        return Some(match reason {
            BusyReason::Delete => format!("「{name}」正在删除，无法创建快捷方式"),
            BusyReason::Missing => {
                format!("「{name}」正在补全或检测缺失文件，请等待完成或取消后再创建快捷方式")
            }
        });
    }
    if u.get_install_busy()
        || install_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Some("正在执行安装或修复任务，请等待完成后再创建快捷方式".to_string());
    }
    if u.get_exp_busy() {
        return Some("正在导出整合包，请等待完成后再创建快捷方式".to_string());
    }
    if crate::ui::update::is_installing(u) {
        return Some("正在下载或安装启动器更新，请等待完成后再创建快捷方式".to_string());
    }
    None
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    matches!(
        base.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn default_shortcut_filename(version: &str) -> String {
    let mut cleaned = String::with_capacity(version.len());
    for ch in version.chars() {
        if ch.is_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let stem = cleaned.trim().trim_end_matches(['.', ' ']).trim();
    let stem = if stem.is_empty() || is_windows_reserved_stem(stem) {
        "Glaze-Instance"
    } else {
        stem
    };
    format!("{stem}.lnk")
}

fn validate_shortcut_destination(dest: &Path) -> Result<(), String> {
    if dest.as_os_str().is_empty() {
        return Err("未指定有效的快捷方式保存路径".to_string());
    }
    if !dest.is_absolute() {
        return Err("快捷方式保存路径必须为完整路径".to_string());
    }
    let Some(stem) = dest.file_stem() else {
        return Err("快捷方式文件名无效".to_string());
    };
    if stem.to_string_lossy().trim().is_empty() {
        return Err("快捷方式文件名不能为空".to_string());
    }
    let is_lnk = dest
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
    if !is_lnk {
        return Err("快捷方式保存路径必须以 .lnk 结尾".to_string());
    }
    if dest
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty() && !parent.is_dir())
    {
        return Err("快捷方式目标目录不存在".to_string());
    }
    match std::fs::symlink_metadata(dest) {
        Ok(_) => Err(
            "目标快捷方式文件已存在，不会覆盖已有文件，请更换文件名或保存位置".to_string(),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法检查目标路径：{e}")),
    }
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
    // 版本管理：创建指定实例的 Windows 快捷方式（.lnk，仅显式保存对话框，不启动游戏，不含账号令牌）
    {
        let u = ui.as_weak();
        let st = state;
        ui.on_create_instance_shortcut(move || {
            let Some(u) = u.upgrade() else { return };
            if !shortcut_platform_supported() {
                shortcut_toast(&u, "仅支持在 Windows 上创建实例快捷方式");
                return;
            }
            let Some(_shortcut_guard) = ShortcutBusyGuard::try_acquire() else {
                shortcut_toast(&u, "正在创建实例快捷方式，请先完成当前操作");
                return;
            };
            let frozen_root = paths::game_dir();
            let ui_game_path = u.get_game_path().to_string();
            if !ui_game_path.trim().is_empty()
                && !super::cloning::path_eq(Path::new(ui_game_path.trim()), &frozen_root)
            {
                shortcut_toast(&u, "当前游戏目录状态不一致，请刷新后再试");
                return;
            }
            let frozen_name = match current_shortcut_selection(&u, &st) {
                Ok(name) => name,
                Err(msg) => {
                    shortcut_toast(&u, msg);
                    return;
                }
            };
            let frozen_sel_dir = u.get_sel_dir().to_string();
            if let Some(msg) = shortcut_busy_reason(&u, &frozen_root, &frozen_name) {
                shortcut_toast(&u, msg);
                return;
            }
            let cfg_before = settings::Settings::load();
            if let Some(err) = cfg_before.load_error.as_deref() {
                show_error_brief(&u, format!("无法创建快捷方式：{err}"));
                return;
            }
            let target = match run_shortcut_capture(&cfg_before, &frozen_root, &frozen_name) {
                Ok(target) => target,
                Err(err) => {
                    push_log(
                        &u,
                        &format!("[Glaze] 无法为实例「{frozen_name}」创建快捷方式：{err}"),
                    );
                    show_error_brief(&u, format!("无法创建快捷方式：{err}"));
                    return;
                }
            };

            let default_name = default_shortcut_filename(&frozen_name);
            let Some(destination) = run_pick_shortcut_save_path(&default_name) else {
                shortcut_toast(&u, "已取消创建快捷方式");
                return;
            };

            if !shortcut_platform_supported() {
                shortcut_toast(&u, "仅支持在 Windows 上创建实例快捷方式");
                return;
            }
            let cur_root = paths::game_dir();
            let cur_game_path = u.get_game_path().to_string();
            let cur_sel = current_shortcut_selection(&u, &st);
            let context_ok = super::cloning::path_eq(&cur_root, &frozen_root)
                && (cur_game_path.trim().is_empty()
                    || super::cloning::path_eq(Path::new(cur_game_path.trim()), &frozen_root))
                && cur_sel.as_deref() == Ok(frozen_name.as_str())
                && u.get_sel_dir().as_str() == frozen_sel_dir.as_str();
            if !context_ok {
                shortcut_toast(
                    &u,
                    "当前选中的实例或游戏目录已变更，已取消创建快捷方式，请重新操作",
                );
                return;
            }
            if let Some(msg) = shortcut_busy_reason(&u, &cur_root, &frozen_name) {
                shortcut_toast(&u, msg);
                return;
            }
            if let Err(msg) = validate_shortcut_destination(&destination) {
                shortcut_toast(&u, msg);
                return;
            }
            let cfg_after = settings::Settings::load();
            if let Some(err) = cfg_after.load_error.as_deref() {
                show_error_brief(&u, format!("创建快捷方式已中止：{err}"));
                return;
            }
            if let Err(err) =
                run_shortcut_verify_selected(&target, &cfg_after, &cur_root, &frozen_name)
            {
                push_log(
                    &u,
                    &format!("[Glaze] 复核实例「{frozen_name}」快捷方式目标失败：{err}"),
                );
                show_error_brief(&u, format!("创建快捷方式已中止：{err}"));
                return;
            }
            match run_shortcut_write(&target, &destination) {
                Ok(()) => {
                    let dest_text = destination.display().to_string();
                    push_log(
                        &u,
                        &format!("[Glaze] 已为实例「{frozen_name}」创建快捷方式：{dest_text}"),
                    );
                    shortcut_toast(&u, format!("已创建快捷方式：{dest_text}"));
                }
                Err(err) => {
                    push_log(
                        &u,
                        &format!("[Glaze] 创建实例「{frozen_name}」快捷方式失败：{err}"),
                    );
                    show_error_brief(&u, format!("创建快捷方式失败：{err}"));
                }
            }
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

    struct TestShortcutHookGuard;

    impl Drop for TestShortcutHookGuard {
        fn drop(&mut self) {
            TEST_SHORTCUT_HOOK.with_borrow_mut(|slot| *slot = None);
            SHORTCUT_BUSY.with(|flag| flag.set(false));
        }
    }

    fn set_test_shortcut_hook(hook: Option<TestShortcutHooks>) {
        TEST_SHORTCUT_HOOK.with_borrow_mut(|slot| *slot = hook);
    }

    #[test]
    fn shortcut_default_filename_preserves_unicode_and_sanitizes_invalid_chars() {
        assert_eq!(default_shortcut_filename("1.20.1"), "1.20.1.lnk");
        assert_eq!(
            default_shortcut_filename("我的 整合包 1.20.1"),
            "我的 整合包 1.20.1.lnk"
        );
        assert_eq!(
            default_shortcut_filename("a:b/c*d?\"<>|"),
            "a_b_c_d_____.lnk"
        );
        assert_eq!(default_shortcut_filename("CON"), "Glaze-Instance.lnk");
        assert_eq!(default_shortcut_filename("lpt1.foo"), "Glaze-Instance.lnk");
        assert_eq!(default_shortcut_filename("  1.20.1...  "), "1.20.1.lnk");
        assert_eq!(default_shortcut_filename("   "), "Glaze-Instance.lnk");
    }

    #[test]
    fn shortcut_destination_validation_rejects_non_lnk_relative_and_existing_file() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-shortcut-dest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        assert!(validate_shortcut_destination(Path::new("")).is_err());
        assert!(validate_shortcut_destination(Path::new("relative.lnk")).is_err());
        assert!(validate_shortcut_destination(&dir.join(".lnk")).is_err());
        assert!(validate_shortcut_destination(&dir.join("   .lnk")).is_err());
        assert!(validate_shortcut_destination(&dir.join("bad.exe")).is_err());
        assert!(validate_shortcut_destination(&dir.join("missing-parent").join("x.lnk")).is_err());

        let existing = dir.join("existing.lnk");
        std::fs::write(&existing, b"keep-existing-bytes").unwrap();
        assert!(validate_shortcut_destination(&existing).is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-existing-bytes");

        assert!(validate_shortcut_destination(&dir.join("我的 整合包 1.20.1.lnk")).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "G15 isolated Slint shortcut callback integration"]
    fn shortcut_callbacks() {
        let _guard = TestShortcutHookGuard;
        reset_delete_test_state();

        let temp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("project directory")
            .join("Temp");
        let root = temp_base.join(format!("test-shortcut-ui-{}", uuid::Uuid::new_v4()));
        let launcher_dir = root.join("launcher");
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&launcher_dir).unwrap();
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        std::env::set_var("GLAZE_ROOT", &launcher_dir);
        let _ = paths::init();
        assert!(
            paths::root().starts_with(&temp_base),
            "测试不得读写真实启动器根目录：{:?}",
            paths::root()
        );
        let root_a_str = game_root_a.to_string_lossy().into_owned();
        let root_b_str = game_root_b.to_string_lossy().into_owned();
        paths::set_game_root(&root_a_str);
        paths::ensure_dirs().unwrap();

        let mut cfg = settings::Settings::load();
        cfg.game_roots = vec![
            settings::GameRoot {
                id: "root-a".into(),
                name: "RootA".into(),
                path: root_a_str.clone(),
            },
            settings::GameRoot {
                id: "root-b".into(),
                name: "RootB".into(),
                path: root_b_str.clone(),
            },
        ];
        cfg.active_root = "root-a".into();
        cfg.accounts = vec![settings::Account {
            access_token: "SECRET-TOKEN-MUST-NOT-LEAK".into(),
            ..settings::Account::offline("SyntheticPlayer")
        }];
        cfg.selected_account = 0;
        cfg.save().unwrap();

        create_test_instance(&game_root_a, "InstValid", &[]);
        create_test_instance(&game_root_a, "InstOther", &[]);
        create_test_instance(&game_root_a, "InstMissing", &[]);
        create_test_instance(&game_root_a, "InstSame", &[]);
        create_test_instance(&game_root_a, "我的 整合包 1.20.1", &[]);
        create_test_instance(&game_root_b, "InstSame", &[]);

        struct HookCounters {
            platform_ok: bool,
            next_token_id: u64,
            capture_calls: Vec<(PathBuf, String)>,
            dialog_calls: Vec<String>,
            verify_calls: Vec<(FakeShortcutTarget, PathBuf, String)>,
            write_calls: Vec<(FakeShortcutTarget, PathBuf)>,
            capture_err: Option<String>,
            verify_err: Option<String>,
            write_err: Option<String>,
        }

        let counters = Rc::new(RefCell::new(HookCounters {
            platform_ok: true,
            next_token_id: 1,
            capture_calls: Vec::new(),
            dialog_calls: Vec::new(),
            verify_calls: Vec::new(),
            write_calls: Vec::new(),
            capture_err: None,
            verify_err: None,
            write_err: None,
        }));
        type DialogAction = Box<dyn FnMut(&str) -> Option<PathBuf>>;
        let dialog_action: Rc<RefCell<Option<DialogAction>>> = Rc::new(RefCell::new(None));

        let c_plat = Rc::clone(&counters);
        let c_cap = Rc::clone(&counters);
        let c_dlg = Rc::clone(&counters);
        let c_ver = Rc::clone(&counters);
        let c_wrt = Rc::clone(&counters);
        let dlg_act = Rc::clone(&dialog_action);

        set_test_shortcut_hook(Some(TestShortcutHooks {
            platform_supported: Rc::new(move || c_plat.borrow().platform_ok),
            capture: Rc::new(move |_cfg, gr, ver| {
                let mut c = c_cap.borrow_mut();
                c.capture_calls.push((gr.to_path_buf(), ver.to_string()));
                if let Some(err) = c.capture_err.clone() {
                    return Err(err);
                }
                let id = c.next_token_id;
                c.next_token_id += 1;
                Ok(FakeShortcutTarget {
                    token_id: id,
                    root: gr.to_path_buf(),
                    version: ver.to_string(),
                })
            }),
            pick_save_path: Rc::new(move |default_name| {
                c_dlg.borrow_mut().dialog_calls.push(default_name.to_string());
                let action = dlg_act.borrow_mut().take();
                action.and_then(|mut f| f(default_name))
            }),
            verify_selected: Rc::new(move |target, _cfg, gr, ver| {
                let mut c = c_ver.borrow_mut();
                c.verify_calls
                    .push((target.clone(), gr.to_path_buf(), ver.to_string()));
                if let Some(err) = c.verify_err.clone() {
                    return Err(err);
                }
                if !super::super::cloning::path_eq(&target.root, gr) || target.version != ver {
                    return Err("目标与当前选择不匹配".to_string());
                }
                Ok(())
            }),
            write_shortcut: Rc::new(move |target, dest| {
                let mut c = c_wrt.borrow_mut();
                c.write_calls.push((target.clone(), dest.to_path_buf()));
                if let Some(err) = c.write_err.clone() {
                    return Err(err);
                }
                std::fs::write(
                    dest,
                    format!(
                        "synthetic-lnk:id={}:version={}",
                        target.token_id, target.version
                    ),
                )
                .map_err(|e| format!("写入测试快捷方式失败：{e}"))
            }),
        }));

        let ui = AppWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState {
            root: launcher_dir,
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

        let launch_calls = Rc::new(std::cell::Cell::new(0usize));
        {
            let lc = Rc::clone(&launch_calls);
            ui.on_launch(move || {
                lc.set(lc.get() + 1);
            });
        }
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

        ui.set_game_path(SharedString::from(root_a_str.as_str()));
        ui.invoke_rescan();

        let reset_case = |u: &AppWindow, c: &Rc<RefCell<HookCounters>>| {
            let mut g = c.borrow_mut();
            g.platform_ok = true;
            g.capture_calls.clear();
            g.dialog_calls.clear();
            g.verify_calls.clear();
            g.write_calls.clear();
            g.capture_err = None;
            g.verify_err = None;
            g.write_err = None;
            u.set_show_toast(false);
            u.set_toast_text(SharedString::default());
            u.set_show_error(false);
            u.set_error_brief(SharedString::default());
        };

        // 1. 非 Windows 平台明确拒绝，不触发 capture/dialog/write/launch
        ui.invoke_select_version("InstValid".into());
        reset_case(&ui, &counters);
        counters.borrow_mut().platform_ok = false;
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("Windows"));
        assert!(!ui.get_show_error());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert_eq!(launch_calls.get(), 0);

        // 2. 未选择实例拒绝
        reset_case(&ui, &counters);
        state.borrow_mut().sel = None;
        clear_sel(&ui);
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert_eq!(launch_calls.get(), 0);

        // 3. 各种忙态在弹窗前直接拒绝，不写文件不启动
        ui.invoke_select_version("InstValid".into());

        reset_case(&ui, &counters);
        ui.set_del_busy(true);
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        ui.set_del_busy(false);

        reset_case(&ui, &counters);
        ui.set_launching(true);
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        ui.set_launching(false);

        reset_case(&ui, &counters);
        ui.set_clone_busy(true);
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        ui.set_clone_busy(false);

        reset_case(&ui, &counters);
        ui.set_install_task(DownloadTask {
            name: "1.20.1".into(),
            ..Default::default()
        });
        assert!(ui.get_install_busy());
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        ui.set_install_task(DownloadTask::default());

        reset_case(&ui, &counters);
        let held_gen = super::super::missing::try_begin_delete(&game_root_a, "InstValid").unwrap();
        ui.invoke_create_instance_shortcut();
        assert!(ui.get_show_toast());
        assert!(counters.borrow().capture_calls.is_empty());
        assert!(counters.borrow().dialog_calls.is_empty());
        super::super::missing::end_delete(Some(&ui), &game_root_a, "InstValid", held_gen);
        assert_eq!(launch_calls.get(), 0);

        // 4. 无效/缺失实例（capture 报错）：不弹保存框、不写文件
        ui.invoke_select_version("InstMissing".into());
        reset_case(&ui, &counters);
        counters.borrow_mut().capture_err = Some("实例目录不存在".to_string());
        ui.invoke_create_instance_shortcut();
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert!(counters.borrow().dialog_calls.is_empty());
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(ui.get_show_error());
        assert!(ui.get_error_brief().contains("实例目录不存在"));
        assert_eq!(launch_calls.get(), 0);

        // 5. 保存对话框取消：不复核、不写文件、不启动
        ui.invoke_select_version("InstValid".into());
        reset_case(&ui, &counters);
        *dialog_action.borrow_mut() = Some(Box::new(|_| None));
        ui.invoke_create_instance_shortcut();
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert_eq!(counters.borrow().dialog_calls, ["InstValid.lnk"]);
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("取消"));
        assert!(!ui.get_show_error());
        assert_eq!(launch_calls.get(), 0);

        // 6. 非 .lnk 目标路径明确拒绝
        reset_case(&ui, &counters);
        let bad_ext = out_dir.join("InstValid.exe");
        let bad_ext_ret = bad_ext.clone();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| Some(bad_ext_ret.clone())));
        ui.invoke_create_instance_shortcut();
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert_eq!(counters.borrow().dialog_calls.len(), 1);
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains(".lnk"));
        assert!(!bad_ext.exists());
        assert_eq!(launch_calls.get(), 0);

        // 7. 已存在的 .lnk 目标拒绝覆盖，不调用 write_shortcut
        reset_case(&ui, &counters);
        let existing_lnk = out_dir.join("existing.lnk");
        std::fs::write(&existing_lnk, b"existing-shortcut-sentinel").unwrap();
        let existing_ret = existing_lnk.clone();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| Some(existing_ret.clone())));
        ui.invoke_create_instance_shortcut();
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert_eq!(counters.borrow().dialog_calls.len(), 1);
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("已存在"));
        assert_eq!(
            std::fs::read(&existing_lnk).unwrap(),
            b"existing-shortcut-sentinel"
        );
        assert_eq!(launch_calls.get(), 0);

        // 8a. 保存对话框期间切换选中版本：过期上下文拒绝写入
        reset_case(&ui, &counters);
        let stale_ver_out = out_dir.join("stale-ver.lnk");
        let stale_ver_ret = stale_ver_out.clone();
        let weak_switch = ui.as_weak();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| {
            if let Some(u) = weak_switch.upgrade() {
                u.invoke_select_version("InstOther".into());
            }
            Some(stale_ver_ret.clone())
        }));
        ui.invoke_create_instance_shortcut();
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(!stale_ver_out.exists());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("已变更"));
        assert_eq!(launch_calls.get(), 0);

        // 8b. 保存对话框期间切换游戏目录（两根下均有同名 InstSame）：拒绝写入
        ui.invoke_select_version("InstSame".into());
        reset_case(&ui, &counters);
        let stale_root_out = out_dir.join("stale-root.lnk");
        let stale_root_ret = stale_root_out.clone();
        let root_b_for_hook = root_b_str.clone();
        let weak_root = ui.as_weak();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| {
            paths::set_game_root(&root_b_for_hook);
            if let Some(u) = weak_root.upgrade() {
                u.set_game_path(SharedString::from(root_b_for_hook.as_str()));
            }
            Some(stale_root_ret.clone())
        }));
        ui.invoke_create_instance_shortcut();
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(!stale_root_out.exists());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("已变更"));
        assert_eq!(launch_calls.get(), 0);
        paths::set_game_root(&root_a_str);
        ui.set_game_path(SharedString::from(root_a_str.as_str()));
        ui.invoke_rescan();

        // 8c. 保存对话框期间进入忙态：拒绝写入
        ui.invoke_select_version("InstValid".into());
        reset_case(&ui, &counters);
        let mid_busy_out = out_dir.join("mid-busy.lnk");
        let mid_busy_ret = mid_busy_out.clone();
        let weak_busy = ui.as_weak();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| {
            if let Some(u) = weak_busy.upgrade() {
                u.set_del_busy(true);
            }
            Some(mid_busy_ret.clone())
        }));
        ui.invoke_create_instance_shortcut();
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert!(!mid_busy_out.exists());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("删除"));
        ui.set_del_busy(false);
        assert_eq!(launch_calls.get(), 0);

        // 8d. 保存对话框打开期间重入触发：内层立即被拒，不二次弹窗不写文件
        reset_case(&ui, &counters);
        let weak_reenter = ui.as_weak();
        let inner_rejected = Rc::new(std::cell::Cell::new(false));
        let inner_rejected_hook = Rc::clone(&inner_rejected);
        *dialog_action.borrow_mut() = Some(Box::new(move |_| {
            if let Some(u) = weak_reenter.upgrade() {
                u.invoke_create_instance_shortcut();
                inner_rejected_hook.set(u.get_toast_text().contains("正在创建"));
            }
            None
        }));
        ui.invoke_create_instance_shortcut();
        assert!(inner_rejected.get(), "保存对话框期间重入必须被互斥守卫拦截");
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert_eq!(counters.borrow().dialog_calls.len(), 1);
        assert!(counters.borrow().verify_calls.is_empty());
        assert!(counters.borrow().write_calls.is_empty());
        assert_eq!(launch_calls.get(), 0);

        // 9. 选择后再次 verify_selected 失败（例如目录身份变化）：拒绝写入
        reset_case(&ui, &counters);
        counters.borrow_mut().verify_err = Some("目标实例目录身份已变化".to_string());
        let reverify_out = out_dir.join("reverify-fail.lnk");
        let reverify_ret = reverify_out.clone();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| Some(reverify_ret.clone())));
        ui.invoke_create_instance_shortcut();
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert_eq!(counters.borrow().dialog_calls.len(), 1);
        assert_eq!(counters.borrow().verify_calls.len(), 1);
        assert_eq!(counters.borrow().verify_calls[0].0.version, "InstValid");
        assert!(super::super::cloning::path_eq(
            &counters.borrow().verify_calls[0].1,
            &game_root_a
        ));
        assert_eq!(counters.borrow().verify_calls[0].2, "InstValid");
        assert!(counters.borrow().write_calls.is_empty());
        assert!(!reverify_out.exists());
        assert!(ui.get_show_error());
        assert!(ui.get_error_brief().contains("目标实例目录身份已变化"));
        assert_eq!(launch_calls.get(), 0);

        // 10. write_shortcut 报错：提示错误、不留产物、不启动
        reset_case(&ui, &counters);
        counters.borrow_mut().write_err = Some("写入快捷方式失败（模拟 COM 错误）".to_string());
        let write_fail_out = out_dir.join("write-fail.lnk");
        let write_fail_ret = write_fail_out.clone();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| Some(write_fail_ret.clone())));
        ui.invoke_create_instance_shortcut();
        assert_eq!(counters.borrow().capture_calls.len(), 1);
        assert_eq!(counters.borrow().dialog_calls.len(), 1);
        assert_eq!(counters.borrow().verify_calls.len(), 1);
        assert_eq!(counters.borrow().write_calls.len(), 1);
        assert!(!write_fail_out.exists());
        assert!(ui.get_show_error());
        assert!(ui.get_error_brief().contains("模拟 COM 错误"));
        assert_eq!(launch_calls.get(), 0);

        // 11. 正常成功一次（含中文与空格实例名）：capture -> 显式保存框 -> verify_selected -> write_shortcut，不含令牌、不启动
        ui.invoke_select_version("我的 整合包 1.20.1".into());
        reset_case(&ui, &counters);
        let ok_out = out_dir.join("我的 整合包 1.20.1.lnk");
        let ok_ret = ok_out.clone();
        *dialog_action.borrow_mut() = Some(Box::new(move |_| Some(ok_ret.clone())));
        ui.invoke_create_instance_shortcut();
        {
            let c = counters.borrow();
            assert_eq!(c.capture_calls.len(), 1);
            assert!(super::super::cloning::path_eq(&c.capture_calls[0].0, &game_root_a));
            assert_eq!(c.capture_calls[0].1, "我的 整合包 1.20.1");
            assert_eq!(c.dialog_calls, ["我的 整合包 1.20.1.lnk"]);
            assert_eq!(c.verify_calls.len(), 1);
            assert_eq!(c.write_calls.len(), 1);
            assert_eq!(c.verify_calls[0].0, c.write_calls[0].0);
            assert!(super::super::cloning::path_eq(&c.verify_calls[0].1, &game_root_a));
            assert_eq!(c.verify_calls[0].2, "我的 整合包 1.20.1");
            assert_eq!(c.write_calls[0].1, ok_out);
        }
        assert!(ok_out.is_file());
        let written = std::fs::read_to_string(&ok_out).unwrap();
        assert!(!written.contains("SECRET-TOKEN-MUST-NOT-LEAK"));
        assert!(!ui.get_show_error());
        assert!(ui.get_show_toast());
        assert!(ui.get_toast_text().contains("已创建快捷方式"));
        assert!(!ui.get_launching());
        assert!(!ui.get_game_running());
        assert_eq!(launch_calls.get(), 0);

        // 实际冷启动分发路径：凭证对应确切实例，缺账号只选择/提示登录，不启动游戏。
        // 不复用上面创建快捷方式的 fake capture / write hook。
        let mut cfg = settings::Settings::load();
        cfg.accounts.clear();
        cfg.active_root = "root-a".into();
        cfg.save().unwrap();
        paths::set_game_root(&root_a_str);
        let target = crate::mc::install::shortcut::ShortcutTarget::capture(
            &cfg, &game_root_a, "InstValid",
        ).unwrap();
        ui.invoke_select_version("InstOther".into());
        ui.set_show_account(false);
        ui.set_show_error(false);
        crate::ui::shell::dispatch_shortcut(&ui, target.clone());
        assert_eq!(ui.get_sel_name().as_str(), "InstValid");
        assert!(ui.get_show_account());
        assert!(!ui.get_launching() && !ui.get_game_running());
        assert_eq!(launch_calls.get(), 0);

        // 已注册另一根（即使存在同名实例）不能把旧快捷方式分发过去。
        cfg.active_root = "root-b".into();
        cfg.save().unwrap();
        paths::set_game_root(&root_b_str);
        ui.set_show_account(false);
        ui.set_show_error(false);
        crate::ui::shell::dispatch_shortcut(&ui, target);
        assert!(ui.get_show_error());
        assert!(!ui.get_show_account());
        assert!(!ui.get_launching() && !ui.get_game_running());
        assert_eq!(launch_calls.get(), 0);

        reset_delete_test_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
