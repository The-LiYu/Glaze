//! 版本设置页 - 实例克隆（G08）
//!
//! 预览与复制均在后台线程同步调用冻结后端接口 `crate::mc::install::cloning`，
//! UI 不直接读盘或推断复制范围，不占用全局安装/资源下载槽。
//! - 预览等待用户确认时不长期占锁，确认时重新核对上下文并重新获取互斥；
//! - 后台预览/复制期间通过 `busy()` 与冲突检查双向阻断 G03/G04/G07、启动、退出与 Alt+F4；
//! - 取消等待工作线程收尾后再释放忙态，防止双击和重复提交。

use crate::mc::install::cloning::{self as backend, CloneError, CloneItem, ClonePlan};
use crate::prelude::*;
use super::missing::BusyReason;
#[cfg(test)]
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePhase {
    Previewing,
    Cloning,
}

#[derive(Clone)]
struct ActiveCloneOp {
    op_gen: u64,
    phase: ActivePhase,
    game_root: PathBuf,
    source: String,
    target: String,
    isolated: bool,
    prog: net::Progress,
}

impl ActiveCloneOp {
    fn busy_text(&self) -> String {
        match self.phase {
            ActivePhase::Previewing => {
                format!("正在预览克隆实例「{}」，请等待完成或取消后再操作", self.source)
            }
            ActivePhase::Cloning => format!(
                "正在克隆实例「{}」→「{}」，请等待完成或取消后再操作",
                self.source, self.target
            ),
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
struct FakeClonePlan {
    game_root: PathBuf,
    source: String,
    target: String,
    isolated: bool,
    required_bytes: u64,
    items: Vec<CloneItem>,
    warnings: Vec<String>,
}

enum ClonePlanHandle {
    Real(Box<ClonePlan>),
    #[cfg(test)]
    Fake(FakeClonePlan),
}

impl ClonePlanHandle {
    fn source(&self) -> &str {
        match self {
            Self::Real(p) => p.source(),
            #[cfg(test)]
            Self::Fake(p) => &p.source,
        }
    }

    fn target(&self) -> &str {
        match self {
            Self::Real(p) => p.target(),
            #[cfg(test)]
            Self::Fake(p) => &p.target,
        }
    }

    fn game_root(&self) -> &Path {
        match self {
            Self::Real(p) => p.game_root(),
            #[cfg(test)]
            Self::Fake(p) => &p.game_root,
        }
    }

    fn isolated(&self) -> bool {
        match self {
            Self::Real(p) => p.isolated(),
            #[cfg(test)]
            Self::Fake(p) => p.isolated,
        }
    }

    fn required_bytes(&self) -> u64 {
        match self {
            Self::Real(p) => p.required_bytes(),
            #[cfg(test)]
            Self::Fake(p) => p.required_bytes,
        }
    }

    fn items(&self) -> &[CloneItem] {
        match self {
            Self::Real(p) => p.items(),
            #[cfg(test)]
            Self::Fake(p) => &p.items,
        }
    }

    fn warnings(&self) -> &[String] {
        match self {
            Self::Real(p) => p.warnings(),
            #[cfg(test)]
            Self::Fake(p) => &p.warnings,
        }
    }
}

struct PendingClone {
    plan_gen: u64,
    plan: ClonePlanHandle,
    selected: Vec<String>,
}

struct CloneUiState {
    plan_gen: u64,
    pending: Option<PendingClone>,
    active_op_gen: Option<u64>,
    poll_timer: Option<slint::Timer>,
    suppress_target_edit: bool,
}

impl CloneUiState {
    const fn new() -> Self {
        Self {
            plan_gen: 0,
            pending: None,
            active_op_gen: None,
            poll_timer: None,
            suppress_target_edit: false,
        }
    }
}

static ACTIVE_CLONE: Mutex<Option<ActiveCloneOp>> = Mutex::new(None);
static CLONE_OP_GEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static CLONE_STATE: RefCell<CloneUiState> = const { RefCell::new(CloneUiState::new()) };
    static CLONE_APP_STATE: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

#[cfg(test)]
type PlanHookFn = Arc<
    dyn Fn(&Path, &str, &str, bool, &net::Progress) -> Result<FakeClonePlan, CloneError>
        + Send
        + Sync,
>;

#[cfg(test)]
type ExecHookFn =
    Arc<dyn Fn(FakeClonePlan, &[String], &net::Progress) -> Result<(), CloneError> + Send + Sync>;

#[cfg(test)]
#[derive(Clone)]
struct TestCloneHooks {
    plan: PlanHookFn,
    exec: ExecHookFn,
}

#[cfg(test)]
static TEST_CLONE_HOOK: Mutex<Option<TestCloneHooks>> = Mutex::new(None);

#[cfg(test)]
fn get_test_clone_hook() -> Option<TestCloneHooks> {
    TEST_CLONE_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(super) fn path_eq(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

pub(super) fn name_eq(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn active_clone() -> Option<ActiveCloneOp> {
    ACTIVE_CLONE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn try_begin_active(op: ActiveCloneOp) -> Result<(), String> {
    let mut guard = ACTIVE_CLONE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Err(existing.busy_text());
    }
    *guard = Some(op);
    Ok(())
}

fn clear_active(op_gen: u64) {
    let mut guard = ACTIVE_CLONE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = None;
    }
}

/// 当前是否有克隆预览或克隆复制工作线程在运行（等待用户确认的就绪态不占锁）。
pub(crate) fn busy() -> bool {
    ACTIVE_CLONE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// 若当前正在克隆（预览或复制）则返回面向用户的中文提示。
pub(crate) fn busy_message_if_busy(u: &AppWindow) -> Option<String> {
    if let Some(op) = active_clone() {
        return Some(op.busy_text());
    }
    if u.get_clone_busy() {
        return Some("正在克隆实例，请等待完成或取消后再操作".to_string());
    }
    None
}

/// 启动游戏前检查：克隆工作期间阻断启动。
pub(crate) fn busy_conflict_for_launch(
    u: &AppWindow,
    _game_root: &Path,
    _version_name: &str,
) -> Option<String> {
    busy_message_if_busy(u)
}

/// 重命名、改备注、删除、实例设置、G03 缺件等实例写操作前检查。
/// 同一游戏根下阻断源、目标、共享实例及潜在继承父版本，避免并发篡改。
pub(crate) fn busy_conflict_for_instance(
    u: &AppWindow,
    game_root: &Path,
    _version_name: &str,
) -> Option<String> {
    if let Some(op) = active_clone() {
        if path_eq(&op.game_root, game_root) {
            return Some(op.busy_text());
        }
        return None;
    }
    if u.get_clone_busy() {
        return Some("正在克隆实例，请等待完成或取消后再操作".to_string());
    }
    None
}

/// G07 Mod 管理（含自动恢复、批量更新/撤销、启禁用、锁定、安装/卸载）前检查。
pub(crate) fn busy_conflict_for_mods(
    u: &AppWindow,
    game_root: &Path,
    version_name: &str,
    mods_dir: &Path,
) -> Option<String> {
    if let Some(op) = active_clone() {
        let same_root = path_eq(&op.game_root, game_root);
        let shared_mods = op.game_root.join("mods");
        let src_mods = op.game_root.join("versions").join(&op.source).join("mods");
        let tgt_mods = op.game_root.join("versions").join(&op.target).join("mods");
        let cur_isolated = settings::Settings::load().version_isolation;
        let conflict = (same_root
            && (name_eq(&op.source, version_name)
                || name_eq(&op.target, version_name)
                || !op.isolated
                || !cur_isolated))
            || path_eq(mods_dir, &src_mods)
            || path_eq(mods_dir, &tgt_mods)
            || ((!op.isolated || !cur_isolated) && path_eq(mods_dir, &shared_mods));
        if conflict {
            return Some(op.busy_text());
        }
        return None;
    }
    if u.get_clone_busy() {
        return Some("正在克隆实例，请等待完成或取消后再操作".to_string());
    }
    None
}

/// 切根、切版本选择或改变版本隔离设置时，主动废弃尚未执行的旧预览。
pub(crate) fn on_context_changed(u: &AppWindow) {
    if clone_is_busy(u) {
        return;
    }
    let had_pending = CLONE_STATE.with_borrow_mut(|cs| {
        cs.plan_gen = cs.plan_gen.wrapping_add(1);
        cs.pending.take().is_some()
    });
    if u.get_show_clone() {
        let isolated = settings::Settings::load().version_isolation;
        u.set_clone_isolated(isolated);
        if had_pending || u.get_clone_phase().as_str() == "ready" {
            clear_preview_fields(u);
            u.set_clone_phase(SharedString::from("idle"));
            u.set_clone_error(SharedString::from(
                "当前版本、游戏目录或隔离设置已变更，旧预览已失效，请重新预览",
            ));
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    *ACTIVE_CLONE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *TEST_CLONE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    CLONE_STATE.with_borrow_mut(|cs| {
        cs.plan_gen = 0;
        cs.pending = None;
        cs.active_op_gen = None;
        if let Some(t) = cs.poll_timer.take() {
            t.stop();
        }
        cs.suppress_target_edit = false;
    });
}

fn clone_is_busy(u: &AppWindow) -> bool {
    busy() || u.get_clone_busy() || CLONE_STATE.with_borrow(|cs| cs.active_op_gen.is_some())
}

fn selected_version(st: &Rc<RefCell<AppState>>) -> Option<String> {
    let s = st.borrow();
    s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
}

fn selected_version_from_tls() -> Option<String> {
    CLONE_APP_STATE.with_borrow(|weak| {
        let rc = weak.as_ref()?.upgrade()?;
        let s = rc.borrow();
        s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
    })
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

fn set_target_silently(u: &AppWindow, val: &str) {
    CLONE_STATE.with_borrow_mut(|cs| cs.suppress_target_edit = true);
    u.set_clone_target(SharedString::from(val));
    CLONE_STATE.with_borrow_mut(|cs| cs.suppress_target_edit = false);
}

fn stop_poll_timer() {
    CLONE_STATE.with_borrow_mut(|cs| {
        if let Some(t) = cs.poll_timer.take() {
            t.stop();
        }
    });
}

fn clear_preview_fields(u: &AppWindow) {
    u.set_clone_required_size(SharedString::default());
    u.set_clone_total_size(SharedString::default());
    u.set_clone_items(ModelRc::new(VecModel::from(Vec::<CloneOptionItem>::new())));
    u.set_clone_warnings(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_clone_status(SharedString::default());
    u.set_clone_progress(0.0);
    u.set_clone_indeterminate(true);
    u.set_clone_progress_text(SharedString::default());
}

fn reset_clone_dialog_ui(u: &AppWindow) {
    clear_preview_fields(u);
    u.set_clone_source(SharedString::default());
    set_target_silently(u, "");
    u.set_clone_phase(SharedString::default());
    u.set_clone_busy(false);
    u.set_clone_cancelling(false);
    u.set_clone_error(SharedString::default());
}

fn calc_total_bytes(required_bytes: u64, items: &[CloneItem], selected: &[String]) -> u64 {
    items
        .iter()
        .filter(|it| selected.iter().any(|k| k == &it.key))
        .fold(required_bytes, |acc, it| acc.saturating_add(it.bytes))
}

fn sanitize_selected_keys(items: &[CloneItem], selected: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        if selected.iter().any(|k| k == &item.key) && !out.iter().any(|k| k == &item.key) {
            out.push(item.key.clone());
        }
    }
    out
}

fn build_option_items(items: &[CloneItem], selected: &[String]) -> Vec<CloneOptionItem> {
    items
        .iter()
        .map(|it| CloneOptionItem {
            key: SharedString::from(it.key.as_str()),
            label: SharedString::from(it.label.as_str()),
            meta: SharedString::from(format!("{} 个文件 · {}", it.files, human_size(it.bytes))),
            checked: selected.iter().any(|k| k == &it.key),
        })
        .collect()
}

pub(super) fn format_progress_text(snap: &net::ProgressPayload, cancelling: bool) -> String {
    if cancelling {
        return "正在取消…".to_string();
    }
    let label = if snap.label.trim().is_empty() {
        "正在处理…"
    } else {
        snap.label.trim()
    };
    let mut parts = vec![label.to_string()];
    if snap.bytes_total > 0 {
        parts.push(format!(
            "{} / {}",
            human_size(snap.bytes_done.min(snap.bytes_total)),
            human_size(snap.bytes_total)
        ));
    } else if snap.bytes_done > 0 {
        parts.push(human_size(snap.bytes_done));
    }
    if snap.files_total > 0 {
        parts.push(format!(
            "{} / {} 个文件",
            snap.files_done.min(snap.files_total),
            snap.files_total
        ));
    }
    parts.join(" · ")
}

fn apply_progress_snapshot(u: &AppWindow, prog: &net::Progress) {
    let cancelling = prog.cancelled();
    let snap = prog.snapshot(0);
    u.set_clone_indeterminate(cancelling || snap.percent.is_none());
    u.set_clone_progress(
        snap.percent
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0),
    );
    u.set_clone_progress_text(SharedString::from(format_progress_text(&snap, cancelling)));
}

fn start_poll_timer(u: &AppWindow, op_gen: u64, prog: net::Progress) {
    stop_poll_timer();
    apply_progress_snapshot(u, &prog);
    let weak = u.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(50),
        move || {
            let still_active = active_clone().is_some_and(|op| op.op_gen == op_gen);
            if !still_active {
                stop_poll_timer();
                return;
            }
            if let Some(u) = weak.upgrade() {
                apply_progress_snapshot(&u, &prog);
            } else {
                stop_poll_timer();
            }
        },
    );
    CLONE_STATE.with_borrow_mut(|cs| {
        cs.poll_timer = Some(timer);
    });
}

/// 反向冲突检查基础集合：G04 删除、G03 缺件（含共享 mods）、G07 批量更新/撤销/恢复、
/// 运行或启动中的游戏（含共享模式同根实例）、全局安装槽、资源下载槽及自更新。
/// 供 G08 克隆与 G10 整合包升级共用，避免复制整套检查逻辑。
pub(super) fn reverse_conflict_base(
    u: &AppWindow,
    game_root: &Path,
    source: &str,
    target: Option<&str>,
    isolated: bool,
    action: &str,
) -> Option<String> {
    // 1. G04 删除
    if u.get_del_busy() {
        return Some(format!("正在备份并删除版本，请等待完成后再{action}"));
    }
    // 2. G03 缺失文件补全 / 删除（含共享目录兄弟实例）
    let mods_dir = if isolated {
        game_root.join("versions").join(source).join("mods")
    } else {
        game_root.join("mods")
    };
    if let Some(reason) = super::missing::busy_reason_sharing_mods(game_root, source, &mods_dir) {
        return Some(match reason {
            BusyReason::Delete => format!("「{source}」正在删除，无法{action}"),
            BusyReason::Missing => format!(
                "当前实例或共享目录正在补全或检测缺失文件，请等待完成或取消后再{action}"
            ),
        });
    }
    if let Some((tgt, reason)) =
        target.and_then(|tgt| super::missing::busy_reason(game_root, tgt).map(|r| (tgt, r)))
    {
        return Some(match reason {
            BusyReason::Delete => format!("「{tgt}」正在删除，无法{action}到此名称"),
            BusyReason::Missing => format!(
                "「{tgt}」正在补全或检测缺失文件，请等待完成后再{action}"
            ),
        });
    }
    // 3. G07 Mod 批量更新 / 撤销 / 恢复（覆盖隔离与共享模式）
    if let Some(msg) = crate::ui::mods::busy_conflict_for_mods(game_root, source, isolated)
        .or_else(|| crate::ui::mods::busy_conflict_for_instance(u, game_root, source))
    {
        return Some(msg);
    }
    if let Some(msg) = target.and_then(|tgt| {
        crate::ui::mods::busy_conflict_for_mods(game_root, tgt, isolated)
            .or_else(|| crate::ui::mods::busy_conflict_for_instance(u, game_root, tgt))
    }) {
        return Some(msg);
    }
    if u.get_mod_batch_busy() {
        return Some(format!("正在执行 Mod 批量更新、撤销或恢复，请等待完成后再{action}"));
    }
    // 4. 运行或启动中的游戏（共享模式覆盖同游戏根下其他共用目录实例）
    if let Some(msg) = game_conflict(u, game_root, source, target, isolated, action) {
        return Some(msg);
    }
    // 5. 全局安装槽与资源下载槽
    if u.get_install_busy()
        || install_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Some(format!("正在执行安装或修复任务，请等待完成后再{action}"));
    }
    if u.get_res_dl_busy()
        || res_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Some(format!("正在执行资源下载任务，请等待完成后再{action}"));
    }
    // 6. 启动器自更新下载或安装中（完成后会替换 exe 并重启进程）
    if crate::ui::update::is_installing(u) {
        return Some(format!("正在下载或安装启动器更新，请等待完成后再{action}"));
    }
    None
}

/// 反向冲突检查：共享基础冲突 + G09 存档管理 + G10 整合包升级。
fn reverse_conflict(
    u: &AppWindow,
    game_root: &Path,
    source: &str,
    target: Option<&str>,
    isolated: bool,
) -> Option<String> {
    super::health::busy_message_if_busy(u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
        .or_else(|| reverse_conflict_base(u, game_root, source, target, isolated, "克隆实例"))
        .or_else(|| super::saves::busy_message_if_busy(u))
        .or_else(|| super::upgrade::busy_message_if_busy(u))
}

fn game_conflict(
    u: &AppWindow,
    game_root: &Path,
    source: &str,
    target: Option<&str>,
    isolated: bool,
    action: &str,
) -> Option<String> {
    let cur_isolated = settings::Settings::load().version_isolation;
    let shared_mode = !isolated || !cur_isolated;
    let same_active_root = path_eq(&paths::game_dir(), game_root);

    if u.get_launching() {
        let gv = u.get_game_ver();
        let sel = u.get_sel_name();
        let hit = gv.is_empty()
            || name_eq(gv.as_str(), source)
            || name_eq(sel.as_str(), source)
            || target.is_some_and(|t| name_eq(gv.as_str(), t) || name_eq(sel.as_str(), t))
            || (shared_mode && same_active_root);
        if hit {
            return Some(format!("游戏正在启动中，请等待或结束后再{action}"));
        }
    }
    match mc::launch::game_info() {
        Some(info) => {
            let same_src = name_eq(&info.version, source);
            let same_tgt = target.is_some_and(|t| name_eq(&info.version, t));
            let src_dir = game_root.join("versions").join(source);
            let tgt_dir = target.map(|t| game_root.join("versions").join(t));
            let dir_conflict = match mc::launch::last_game_dir() {
                Some(dir) => {
                    path_eq(&dir, &src_dir)
                        || tgt_dir.as_ref().is_some_and(|td| path_eq(&dir, td))
                        || (shared_mode && path_eq(&dir, game_root))
                        || ((same_src || same_tgt) && path_eq(&dir, game_root))
                }
                None => same_src || same_tgt || shared_mode,
            };
            if dir_conflict {
                return Some(format!(
                    "游戏「{}」正在运行，请先结束游戏后再{action}",
                    info.version
                ));
            }
        }
        None => {
            if u.get_game_running() {
                let gv = u.get_game_ver();
                let hit = gv.is_empty()
                    || name_eq(gv.as_str(), source)
                    || target.is_some_and(|t| name_eq(gv.as_str(), t))
                    || (shared_mode && same_active_root);
                if hit {
                    return Some(format!("游戏正在运行中，请先结束游戏后再{action}"));
                }
            }
        }
    }
    None
}

fn run_plan_clone(
    game_root: &Path,
    source: &str,
    target: &str,
    isolated: bool,
    prog: &net::Progress,
) -> Result<ClonePlanHandle, CloneError> {
    #[cfg(test)]
    if let Some(hook) = get_test_clone_hook() {
        return (hook.plan)(game_root, source, target, isolated, prog).map(ClonePlanHandle::Fake);
    }
    backend::plan_clone(game_root, source, target, isolated, prog)
        .map(|plan| ClonePlanHandle::Real(Box::new(plan)))
}

fn run_clone_version(
    plan: ClonePlanHandle,
    selected: &[String],
    prog: &net::Progress,
) -> Result<(), CloneError> {
    match plan {
        ClonePlanHandle::Real(real_plan) => backend::clone_version(*real_plan, selected, prog),
        #[cfg(test)]
        ClonePlanHandle::Fake(fake_plan) => {
            if let Some(hook) = get_test_clone_hook() {
                (hook.exec)(fake_plan, selected, prog)
            } else {
                Err(CloneError::Failed("测试假核心未注册".to_string()))
            }
        }
    }
}

struct CloneWorkerGuard {
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    disarmed: bool,
}

impl CloneWorkerGuard {
    fn new(weak: slint::Weak<AppWindow>, op_gen: u64) -> Self {
        Self {
            weak,
            op_gen,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for CloneWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        clear_active(self.op_gen);
        let weak = self.weak.clone();
        let op_gen = self.op_gen;
        let _ = slint::invoke_from_event_loop(move || {
            CLONE_STATE.with_borrow_mut(|cs| {
                if cs.active_op_gen == Some(op_gen) {
                    cs.active_op_gen = None;
                    if let Some(t) = cs.poll_timer.take() {
                        t.stop();
                    }
                }
            });
            let Some(u) = weak.upgrade() else { return };
            if !busy() {
                u.set_clone_busy(false);
                u.set_clone_cancelling(false);
                if matches!(u.get_clone_phase().as_str(), "previewing" | "cloning") {
                    clear_preview_fields(&u);
                    u.set_clone_phase(SharedString::from("idle"));
                }
            }
        });
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    CLONE_APP_STATE.set(Some(Rc::downgrade(&state)));

    // 1. 打开克隆弹窗
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_clone(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(source) = selected_version(&st) else {
                toast(&u, "先在左边选一个版本");
                return;
            };
            let game_root = paths::game_dir();
            let isolated = settings::Settings::load().version_isolation;
            if let Some(msg) = reverse_conflict(&u, &game_root, &source, None, isolated) {
                toast(&u, &msg);
                return;
            }
            CLONE_STATE.with_borrow_mut(|cs| {
                cs.plan_gen = cs.plan_gen.wrapping_add(1);
                cs.pending = None;
                if let Some(t) = cs.poll_timer.take() {
                    t.stop();
                }
            });
            reset_clone_dialog_ui(&u);
            u.set_clone_source(SharedString::from(source.as_str()));
            u.set_clone_isolated(isolated);
            u.set_clone_phase(SharedString::from("idle"));
            u.set_show_clone(true);
        });
    }

    // 2. 目标名称变化：立即废弃旧预览
    {
        let u = ui.as_weak();
        ui.on_clone_target_edited(move |val| {
            let Some(u) = u.upgrade() else { return };
            let suppressed = CLONE_STATE.with_borrow(|cs| cs.suppress_target_edit);
            if suppressed {
                return;
            }
            if clone_is_busy(&u) {
                // 忙态禁止改名：若外部尝试直接改属性，恢复为锁定目标名
                if let Some(op) =
                    active_clone().filter(|op| u.get_clone_target().as_str() != op.target.as_str())
                {
                    set_target_silently(&u, &op.target);
                }
                return;
            }
            if u.get_clone_target() != val {
                set_target_silently(&u, val.as_str());
            }
            let invalidated = CLONE_STATE.with_borrow_mut(|cs| {
                let had = cs.pending.take().is_some();
                if had {
                    cs.plan_gen = cs.plan_gen.wrapping_add(1);
                }
                had
            });
            if invalidated || u.get_clone_phase().as_str() == "ready" {
                clear_preview_fields(&u);
                u.set_clone_phase(SharedString::from("idle"));
                u.set_clone_error(SharedString::default());
            } else if !u.get_clone_error().is_empty() {
                u.set_clone_error(SharedString::default());
            }
        });
    }

    // 3. 后台预览（只读，不占下载槽；结束后释放忙态，不在等待确认期间长期占锁）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_clone_preview(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            if !u.get_show_clone() {
                return;
            }
            let Some(source) = selected_version(&st) else {
                u.set_clone_error(SharedString::from("当前未选中源实例，请先选择版本"));
                return;
            };
            if u.get_clone_source().as_str() != source.as_str() {
                u.set_clone_error(SharedString::from(
                    "当前选中的版本已变更，请关闭弹窗后重新打开",
                ));
                return;
            }
            let target = u.get_clone_target().to_string();
            if target.is_empty() {
                u.set_clone_error(SharedString::from("请输入新实例名称"));
                return;
            }
            let game_root = paths::game_dir();
            let isolated = settings::Settings::load().version_isolation;
            if let Some(msg) = reverse_conflict(&u, &game_root, &source, Some(&target), isolated) {
                u.set_clone_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }

            let op_gen = CLONE_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let prog = net::Progress::new("正在预览克隆范围…");
            let active = ActiveCloneOp {
                op_gen,
                phase: ActivePhase::Previewing,
                game_root: game_root.clone(),
                source: source.clone(),
                target: target.clone(),
                isolated,
                prog: prog.clone(),
            };
            if let Err(msg) = try_begin_active(active) {
                toast(&u, &msg);
                return;
            }

            let plan_gen = CLONE_STATE.with_borrow_mut(|cs| {
                cs.plan_gen = cs.plan_gen.wrapping_add(1);
                cs.pending = None;
                cs.active_op_gen = Some(op_gen);
                cs.plan_gen
            });

            clear_preview_fields(&u);
            u.set_clone_isolated(isolated);
            u.set_clone_busy(true);
            u.set_clone_cancelling(false);
            u.set_clone_phase(SharedString::from("previewing"));
            u.set_clone_error(SharedString::default());
            u.set_clone_status(SharedString::from(format!(
                "正在分析「{source}」的复制范围与空间需求…"
            )));
            start_poll_timer(&u, op_gen, prog.clone());

            let weak = u.as_weak();
            let game_root_bg = game_root.clone();
            let source_bg = source.clone();
            let target_bg = target.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = CloneWorkerGuard::new(weak.clone(), op_gen);
                let res =
                    run_plan_clone(&game_root_bg, &source_bg, &target_bg, isolated, &prog);
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    clear_active(op_gen);
                    stop_poll_timer();
                    CLONE_STATE.with_borrow_mut(|cs| {
                        if cs.active_op_gen == Some(op_gen) {
                            cs.active_op_gen = None;
                        }
                    });
                    let Some(u) = weak.upgrade() else { return };
                    u.set_clone_busy(false);
                    u.set_clone_cancelling(false);

                    let cur_isolated = settings::Settings::load().version_isolation;
                    let same_context = CLONE_STATE.with_borrow(|cs| cs.plan_gen == plan_gen)
                        && u.get_show_clone()
                        && path_eq(&paths::game_dir(), &game_root_bg)
                        && selected_version_from_tls().as_deref() == Some(source_bg.as_str())
                        && u.get_clone_source().as_str() == source_bg.as_str()
                        && u.get_clone_target().as_str() == target_bg.as_str()
                        && cur_isolated == isolated;

                    if !same_context {
                        drop(res);
                        if u.get_show_clone() && u.get_clone_phase().as_str() == "previewing" {
                            clear_preview_fields(&u);
                            u.set_clone_phase(SharedString::from("idle"));
                            u.set_clone_error(SharedString::from(
                                "源实例、目标名称、游戏目录或隔离设置已变更，请重新预览",
                            ));
                        }
                        return;
                    }

                    match res {
                        Ok(plan) => {
                            if !path_eq(plan.game_root(), &game_root_bg)
                                || plan.source() != source_bg.as_str()
                                || plan.target() != target_bg.as_str()
                                || plan.isolated() != isolated
                            {
                                clear_preview_fields(&u);
                                u.set_clone_phase(SharedString::from("idle"));
                                u.set_clone_error(SharedString::from(
                                    "克隆预览与当前目标上下文不一致，请重新预览",
                                ));
                                return;
                            }
                            let selected: Vec<String> = plan
                                .items()
                                .iter()
                                .filter(|it| it.selected)
                                .map(|it| it.key.clone())
                                .collect();
                            let req_bytes = plan.required_bytes();
                            let total_bytes = calc_total_bytes(req_bytes, plan.items(), &selected);
                            let ui_items = build_option_items(plan.items(), &selected);
                            let ui_warnings: Vec<SharedString> = plan
                                .warnings()
                                .iter()
                                .map(|w| SharedString::from(w.as_str()))
                                .collect();

                            u.set_clone_isolated(plan.isolated());
                            u.set_clone_required_size(SharedString::from(human_size(req_bytes)));
                            u.set_clone_total_size(SharedString::from(human_size(total_bytes)));
                            u.set_clone_items(ModelRc::new(VecModel::from(ui_items)));
                            u.set_clone_warnings(ModelRc::new(VecModel::from(ui_warnings)));
                            u.set_clone_error(SharedString::default());
                            u.set_clone_progress(0.0);
                            u.set_clone_indeterminate(true);
                            u.set_clone_progress_text(SharedString::default());
                            u.set_clone_status(SharedString::from(format!(
                                "预览完成：将从「{}」克隆为「{}」，确认后开始复制。",
                                plan.source(),
                                plan.target()
                            )));
                            u.set_clone_phase(SharedString::from("ready"));
                            CLONE_STATE.with_borrow_mut(|cs| {
                                if cs.plan_gen == plan_gen {
                                    cs.pending = Some(PendingClone {
                                        plan_gen,
                                        plan,
                                        selected,
                                    });
                                }
                            });
                        }
                        Err(CloneError::Cancelled) => {
                            clear_preview_fields(&u);
                            u.set_clone_phase(SharedString::from("idle"));
                            u.set_clone_error(SharedString::default());
                            u.set_clone_status(SharedString::from("已取消预览"));
                            toast(&u, "已取消克隆预览");
                        }
                        Err(CloneError::Changed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_clone_phase(SharedString::from("idle"));
                            u.set_clone_error(SharedString::from(format!(
                                "源实例内容发生变化（{msg}），请重新预览"
                            )));
                            push_log(&u, &format!("[Glaze] 克隆预览发现源变化：{msg}"));
                        }
                        Err(CloneError::Failed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_clone_phase(SharedString::from("idle"));
                            u.set_clone_error(SharedString::from(msg.as_str()));
                            push_log(&u, &format!("[Glaze] 克隆预览失败（{source_bg} -> {target_bg}）：{msg}"));
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                clear_active(op_gen);
                stop_poll_timer();
                CLONE_STATE.with_borrow_mut(|cs| {
                    if cs.active_op_gen == Some(op_gen) {
                        cs.active_op_gen = None;
                    }
                });
                u.set_clone_busy(false);
                u.set_clone_cancelling(false);
                clear_preview_fields(&u);
                u.set_clone_phase(SharedString::from("idle"));
                let msg = format!("无法启动克隆预览：{e}");
                u.set_clone_error(SharedString::from(msg.as_str()));
                push_log(&u, &format!("[Glaze] {msg}"));
            }
        });
    }

    // 4. 切换可选项勾选，并重算预计总计大小
    {
        let u = ui.as_weak();
        ui.on_clone_toggle(move |key| {
            let Some(u) = u.upgrade() else { return };
            if clone_is_busy(&u) || u.get_clone_phase().as_str() != "ready" {
                return;
            }
            let key_str = key.to_string();
            let updated = CLONE_STATE.with_borrow_mut(|cs| {
                let pending = cs.pending.as_mut()?;
                if !pending.plan.items().iter().any(|it| it.key == key_str) {
                    return None;
                }
                if let Some(pos) = pending.selected.iter().position(|k| k == &key_str) {
                    pending.selected.remove(pos);
                } else {
                    pending.selected.push(key_str);
                }
                let total = calc_total_bytes(
                    pending.plan.required_bytes(),
                    pending.plan.items(),
                    &pending.selected,
                );
                let items = build_option_items(pending.plan.items(), &pending.selected);
                Some((total, items))
            });
            if let Some((total, items)) = updated {
                u.set_clone_total_size(SharedString::from(human_size(total)));
                u.set_clone_items(ModelRc::new(VecModel::from(items)));
            }
        });
    }

    // 5. 确认克隆：一次消费计划、重验上下文与反向冲突、重新加锁、后台复制
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_clone_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            if !u.get_show_clone() || u.get_clone_phase().as_str() != "ready" {
                toast(&u, "请先生成克隆预览");
                return;
            }
            let (current_plan_gen, pending) =
                CLONE_STATE.with_borrow_mut(|cs| (cs.plan_gen, cs.pending.take()));
            let Some(pending) = pending else {
                clear_preview_fields(&u);
                u.set_clone_phase(SharedString::from("idle"));
                toast(&u, "克隆预览已失效，请重新预览");
                return;
            };

            let cur_root = paths::game_dir();
            let cur_sel = selected_version(&st);
            let cur_target = u.get_clone_target().to_string();
            let cur_isolated = settings::Settings::load().version_isolation;

            let context_ok = pending.plan_gen == current_plan_gen
                && path_eq(pending.plan.game_root(), &cur_root)
                && cur_sel.as_deref() == Some(pending.plan.source())
                && u.get_clone_source().as_str() == pending.plan.source()
                && cur_target.as_str() == pending.plan.target()
                && cur_isolated == pending.plan.isolated();

            if !context_ok {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_clone_isolated(cur_isolated);
                u.set_clone_phase(SharedString::from("idle"));
                u.set_clone_error(SharedString::from(
                    "源实例、目标名称、游戏目录或隔离设置已变更，旧预览已失效，请重新预览",
                ));
                toast(&u, "预览上下文已变更，请重新预览");
                return;
            }

            let source = pending.plan.source().to_owned();
            let target = pending.plan.target().to_owned();
            let isolated = pending.plan.isolated();

            if let Some(msg) =
                reverse_conflict(&u, &cur_root, &source, Some(&target), isolated)
            {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_clone_phase(SharedString::from("idle"));
                u.set_clone_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }

            let selected = sanitize_selected_keys(pending.plan.items(), &pending.selected);
            let op_gen = CLONE_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let prog = net::Progress::new("正在复制实例文件…");
            let active = ActiveCloneOp {
                op_gen,
                phase: ActivePhase::Cloning,
                game_root: cur_root.clone(),
                source: source.clone(),
                target: target.clone(),
                isolated,
                prog: prog.clone(),
            };
            if let Err(msg) = try_begin_active(active) {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_clone_phase(SharedString::from("idle"));
                toast(&u, &msg);
                return;
            }

            CLONE_STATE.with_borrow_mut(|cs| {
                cs.plan_gen = cs.plan_gen.wrapping_add(1);
                cs.active_op_gen = Some(op_gen);
            });

            u.set_clone_busy(true);
            u.set_clone_cancelling(false);
            u.set_clone_phase(SharedString::from("cloning"));
            u.set_clone_error(SharedString::default());
            u.set_clone_status(SharedString::from(format!(
                "正在将「{source}」克隆为「{target}」，请勿关闭启动器…"
            )));
            start_poll_timer(&u, op_gen, prog.clone());
            push_log(&u, &format!("[Glaze] 开始克隆实例 {source} -> {target}"));

            let weak = u.as_weak();
            let game_root_bg = cur_root.clone();
            let source_bg = source.clone();
            let target_bg = target.clone();
            let plan = pending.plan;
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = CloneWorkerGuard::new(weak.clone(), op_gen);
                let res = run_clone_version(plan, &selected, &prog);
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    clear_active(op_gen);
                    stop_poll_timer();
                    CLONE_STATE.with_borrow_mut(|cs| {
                        if cs.active_op_gen == Some(op_gen) {
                            cs.active_op_gen = None;
                        }
                    });
                    let Some(u) = weak.upgrade() else { return };
                    u.set_clone_busy(false);
                    u.set_clone_cancelling(false);

                    let same_root = path_eq(&paths::game_dir(), &game_root_bg);
                    let cur_sel = selected_version_from_tls();
                    let cur_isolated = settings::Settings::load().version_isolation;
                    let same_context = same_root
                        && cur_sel.as_deref() == Some(source_bg.as_str())
                        && cur_isolated == isolated;

                    match res {
                        Ok(()) => {
                            reset_clone_dialog_ui(&u);
                            u.set_show_clone(false);
                            if same_root {
                                CLONE_APP_STATE.with_borrow(|weak_st| {
                                    if let Some(rc) =
                                        weak_st.as_ref().and_then(std::rc::Weak::upgrade)
                                    {
                                        let mut s = rc.borrow_mut();
                                        rescan_into(&u, &mut s);
                                        refresh_dl(&u, &s);
                                    }
                                });
                                if same_context {
                                    u.invoke_select_version(SharedString::from(
                                        target_bg.as_str(),
                                    ));
                                } else if let Some(other) = cur_sel {
                                    u.invoke_select_version(SharedString::from(other.as_str()));
                                }
                            }
                            push_log(
                                &u,
                                &format!("[Glaze] 实例克隆完成：{source_bg} -> {target_bg}"),
                            );
                            toast(&u, &format!("已将「{source_bg}」克隆为「{target_bg}」"));
                        }
                        Err(CloneError::Cancelled) => {
                            reset_clone_dialog_ui(&u);
                            u.set_show_clone(false);
                            push_log(
                                &u,
                                &format!("[Glaze] 已取消克隆实例：{source_bg} -> {target_bg}"),
                            );
                            toast(&u, "已取消克隆实例");
                        }
                        Err(CloneError::Changed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_clone_phase(SharedString::from("idle"));
                            u.set_clone_error(SharedString::from(format!(
                                "实例内容已变化（{msg}），旧计划已废弃，请重新预览"
                            )));
                            push_log(
                                &u,
                                &format!("[Glaze] 克隆中止（源内容变更）：{source_bg} -> {target_bg}：{msg}"),
                            );
                            toast(&u, "实例内容已变化，请重新预览");
                        }
                        Err(CloneError::Failed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_clone_phase(SharedString::from("idle"));
                            u.set_clone_error(SharedString::from(msg.as_str()));
                            push_log(
                                &u,
                                &format!("[Glaze] 克隆实例失败（{source_bg} -> {target_bg}）：{msg}"),
                            );
                            show_error_brief(&u, format!("克隆实例失败：{msg}"));
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                clear_active(op_gen);
                stop_poll_timer();
                CLONE_STATE.with_borrow_mut(|cs| {
                    if cs.active_op_gen == Some(op_gen) {
                        cs.active_op_gen = None;
                    }
                });
                u.set_clone_busy(false);
                u.set_clone_cancelling(false);
                clear_preview_fields(&u);
                u.set_clone_phase(SharedString::from("idle"));
                let msg = format!("启动克隆任务失败：{e}");
                u.set_clone_error(SharedString::from(msg.as_str()));
                show_error_brief(&u, msg);
            }
        });
    }

    // 6. 取消：忙态时向当前工作线程发 cancel 并等待收尾后释放忙态；空闲/就绪时丢弃计划并关窗
    {
        let u = ui.as_weak();
        ui.on_clone_cancel(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(op) = active_clone() {
                if u.get_clone_cancelling() {
                    return;
                }
                op.prog.cancel.store(true, Ordering::Relaxed);
                op.prog.set_label("正在取消…");
                u.set_clone_cancelling(true);
                u.set_clone_indeterminate(true);
                u.set_clone_progress_text(SharedString::from("正在取消…"));
                u.set_clone_status(SharedString::from("正在取消，等待后台收尾…"));
                toast(&u, "正在取消克隆…");
                return;
            }
            if u.get_clone_busy() {
                return;
            }
            CLONE_STATE.with_borrow_mut(|cs| {
                cs.plan_gen = cs.plan_gen.wrapping_add(1);
                cs.pending = None;
                if let Some(t) = cs.poll_timer.take() {
                    t.stop();
                }
            });
            reset_clone_dialog_ui(&u);
            u.set_show_clone(false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::modpack::missing::Target as MissingTarget;
    use slint::Model;
    use std::io::Write as _;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Instant;

    struct CloneHookGuard;

    impl CloneHookGuard {
        fn set(hooks: TestCloneHooks) -> Self {
            *TEST_CLONE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(hooks);
            Self
        }
    }

    impl Drop for CloneHookGuard {
        fn drop(&mut self) {
            *TEST_CLONE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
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
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(20), move || {
            if weak.upgrade().is_none_or(|u| pred_timer(&u)) || Instant::now() >= deadline {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(predicate(ui), "{message}");
    }

    fn clear_toast(ui: &AppWindow) {
        ui.set_toast_text(SharedString::default());
        ui.set_show_toast(false);
    }

    fn write_test_jar(path: &Path, id: &str, name: &str, version: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("fabric.mod.json", opt).unwrap();
        let body = format!(
            r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}","description":"Test mod {name}"}}"#
        );
        zw.write_all(body.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    fn create_test_instance(game_root: &Path, id: &str) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(vdir.join("mods")).unwrap();
        std::fs::create_dir_all(vdir.join("saves").join("World1")).unwrap();
        std::fs::write(
            vdir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","type":"release","clientVersion":"1.21.1","mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient","libraries":[{{"name":"net.fabricmc:fabric-loader:0.16.14"}}]}}"#
            ),
        )
        .unwrap();
        std::fs::write(vdir.join(format!("{id}.jar")), b"PKclient-jar-bytes").unwrap();
        write_test_jar(&vdir.join("mods").join("alpha.jar"), "alpha", "AlphaMod", "1.0.0");
        std::fs::write(
            vdir.join("saves").join("World1").join("level.dat"),
            b"world-one-bytes",
        )
        .unwrap();
    }

    fn configure_two_roots(game_root_a: &Path, game_root_b: &Path, isolated: bool) {
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = isolated;
        cfg.game_roots = vec![
            settings::GameRoot {
                id: "r_a".into(),
                name: "RootA".into(),
                path: game_root_a.to_string_lossy().into_owned(),
            },
            settings::GameRoot {
                id: "r_b".into(),
                name: "RootB".into(),
                path: game_root_b.to_string_lossy().into_owned(),
            },
        ];
        cfg.active_root = "r_a".into();
        cfg.save().unwrap();
        paths::set_game_root(&game_root_a.to_string_lossy());
        paths::ensure_dirs().unwrap();
    }

    fn clone_option_list(ui: &AppWindow) -> Vec<CloneOptionItem> {
        let model = ui.get_clone_items();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn clone_warning_list(ui: &AppWindow) -> Vec<String> {
        let model = ui.get_clone_warnings();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i).map(|s| s.to_string()))
            .collect()
    }

    #[test]
    fn calc_total_bytes_and_sanitize_selected_keys_handle_edge_cases() {
        let items = vec![
            CloneItem {
                key: "mods".into(),
                label: "模组".into(),
                files: 2,
                bytes: 2048,
                selected: true,
            },
            CloneItem {
                key: "saves".into(),
                label: "存档".into(),
                files: 1,
                bytes: u64::MAX,
                selected: false,
            },
        ];
        assert_eq!(calc_total_bytes(1024, &items, &[]), 1024);
        assert_eq!(calc_total_bytes(1024, &items, &["mods".into()]), 3072);
        assert_eq!(
            calc_total_bytes(1024, &items, &["saves".into()]),
            u64::MAX,
            "总量计算必须防 u64 溢出"
        );

        assert!(sanitize_selected_keys(&items, &[]).is_empty());
        assert_eq!(
            sanitize_selected_keys(
                &items,
                &[
                    "mods".into(),
                    "mods".into(),
                    "unknown".into(),
                    "saves".into()
                ]
            ),
            vec!["mods".to_string(), "saves".to_string()]
        );
    }

    #[test]
    fn format_progress_text_renders_stage_bytes_files_and_cancelling() {
        let snap = net::ProgressPayload {
            label: "复制可选文件".into(),
            files_done: 3,
            files_total: 10,
            bytes_done: 2048,
            bytes_total: 4096,
            speed: 0,
            percent: Some(50.0),
        };
        let text = format_progress_text(&snap, false);
        assert!(text.contains("复制可选文件"));
        assert!(text.contains("2 KB / 4 KB"));
        assert!(text.contains("3 / 10 个文件"));
        assert_eq!(format_progress_text(&snap, true), "正在取消…");
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证 G08 克隆实例全流程与双向互斥"]
    fn clone_version_callbacks() {
        reset_test_state();
        super::super::saves::reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-clone-callbacks-{}", uuid::Uuid::new_v4()));
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        configure_two_roots(&game_root_a, &game_root_b, true);

        create_test_instance(&game_root_a, "InstSrc");
        create_test_instance(&game_root_a, "InstSibling");
        create_test_instance(&game_root_b, "InstSrc");

        let ui = AppWindow::new().unwrap();
        ui.set_cfg_isolation(true);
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

        // 绑定全部真实页面回调，仅覆盖 on_rescan 避免测试中强拉远端清单
        crate::ui::home::bind(&ui, state.clone());
        crate::ui::settings::bind(&ui, state.clone());
        crate::ui::update::bind(&ui);
        crate::ui::resource::bind(&ui, state.clone());
        super::super::missing::bind(&ui, state.clone());
        super::super::edit::bind(&ui, state.clone());
        super::super::instance::bind(&ui, state.clone());
        super::super::loader::bind(&ui, state.clone());
        bind(&ui, state.clone());
        crate::ui::mods::bind(&ui);
        crate::ui::downloads::bind(&ui);
        crate::ui::shell::bind(&ui, state.clone());
        crate::ui::install::bind(&ui, state.clone());

        let rescan_calls = Arc::new(AtomicUsize::new(0));
        {
            let weak = ui.as_weak();
            let st = state.clone();
            let calls = Arc::clone(&rescan_calls);
            ui.on_rescan(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                if let Some(u) = weak.upgrade() {
                    let mut s = st.borrow_mut();
                    rescan_into(&u, &mut s);
                    refresh_dl(&u, &s);
                }
            });
        }

        {
            let mut s = state.borrow_mut();
            rescan_into(&ui, &mut s);
            refresh_dl(&ui, &s);
        }
        ui.invoke_select_version("InstSrc".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstSrc");

        // ===== 1. 真实后端：隔离模式预览、切换可选项、确认克隆与选中新实例 =====
        let rescan_before = rescan_calls.load(Ordering::SeqCst);
        ui.invoke_open_clone();
        assert!(ui.get_show_clone());
        assert_eq!(ui.get_clone_source().as_str(), "InstSrc");
        assert!(ui.get_clone_isolated());

        ui.set_clone_target("InstIsoCopy".into());
        ui.invoke_clone_preview();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && u.get_clone_phase().as_str() == "ready",
            Duration::from_secs(15),
            "隔离模式真实预览超时",
        );
        assert!(!busy(), "等待用户确认期间不得长期占锁");
        assert!(!ui.get_clone_required_size().is_empty());
        assert!(!ui.get_clone_total_size().is_empty());
        let opts = clone_option_list(&ui);
        assert!(opts.iter().any(|o| o.key.as_str() == "mods" && o.checked));
        assert!(opts.iter().any(|o| o.key.as_str() == "saves" && !o.checked));

        let total_before = ui.get_clone_total_size().to_string();
        ui.invoke_clone_toggle("saves".into());
        assert!(
            clone_option_list(&ui)
                .iter()
                .any(|o| o.key.as_str() == "saves" && o.checked)
        );
        ui.invoke_clone_toggle("saves".into());
        assert_eq!(ui.get_clone_total_size().as_str(), total_before);

        ui.invoke_clone_confirm();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && !u.get_show_clone(),
            Duration::from_secs(20),
            "隔离模式真实克隆超时",
        );
        assert!(!busy());
        assert_eq!(
            rescan_calls.load(Ordering::SeqCst),
            rescan_before,
            "克隆成功应直接走 rescan_into/refresh_dl，不得触发 invoke_rescan 强制联网"
        );
        assert_eq!(ui.get_sel_name().as_str(), "InstIsoCopy");
        assert!(
            game_root_a
                .join("versions")
                .join("InstIsoCopy")
                .join("InstIsoCopy.json")
                .is_file()
        );
        assert!(
            game_root_a
                .join("versions")
                .join("InstIsoCopy")
                .join("mods")
                .join("alpha.jar")
                .is_file()
        );
        assert!(
            !game_root_a
                .join("versions")
                .join("InstIsoCopy")
                .join("saves")
                .exists()
        );

        // ===== 2. 真实后端：共享模式展示警告且无共享可选项，成功后选中新名 =====
        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        assert!(!settings::Settings::load().version_isolation);

        ui.invoke_select_version("InstSrc".into());
        ui.invoke_open_clone();
        assert!(!ui.get_clone_isolated());
        ui.set_clone_target("InstSharedCopy".into());
        ui.invoke_clone_preview();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && u.get_clone_phase().as_str() == "ready",
            Duration::from_secs(15),
            "共享模式真实预览超时",
        );
        assert!(clone_option_list(&ui).is_empty(), "共享模式不应提供共享资源勾选");
        assert!(
            !clone_warning_list(&ui).is_empty(),
            "共享模式必须展示共享目录警告"
        );
        ui.invoke_clone_confirm();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && !u.get_show_clone(),
            Duration::from_secs(20),
            "共享模式真实克隆超时",
        );
        assert_eq!(ui.get_sel_name().as_str(), "InstSharedCopy");

        ui.set_cfg_isolation(true);
        ui.invoke_cfg_changed();
        assert!(settings::Settings::load().version_isolation);
        ui.invoke_select_version("InstSrc".into());

        // ===== 3. 真实后端：失败（重名）与 Changed（预览后源改动）均保持原选择 =====
        ui.invoke_open_clone();
        ui.set_clone_target("InstIsoCopy".into());
        ui.set_show_error(false);
        ui.invoke_clone_preview();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && !u.get_clone_error().is_empty(),
            Duration::from_secs(15),
            "重名预览失败返回超时",
        );
        assert_eq!(ui.get_clone_phase().as_str(), "idle");
        assert_eq!(ui.get_sel_name().as_str(), "InstSrc");

        ui.set_clone_target("InstChangedCopy".into());
        ui.invoke_clone_preview();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && u.get_clone_phase().as_str() == "ready",
            Duration::from_secs(15),
            "Changed 场景预览超时",
        );
        // 预览完成后改写源 Mod，触发 CloneError::Changed
        write_test_jar(
            &game_root_a
                .join("versions")
                .join("InstSrc")
                .join("mods")
                .join("alpha.jar"),
            "alpha",
            "AlphaModMutated",
            "1.0.1",
        );
        ui.set_show_error(false);
        ui.invoke_clone_confirm();
        wait_until(
            &ui,
            |u| !u.get_clone_busy() && u.get_clone_phase().as_str() == "idle",
            Duration::from_secs(15),
            "Changed 场景返回超时",
        );
        assert!(
            ui.get_clone_error().contains("重新预览"),
            "CloneError::Changed 必须废弃计划并提示重新预览"
        );
        assert!(!ui.get_show_error(), "Changed 不应按未预期崩溃弹错误框");
        assert_eq!(ui.get_sel_name().as_str(), "InstSrc");
        ui.invoke_clone_confirm();
        assert!(!ui.get_clone_busy());
        ui.invoke_clone_cancel();
        assert!(!ui.get_show_clone());

        // ===== 4. 真实入口：改名、切选择、切根、移除活动根、切隔离均废弃旧预览并阻止确认 =====
        {
            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(|root, src, tgt, iso, _| {
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 1024,
                        items: vec![CloneItem {
                            key: "mods".into(),
                            label: "模组".into(),
                            files: 1,
                            bytes: 512,
                            selected: true,
                        }],
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(|_, _, _| panic!("失效计划绝不能进入 clone_version")),
            });

            // 4a. 改名立即废弃旧预览（edited 回调 + 直接修改属性后确认重验）
            ui.invoke_open_clone();
            ui.set_clone_target("EditOld".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4a 预览超时",
            );
            ui.invoke_clone_target_edited("EditNew".into());
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(clone_option_list(&ui).is_empty());
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());

            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4a-2 预览超时",
            );
            ui.set_clone_target("EditDirect".into());
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());
            assert_eq!(ui.get_clone_phase().as_str(), "idle");

            // 4b. 真实 home::on_select_version 切选择废弃旧预览
            ui.set_clone_target("SwitchSelCopy".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4b 预览超时",
            );
            ui.invoke_select_version("InstSibling".into());
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(ui.get_clone_error().contains("已变更"));
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());
            ui.invoke_select_version("InstSrc".into());

            // 4c. 真实 home::on_switch_root 切游戏根废弃旧预览并阻止确认
            ui.invoke_open_clone();
            ui.set_clone_target("SwitchRootCopy".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4c 预览超时",
            );
            ui.invoke_switch_root("r_b".into());
            assert!(path_eq(&paths::game_dir(), &game_root_b));
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(ui.get_clone_error().contains("已变更"));
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());
            ui.invoke_switch_root("r_a".into());
            assert!(path_eq(&paths::game_dir(), &game_root_a));
            ui.invoke_select_version("InstSrc".into());

            // 4d. 真实 settings::on_remove_root 移除活动根废弃旧预览并阻止确认
            ui.invoke_open_clone();
            ui.set_clone_target("RemoveRootCopy".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4d 预览超时",
            );
            ui.invoke_remove_root("r_a".into());
            assert!(path_eq(&paths::game_dir(), &game_root_b));
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(ui.get_clone_error().contains("已变更"));
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());
            configure_two_roots(&game_root_a, &game_root_b, true);
            {
                let mut s = state.borrow_mut();
                s.sel = None;
                rescan_into(&ui, &mut s);
                refresh_dl(&ui, &s);
            }
            ui.invoke_select_version("InstSrc".into());

            // 4e. 真实 settings::on_cfg_changed 切换隔离设置废弃旧预览并阻止确认
            ui.invoke_open_clone();
            ui.set_clone_target("SwitchIsoCopy".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4e 预览超时",
            );
            ui.set_cfg_isolation(false);
            ui.invoke_cfg_changed();
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(ui.get_clone_error().contains("已变更"));
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());
            ui.set_cfg_isolation(true);
            ui.invoke_cfg_changed();
            ui.invoke_clone_cancel();
        }

        // ===== 5. 预览中：进度轮询、防双击、取消等待工作线程收尾、过期迟到回调丢弃 =====
        {
            let plan_calls = Arc::new(AtomicUsize::new(0));
            let plan_calls_bg = Arc::clone(&plan_calls);
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(move |root, src, tgt, iso, prog| {
                    let n = plan_calls_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    prog.set_label("扫描源目录");
                    prog.add_total_bytes(1000);
                    prog.add_bytes(400);
                    if n == 1 {
                        if let Some(tx) = entered_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = release_rx.lock().unwrap().recv();
                        if prog.cancelled() {
                            return Err(CloneError::Cancelled);
                        }
                    }
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 512,
                        items: Vec::new(),
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(|_, _, _| Ok(())),
            });

            ui.invoke_open_clone();
            ui.set_clone_target("PreviewCancelTarget".into());
            ui.invoke_clone_preview();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("预览线程未进入");
            assert!(busy());
            assert!(ui.get_clone_busy());
            assert!(install_slot().lock().unwrap().is_none());
            assert!(res_slot().lock().unwrap().is_none());

            wait_until(
                &ui,
                |u| u.get_clone_progress_text().contains("扫描源目录"),
                Duration::from_secs(5),
                "预览阶段进度未轮询到 UI",
            );

            ui.invoke_clone_preview();
            ui.invoke_clone_confirm();
            assert_eq!(plan_calls.load(Ordering::SeqCst), 1, "预览中双击不得重复调用");

            ui.set_show_error(false);
            clear_toast(&ui);
            ui.invoke_clone_cancel();
            assert!(ui.get_clone_cancelling());
            assert!(busy(), "工作线程未退出前不得提前释放 busy");
            assert!(ui.get_clone_busy());
            release_tx.send(()).unwrap();

            wait_until(
                &ui,
                |u| !u.get_clone_busy(),
                Duration::from_secs(10),
                "预览取消后未释放忙态",
            );
            assert!(!busy());
            assert!(!ui.get_clone_cancelling());
            assert!(!ui.get_show_error(), "Cancelled 不得弹错误框");
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            ui.invoke_clone_cancel();
        }

        // 5b. 迟到预览回调：切换选择后晚返回的结果不得覆盖新界面
        {
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(move |root, src, tgt, iso, _| {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 2048,
                        items: Vec::new(),
                        warnings: vec!["迟到警告".into()],
                    })
                }),
                exec: Arc::new(|_, _, _| Ok(())),
            });

            ui.invoke_select_version("InstSrc".into());
            ui.invoke_open_clone();
            ui.set_clone_target("LateTarget".into());
            ui.invoke_clone_preview();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("迟到预览线程未进入");

            ui.invoke_select_version("InstSibling".into());
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_clone_busy(),
                Duration::from_secs(10),
                "迟到预览回调未结束",
            );
            assert_ne!(ui.get_clone_phase().as_str(), "ready", "迟到回调不得落盘 ready");
            assert!(clone_warning_list(&ui).is_empty(), "迟到回调不得覆盖新界面");
            ui.invoke_clone_cancel();
            ui.invoke_select_version("InstSrc".into());
        }

        // ===== 6. 克隆执行中：进度、双击、启动/关闭/自更新保护、逐项清 toast 正向 G03/G04/G07 互斥、取消等待收尾 =====
        {
            // 先在空闲态准备真实可更新的 G07 Mod 候选，确保后续 mod_batch_update 真正抵达克隆互斥分支
            let _mods_recover_init = crate::ui::mods::set_test_recover_hook(|_| Ok(()));
            let _mods_check_hook = crate::ui::mods::set_test_check_hook(|_, _, _, inputs| {
                inputs
                    .into_iter()
                    .map(|_| crate::mc::mods::updates::Row {
                        project_id: Some("proj-alpha".into()),
                        current: "1.0.1".into(),
                        status: crate::mc::mods::updates::Status::Available {
                            version_id: "ver-alpha-2".into(),
                            version: "2.0.0".into(),
                        },
                    })
                    .collect()
            });
            crate::ui::mods::enter(&ui);
            wait_until(
                &ui,
                |_| !crate::ui::mods::test_is_scanning(),
                Duration::from_secs(10),
                "G07 预扫描超时",
            );
            assert!(
                !crate::ui::mods::test_recover_pending(),
                "空闲态预扫描不应残留 recover_pending"
            );
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 1,
                Duration::from_secs(10),
                "G07 预检查更新超时",
            );
            ui.invoke_mod_select(0);
            assert_eq!(ui.get_mod_batch_pick_count(), 1, "应已选中 1 个真实可更新候选");
            drop(_mods_check_hook);
            drop(_mods_recover_init);

            let exec_calls = Arc::new(AtomicUsize::new(0));
            let exec_calls_bg = Arc::clone(&exec_calls);
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(|root, src, tgt, iso, _| {
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 4096,
                        items: Vec::new(),
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(move |_, _, prog| {
                    exec_calls_bg.fetch_add(1, Ordering::SeqCst);
                    prog.set_label("复制客户端文件");
                    prog.add_total_bytes(4096);
                    prog.add_bytes(2048);
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    if prog.cancelled() {
                        Err(CloneError::Cancelled)
                    } else {
                        Ok(())
                    }
                }),
            });

            ui.invoke_open_clone();
            ui.set_clone_target("ExecBusyTarget".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "6 预览超时",
            );
            ui.invoke_clone_confirm();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("复制线程未进入");

            assert!(busy());
            assert!(ui.get_clone_busy());
            assert!(install_slot().lock().unwrap().is_none(), "克隆不得占安装槽");
            assert!(res_slot().lock().unwrap().is_none(), "克隆不得占资源槽");

            // 进度轮询
            wait_until(
                &ui,
                |u| {
                    u.get_clone_progress() > 0.4
                        && u.get_clone_progress_text().contains("复制客户端文件")
                },
                Duration::from_secs(5),
                "复制进度未轮询到 UI",
            );

            // 双击确认
            clear_toast(&ui);
            ui.invoke_clone_confirm();
            assert_eq!(exec_calls.load(Ordering::SeqCst), 1, "克隆中双击不得重复提交");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 启动保护
            clear_toast(&ui);
            ui.set_log_text(SharedString::from("clone-steady-log"));
            ui.set_launching(false);
            ui.invoke_launch();
            assert!(!ui.get_launching(), "克隆期间不得启动游戏");
            assert_eq!(ui.get_log_text().as_str(), "clone-steady-log");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 自绘关闭、Alt+F4 与启动器安装更新保护
            clear_toast(&ui);
            ui.invoke_quit();
            assert!(ui.get_clone_busy());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("关闭启动器"));

            clear_toast(&ui);
            assert!(matches!(
                crate::window_state::handle_close_request(&ui),
                slint::CloseRequestResponse::KeepWindowShown
            ));
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("关闭启动器"));

            clear_toast(&ui);
            ui.invoke_install_update();
            assert!(!ui.get_update_busy(), "克隆期间不得安装启动器更新");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 真实切根、移除活动根与切隔离保护
            clear_toast(&ui);
            ui.invoke_switch_root("r_b".into());
            assert!(path_eq(&paths::game_dir(), &game_root_a));
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            clear_toast(&ui);
            ui.invoke_remove_root("r_a".into());
            assert!(path_eq(&paths::game_dir(), &game_root_a));
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            clear_toast(&ui);
            ui.set_cfg_isolation(false);
            ui.invoke_cfg_changed();
            assert!(ui.get_cfg_isolation(), "克隆期间不得切换版本隔离");
            assert!(settings::Settings::load().version_isolation);
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 正向互斥 G04（删除 & 重命名 & 改备注），逐项清空 toast 验证
            clear_toast(&ui);
            ui.invoke_prepare_delete();
            assert!(!ui.get_show_del());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            clear_toast(&ui);
            ui.set_edit_note(false);
            ui.set_edit_value("InstSrcRenamed".into());
            ui.set_show_edit(true);
            ui.invoke_edit_confirm();
            assert!(!ui.get_show_edit());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));
            assert!(!game_root_a.join("versions").join("InstSrcRenamed").exists());

            clear_toast(&ui);
            ui.set_edit_note(true);
            ui.set_edit_value("BlockedNote".into());
            ui.set_show_edit(true);
            ui.invoke_edit_confirm();
            assert!(!ui.get_show_edit());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 正向互斥 G03（缺件重检 / 重试，每次分别清空 toast 防止沿用旧文案）
            super::super::missing::open_target(
                &ui,
                MissingTarget {
                    game_root: game_root_a.clone(),
                    name: "InstSrc".into(),
                    isolated: true,
                },
            );
            clear_toast(&ui);
            ui.invoke_recheck_pack_missing();
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            clear_toast(&ui);
            ui.invoke_retry_pack_missing();
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));
            assert!(!ui.get_install_busy());
            ui.set_show_pack_missing(false);

            // 正向互斥 G07：先在无 recover_pending 且具备可更新候选时验证真实 mod_batch_update / toggle / lock 被克隆互斥拒绝
            clear_toast(&ui);
            ui.invoke_mod_batch_update();
            assert!(!ui.get_mod_batch_busy());
            assert!(!ui.get_show_mod_batch());
            assert!(
                ui.get_show_toast() && ui.get_toast_text().contains("克隆"),
                "具备有效候选时 mod_batch_update 必须因克隆互斥被拒绝，实际 toast={}",
                ui.get_toast_text()
            );

            clear_toast(&ui);
            ui.invoke_mod_toggle(0);
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));
            assert!(
                game_root_a
                    .join("versions")
                    .join("InstSrc")
                    .join("mods")
                    .join("alpha.jar")
                    .is_file(),
                "克隆期间不得禁用 Mod"
            );

            clear_toast(&ui);
            ui.invoke_mod_toggle_lock(0);
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 再验证克隆工作期间 G07 自动恢复走 cross_module_conflict 被跳过（条件等待扫描完成）
            let recover_calls = Arc::new(AtomicUsize::new(0));
            let recover_bg = Arc::clone(&recover_calls);
            let _mods_guard = crate::ui::mods::set_test_recover_hook(move |_| {
                recover_bg.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            crate::ui::mods::enter(&ui);
            wait_until(
                &ui,
                |_| !crate::ui::mods::test_is_scanning(),
                Duration::from_secs(10),
                "克隆中 G07 扫描完成等待超时",
            );
            assert_eq!(
                recover_calls.load(Ordering::SeqCst),
                0,
                "克隆工作期间 G07 自动恢复必须被 cross_module_conflict 阻断"
            );
            assert!(
                crate::ui::mods::test_recover_pending(),
                "冲突跳过的 G07 自动恢复应保持 recover_pending"
            );

            // 正向互斥：安装 & 修复
            clear_toast(&ui);
            ui.invoke_open_install("1.21.1".into());
            assert!(!ui.get_show_install());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            clear_toast(&ui);
            ui.invoke_repair_version();
            assert!(!ui.get_install_busy());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));

            // 取消复制：等待工作线程收尾后释放忙态，保持原选择，不弹错误框
            ui.set_show_error(false);
            clear_toast(&ui);
            ui.invoke_clone_cancel();
            assert!(ui.get_clone_cancelling());
            assert!(busy(), "取消后工作线程未退出前必须保持 busy");
            release_tx.send(()).unwrap();

            wait_until(
                &ui,
                |u| !u.get_clone_busy() && !u.get_show_clone(),
                Duration::from_secs(10),
                "克隆取消后未释放忙态",
            );
            assert!(!busy());
            assert!(!ui.get_show_error());
            assert_eq!(ui.get_sel_name().as_str(), "InstSrc");
            assert!(matches!(
                crate::window_state::handle_close_request(&ui),
                slint::CloseRequestResponse::HideWindow
            ));
        }

        // ===== 7. 执行失败弹错误、已发布后收到取消仍成功、执行期间切选择后成功不劫持当前选择 =====
        {
            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(|root, src, tgt, iso, _| {
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 1024,
                        items: Vec::new(),
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(|_, _, _| Err(CloneError::Failed("磁盘空间不足".into()))),
            });

            ui.invoke_open_clone();
            ui.set_clone_target("FailCopy".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "7a 预览超时",
            );
            ui.set_show_error(false);
            ui.invoke_clone_confirm();
            wait_until(
                &ui,
                |u| !u.get_clone_busy() && u.get_show_error(),
                Duration::from_secs(10),
                "7a 失败应弹出错误弹窗",
            );
            assert!(ui.get_clone_error().contains("磁盘空间不足"));
            assert_eq!(ui.get_sel_name().as_str(), "InstSrc");
            ui.set_show_error(false);
            ui.invoke_clone_cancel();
        }

        // 7b. 已发布后收到取消仍返回 Ok(()) 按成功处理
        {
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));
            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(|root, src, tgt, iso, _| {
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 1024,
                        items: Vec::new(),
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(move |plan, _, _| {
                    create_test_instance(&plan.game_root, &plan.target);
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(())
                }),
            });

            ui.invoke_open_clone();
            ui.set_clone_target("PublishedBeforeCancel".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "7b 预览超时",
            );
            ui.invoke_clone_confirm();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("7b 复制线程未进入");
            ui.invoke_clone_cancel();
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_clone_busy() && !u.get_show_clone(),
                Duration::from_secs(10),
                "7b 已发布后取消应按成功结束",
            );
            assert_eq!(ui.get_sel_name().as_str(), "PublishedBeforeCancel");
            ui.invoke_select_version("InstSrc".into());
        }

        // 7c. 克隆执行途中用户切换到其他版本：成功完成后刷新列表但保留当前选择，不强制选回副本
        {
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));
            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(|root, src, tgt, iso, _| {
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 1024,
                        items: Vec::new(),
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(move |plan, _, _| {
                    create_test_instance(&plan.game_root, &plan.target);
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(())
                }),
            });

            ui.invoke_open_clone();
            ui.set_clone_target("LateFinishKeepSel".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "7c 预览超时",
            );
            ui.invoke_clone_confirm();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("7c 复制线程未进入");

            // 克隆途中切选 InstSibling
            ui.invoke_select_version("InstSibling".into());
            assert_eq!(ui.get_sel_name().as_str(), "InstSibling");
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_clone_busy() && !u.get_show_clone(),
                Duration::from_secs(10),
                "7c 克隆完成超时",
            );
            assert_eq!(
                ui.get_sel_name().as_str(),
                "InstSibling",
                "执行期间切选择后，迟到成功回调必须保留当前选择而非强切副本"
            );
            assert!(
                state
                    .borrow()
                    .versions
                    .iter()
                    .any(|v| v.name == "LateFinishKeepSel"),
                "新副本应已刷入版本列表"
            );
            ui.invoke_select_version("InstSrc".into());
        }

        // ===== 8. 反向互斥：G03 / G04 / G07 / 运行与启动中游戏 / 安装与资源槽 / 启动器自更新 =====
        // 8a. G04 Delete 占用
        clear_toast(&ui);
        let del_gen = super::super::missing::try_begin_delete(&game_root_a, "InstSrc").unwrap();
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "G04 删除中应阻止打开克隆");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("删除"));
        super::super::missing::end_delete(Some(&ui), &game_root_a, "InstSrc", del_gen);

        // 8b. G03 Missing 占用（同实例 + 共享模式兄弟实例）
        clear_toast(&ui);
        let mis_gen = super::super::missing::try_begin_recheck_for_test(&game_root_a, "InstSrc");
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "G03 缺件处理中应阻止克隆同实例");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("缺失文件"));
        super::super::missing::end_test_op(&game_root_a, "InstSrc", mis_gen);

        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        clear_toast(&ui);
        let sib_mis_gen =
            super::super::missing::try_begin_recheck_for_test(&game_root_a, "InstSibling");
        ui.invoke_open_clone();
        assert!(
            !ui.get_show_clone(),
            "共享模式下兄弟实例 G03 缺件处理必须通过 busy_reason_sharing_mods 阻止克隆"
        );
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("缺失文件"));
        super::super::missing::end_test_op(&game_root_a, "InstSibling", sib_mis_gen);

        // 8c. G07 更新 / 撤销 / 恢复（共享模式兄弟实例）
        for phase in [0u8, 1u8, 2u8] {
            clear_toast(&ui);
            let batch_gen = crate::ui::mods::begin_batch_for_test(
                &game_root_a,
                "InstSibling",
                &game_root_a.join("mods"),
                phase,
            );
            ui.invoke_open_clone();
            assert!(
                !ui.get_show_clone(),
                "共享模式下 G07 批量阶段 {phase} 必须阻止克隆"
            );
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("批量更新"));
            crate::ui::mods::end_batch_for_test(batch_gen);
        }

        // 8d. 共享模式下兄弟实例运行中 & 启动中
        clear_toast(&ui);
        ui.set_game_running(true);
        ui.set_game_ver("InstSibling".into());
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "共享模式下兄弟实例运行中应阻止克隆");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("运行"));
        ui.set_game_running(false);
        ui.set_game_ver(SharedString::default());

        ui.set_cfg_isolation(true);
        ui.invoke_cfg_changed();

        clear_toast(&ui);
        ui.set_launching(true);
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "游戏启动中应阻止克隆");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("启动"));
        ui.set_launching(false);

        // 8e. 安装槽、资源下载槽及启动器更新下载/安装占用
        clear_toast(&ui);
        let (_p1, _) = DownloadSlot::Install.start(&ui, "1.21.1", "测试", "测试");
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "安装槽占用时应阻止克隆");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("安装"));
        DownloadSlot::Install.finish(&ui);

        clear_toast(&ui);
        let (_p2, _) = DownloadSlot::Resource.start(&ui, "mod.jar", "测试", "测试");
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "资源槽占用时应阻止克隆");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("资源下载"));
        DownloadSlot::Resource.finish(&ui);

        for status in ["downloading", "installing"] {
            clear_toast(&ui);
            ui.set_update_busy(true);
            ui.set_update_status(SharedString::from(status));
            ui.invoke_open_clone();
            assert!(!ui.get_show_clone(), "启动器更新 {status} 中应阻止克隆");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("更新"));
        }
        ui.set_update_busy(false);
        ui.set_update_status(SharedString::default());

        // 8f. 预览就绪态不长期占锁，确认前外部进入冲突时必须拒绝并废弃计划
        {
            let _hook = CloneHookGuard::set(TestCloneHooks {
                plan: Arc::new(|root, src, tgt, iso, _| {
                    Ok(FakeClonePlan {
                        game_root: root.to_path_buf(),
                        source: src.to_owned(),
                        target: tgt.to_owned(),
                        isolated: iso,
                        required_bytes: 512,
                        items: Vec::new(),
                        warnings: Vec::new(),
                    })
                }),
                exec: Arc::new(|_, _, _| panic!("存在反向冲突时不得执行 clone_version")),
            });
            ui.invoke_open_clone();
            ui.set_clone_target("ConflictOnConfirm".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(10),
                "8f 预览超时",
            );
            assert!(!busy(), "就绪态不得占锁");
            clear_toast(&ui);
            let batch_gen = crate::ui::mods::begin_batch_for_test(
                &game_root_a,
                "InstSrc",
                &game_root_a.join("versions").join("InstSrc").join("mods"),
                0,
            );
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy());
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("批量更新"));
            crate::ui::mods::end_batch_for_test(batch_gen);
            ui.invoke_clone_cancel();
        }

        reset_test_state();
        super::super::saves::reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
