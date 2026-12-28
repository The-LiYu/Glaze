//! Mod 管理页 - 辅助二分排错（G12）
//!
//! 严格通过冻结核心接口 `crate::mc::install::bisect` 驱动分组预览、事务会话、每轮应用、
//! 人工反馈恢复、结束与异常恢复：
//! - UI 桥接层不构造任何内部文件操作、不计算依赖分组、不自行推断下一轮、不启动或终止游戏；
//! - 全局互斥锁 `ACTIVE_BISECT` 贯穿所有后台工作线程、整个活跃会话（含 `Ready` / `AwaitingFeedback`）
//!   以及 `RecoveryRequired`；
//! - 任何操作代次、上下文切换或关闭取消均推进单调代次，拒绝迟到回调与 ABA 重放；
//! - 写入/意图之后出现任何错误均保留 `Session` 可达并进入 `RecoveryRequired` 保持锁定；
//!   仅在无运行中 worker 的 `RecoveryRequired` 且经用户显式确认后才允许 `exit_with_record_allowed()`
//!   放行退出并保留恢复记录，其余常规操作持续阻断。

use crate::mc::install::bisect::{
    self as backend, Feedback, GroupView, Phase, Plan, RecoveryId, RoundPreview, RoundView,
    Session, Target, View,
};
use crate::prelude::*;
use crate::ui::version::missing::BusyReason;
use crate::BisectGroupItem;
use std::sync::Arc;

const POLL_INTERVAL_MS: u64 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveStage {
    StartupDiscovering,
    Previewing,
    Beginning,
    Ready,
    Applying,
    AwaitingFeedback,
    FeedbackRestoring,
    Finishing,
    Recovering,
    RecoveryRequired,
}

impl ActiveStage {
    fn is_cancellable_worker(self) -> bool {
        matches!(self, Self::Previewing | Self::Beginning | Self::Applying)
    }

    fn busy_text(self, target_label: &str) -> String {
        let target = if target_label.trim().is_empty() {
            String::new()
        } else {
            format!("「{}」", target_label.trim())
        };
        match self {
            Self::StartupDiscovering => {
                "正在检查未完成的辅助排错事务，请等待检查完成后再操作".to_string()
            }
            Self::Previewing => {
                format!("正在分析{target}的辅助排错依赖分组，请等待完成或取消后再操作")
            }
            Self::Beginning => {
                format!("正在启动{target}的辅助排错会话，请等待完成或取消后再操作")
            }
            Self::Ready => {
                format!("{target}正在进行辅助排错会话，请先结束并恢复后再执行其他操作")
            }
            Self::Applying => {
                format!("正在应用{target}本轮辅助排错分组，请等待完成或取消后再操作")
            }
            Self::AwaitingFeedback => {
                format!("{target}辅助排错正在等待外部测试反馈，请先完成反馈或取消恢复后再操作")
            }
            Self::FeedbackRestoring => {
                format!("正在记录反馈并恢复{target}的 Mod 原始状态，请等待恢复完成后再操作")
            }
            Self::Finishing => {
                format!("正在恢复{target}的 Mod 原始状态并结束排错，请等待完成后再操作")
            }
            Self::Recovering => {
                format!("正在恢复{target}未完成的辅助排错事务，请等待恢复完成后再操作")
            }
            Self::RecoveryRequired => {
                format!("{target}存在待恢复的辅助排错事务，请先完成恢复后再执行其他操作")
            }
        }
    }
}

#[derive(Clone)]
struct ActiveBisect {
    op_gen: u64,
    stage: ActiveStage,
    worker_running: bool,
    target_label: String,
    progress: Option<net::Progress>,
    exit_with_record_confirmed: bool,
}

impl ActiveBisect {
    fn busy_text(&self) -> String {
        self.stage.busy_text(&self.target_label)
    }
}

#[cfg(test)]
struct FakePlan {
    view: View,
}

#[cfg(test)]
struct FakeSession {
    view: View,
}

#[cfg(test)]
struct FakeRoundPreview {
    view: RoundView,
}

enum PlanHandle {
    Real(Box<Plan>),
    #[cfg(test)]
    Fake(Box<FakePlan>),
}

impl PlanHandle {
    fn view(&self) -> View {
        match self {
            Self::Real(plan) => plan.view(),
            #[cfg(test)]
            Self::Fake(plan) => plan.view.clone(),
        }
    }
}

enum SessionHandle {
    Real(Box<Session>),
    #[cfg(test)]
    Fake(Box<FakeSession>),
}

impl SessionHandle {
    fn view(&self) -> View {
        match self {
            Self::Real(session) => session.view(),
            #[cfg(test)]
            Self::Fake(session) => session.view.clone(),
        }
    }
}

enum RoundPreviewHandle {
    Real(Box<RoundPreview>),
    #[cfg(test)]
    Fake(Box<FakeRoundPreview>),
}

impl RoundPreviewHandle {
    fn view(&self) -> RoundView {
        match self {
            Self::Real(round) => round.view(),
            #[cfg(test)]
            Self::Fake(round) => round.view.clone(),
        }
    }
}

#[derive(Clone, Debug)]
enum RecoveryIdHandle {
    Real(RecoveryId),
    #[cfg(test)]
    Fake(String),
}

struct RecoveryEntry {
    id: RecoveryIdHandle,
    view: View,
}

struct PendingPlan {
    plan_gen: u64,
    target: Target,
    plan: PlanHandle,
}

struct ActiveSessionState {
    session_gen: u64,
    target: Target,
    session: SessionHandle,
    pending_round: Option<RoundPreviewHandle>,
    active_round_id: u64,
}

struct BisectUiState {
    plan_gen: u64,
    session_gen: u64,
    active_op_gen: Option<u64>,
    pending_plan: Option<PendingPlan>,
    active_session: Option<ActiveSessionState>,
    pending_recoveries: Vec<RecoveryEntry>,
    startup_recovery_mode: bool,
    poll_timer: Option<slint::Timer>,
}

impl BisectUiState {
    const fn new() -> Self {
        Self {
            plan_gen: 0,
            session_gen: 0,
            active_op_gen: None,
            pending_plan: None,
            active_session: None,
            pending_recoveries: Vec::new(),
            startup_recovery_mode: false,
            poll_timer: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecoveryIdentity {
    /// 完整不透明 ID 的非脱敏标识（用于确认同一记录未变更）。
    exact_opaque: Option<String>,
    /// 同一事务日志在追加 RecoveryRequired 后仍稳定的明确标识（UUID / 显式 tx_id / 目录等）；
    /// 严禁使用 target_label 参与匹配。
    stable_journal_id: Option<String>,
}

static ACTIVE_BISECT: Mutex<Option<ActiveBisect>> = Mutex::new(None);
static BISECT_OP_GEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static BISECT_STATE: RefCell<BisectUiState> = const { RefCell::new(BisectUiState::new()) };
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
#[derive(Clone)]
struct TestBisectHooks {
    preview: Arc<dyn Fn(Target, &net::Progress) -> Result<FakePlan, String> + Send + Sync>,
    begin: Arc<dyn Fn(FakePlan, &net::Progress) -> Result<FakeSession, String> + Send + Sync>,
    next_round: Arc<dyn Fn(&FakeSession) -> Result<FakeRoundPreview, String> + Send + Sync>,
    apply_round: Arc<
        dyn Fn(&mut FakeSession, FakeRoundPreview, &net::Progress) -> Result<View, String>
            + Send
            + Sync,
    >,
    feedback:
        Arc<dyn Fn(&mut FakeSession, u64, Feedback) -> Result<View, String> + Send + Sync>,
    finish: Arc<dyn Fn(&mut FakeSession) -> Result<View, String> + Send + Sync>,
    discover: Arc<dyn Fn() -> Result<Vec<(String, View)>, String> + Send + Sync>,
    recover: Arc<dyn Fn(&str) -> Result<View, String> + Send + Sync>,
}

#[cfg(test)]
static TEST_BISECT_HOOK: Mutex<Option<TestBisectHooks>> = Mutex::new(None);

#[cfg(test)]
fn get_test_bisect_hook() -> Option<TestBisectHooks> {
    TEST_BISECT_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn next_op_gen() -> u64 {
    BISECT_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1
}

fn active_bisect() -> Option<ActiveBisect> {
    ACTIVE_BISECT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn try_begin_active(op: ActiveBisect) -> Result<(), String> {
    let mut guard = ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Err(existing.busy_text());
    }
    *guard = Some(op);
    Ok(())
}

fn set_active(op: ActiveBisect) {
    *ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner()) = Some(op);
}

fn clear_active_if(op_gen: u64) {
    let mut guard = ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = None;
    }
}

fn transition_active_to_recovery_if(op_gen: u64, target_label: String) {
    let mut guard = ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = Some(ActiveBisect {
            op_gen,
            stage: ActiveStage::RecoveryRequired,
            worker_running: false,
            target_label,
            progress: None,
            exit_with_record_confirmed: false,
        });
    }
}

/// 当前是否处于辅助排错工作线程、活跃会话（含等待反馈）或待恢复状态。
pub(crate) fn busy() -> bool {
    ACTIVE_BISECT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// 若辅助排错处于忙碌、活跃会话或待恢复状态，返回面向用户的中文提示。
pub(crate) fn busy_message_if_busy(u: &AppWindow) -> Option<String> {
    if let Some(op) = active_bisect() {
        return Some(op.busy_text());
    }
    if u.get_bisect_busy() {
        return Some("辅助排错进行中或存在待恢复事务，请先完成当前流程后再操作".to_string());
    }
    None
}

/// 仅当处于 `RecoveryRequired`、无任何运行中 worker 且用户已在弹窗内明确确认
/// 「保留恢复记录并退出」时返回 `true`；其余常规业务操作仍由 `busy()` 保持阻断。
pub(crate) fn exit_with_record_allowed() -> bool {
    let guard = ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().is_some_and(|op| {
        op.stage == ActiveStage::RecoveryRequired
            && !op.worker_running
            && op.exit_with_record_confirmed
    })
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    *ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *TEST_BISECT_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    BISECT_STATE.with_borrow_mut(|bs| {
        bs.plan_gen = 0;
        bs.session_gen = 0;
        bs.active_op_gen = None;
        bs.pending_plan = None;
        bs.active_session = None;
        bs.pending_recoveries.clear();
        bs.startup_recovery_mode = false;
        if let Some(t) = bs.poll_timer.take() {
            t.stop();
        }
    });
}

fn worker_is_running(u: &AppWindow) -> bool {
    active_bisect().is_some_and(|op| op.worker_running)
        || u.get_bisect_working()
        || BISECT_STATE.with_borrow(|bs| bs.active_op_gen.is_some())
}

fn path_eq(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn clone_target(t: &Target) -> Target {
    Target {
        game_root: t.game_root.clone(),
        version: t.version.clone(),
        isolated: t.isolated,
    }
}

fn targets_equal(a: &Target, b: &Target) -> bool {
    path_eq(&a.game_root, &b.game_root) && a.version == b.version && a.isolated == b.isolated
}

fn target_matches_current(u: &AppWindow, expected: &Target) -> bool {
    let cfg = settings::Settings::load();
    if cfg.load_error.is_some() {
        return false;
    }
    let cur = Target {
        game_root: paths::game_dir(),
        version: u.get_sel_name().to_string(),
        isolated: cfg.version_isolation,
    };
    targets_equal(&cur, expected)
}

fn manual_bisect_dir() -> PathBuf {
    paths::root().join("glaze").join("bisect")
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = false;
    for ch in raw.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | ' ') {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn sanitize_multiline(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    for ch in raw.chars() {
        if ch == '\r' {
            continue;
        }
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn display_path(path: &Path) -> String {
    sanitize_inline(&path.to_string_lossy(), 512)
}

fn scrub_for_log(text: &str) -> String {
    sanitize_inline(&crate::logging::scrub(text), 600)
}

fn feedback_from_code(code: i32) -> Option<Feedback> {
    match code {
        0 => Some(Feedback::Reproduced),
        1 => Some(Feedback::NotReproduced),
        2 => Some(Feedback::Inconclusive),
        _ => None,
    }
}

fn string_list_model(items: &[String], max_chars: usize) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|s| SharedString::from(sanitize_inline(s, max_chars)))
            .collect::<Vec<_>>(),
    ))
}

fn empty_strings() -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(Vec::<SharedString>::new()))
}

fn groups_model(groups: &[GroupView]) -> ModelRc<BisectGroupItem> {
    ModelRc::new(VecModel::from(
        groups
            .iter()
            .map(|g| BisectGroupItem {
                label: SharedString::from(sanitize_inline(&g.label, 200)),
                files: string_list_model(&g.files, 260),
            })
            .collect::<Vec<_>>(),
    ))
}

fn empty_groups() -> ModelRc<BisectGroupItem> {
    ModelRc::new(VecModel::from(Vec::<BisectGroupItem>::new()))
}

fn clear_round_ui(u: &AppWindow) {
    u.set_bisect_round_keep(empty_strings());
    u.set_bisect_round_disable(empty_strings());
    u.set_bisect_round_changed_files(empty_strings());
    u.set_bisect_round_warning(SharedString::default());
}

fn clear_progress_ui(u: &AppWindow) {
    u.set_bisect_progress(0.0);
    u.set_bisect_indeterminate(true);
    u.set_bisect_progress_text(SharedString::default());
}

fn reset_bisect_dialog_ui(u: &AppWindow) {
    clear_round_ui(u);
    clear_progress_ui(u);
    u.set_bisect_busy(false);
    u.set_bisect_working(false);
    u.set_bisect_cancelling(false);
    u.set_bisect_can_cancel(false);
    u.set_bisect_phase(SharedString::from("idle"));
    u.set_bisect_target_label(SharedString::default());
    u.set_bisect_isolated(true);
    u.set_bisect_can_execute(false);
    u.set_bisect_round_id(0);
    u.set_bisect_status(SharedString::default());
    u.set_bisect_error(SharedString::default());
    u.set_bisect_groups(empty_groups());
    u.set_bisect_candidates(empty_strings());
    u.set_bisect_history(empty_strings());
    u.set_bisect_changed_files(empty_strings());
    u.set_bisect_warnings(empty_strings());
    u.set_bisect_recovery_detail(SharedString::default());
    u.set_bisect_manual_path(SharedString::default());
    u.set_bisect_recovery_count(0);
}

fn fill_view_ui(u: &AppWindow, view: &View, isolated: bool) {
    if !view.target_label.trim().is_empty() {
        u.set_bisect_target_label(SharedString::from(sanitize_inline(&view.target_label, 240)));
    }
    u.set_bisect_isolated(isolated);
    u.set_bisect_can_execute(view.can_execute && isolated);
    u.set_bisect_round_id(view.round_id.min(i32::MAX as u64) as i32);
    u.set_bisect_status(SharedString::from(sanitize_inline(&view.status, 400)));
    u.set_bisect_groups(groups_model(&view.groups));
    u.set_bisect_candidates(string_list_model(&view.candidates, 280));
    u.set_bisect_history(string_list_model(&view.history, 360));
    u.set_bisect_changed_files(string_list_model(&view.changed_files, 320));
    u.set_bisect_warnings(string_list_model(&view.warnings, 400));
    u.set_bisect_recovery_detail(SharedString::from(sanitize_multiline(
        &view.recovery_detail,
        4000,
    )));
}

fn fill_round_ui(u: &AppWindow, round: &RoundView) {
    u.set_bisect_round_id(round.round_id.min(i32::MAX as u64) as i32);
    u.set_bisect_round_keep(string_list_model(&round.keep, 260));
    u.set_bisect_round_disable(string_list_model(&round.disable, 260));
    u.set_bisect_round_changed_files(string_list_model(&round.changed_files, 320));
    u.set_bisect_round_warning(SharedString::from(sanitize_inline(&round.warning, 400)));
}

fn format_progress_text(snap: &net::ProgressPayload, cancelling: bool) -> String {
    if cancelling {
        return "正在取消…".to_string();
    }
    let label = if snap.label.trim().is_empty() {
        "正在处理…"
    } else {
        snap.label.trim()
    };
    let mut parts = vec![sanitize_inline(label, 120)];
    if snap.files_total > 0 {
        parts.push(format!(
            "{} / {} 个文件",
            snap.files_done.min(snap.files_total),
            snap.files_total
        ));
    }
    if snap.bytes_total > 0 {
        parts.push(format!(
            "{} / {}",
            human_size(snap.bytes_done.min(snap.bytes_total)),
            human_size(snap.bytes_total)
        ));
    }
    parts.join(" · ")
}

fn apply_progress_snapshot(u: &AppWindow, prog: &net::Progress) {
    let cancelling = prog.cancelled();
    let snap = prog.snapshot(0);
    if cancelling && !u.get_bisect_cancelling() {
        u.set_bisect_cancelling(true);
        u.set_bisect_status(SharedString::from("已收到取消请求，等待后台任务安全收尾…"));
    }
    u.set_bisect_indeterminate(cancelling || snap.percent.is_none());
    u.set_bisect_progress(
        snap.percent
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0),
    );
    u.set_bisect_progress_text(SharedString::from(format_progress_text(&snap, cancelling)));
}

fn stop_poll_timer() {
    BISECT_STATE.with_borrow_mut(|bs| {
        if let Some(t) = bs.poll_timer.take() {
            t.stop();
        }
    });
}

fn start_poll_timer(u: &AppWindow, op_gen: u64, prog: net::Progress) {
    stop_poll_timer();
    apply_progress_snapshot(u, &prog);
    let weak = u.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(POLL_INTERVAL_MS),
        move || {
            let still_active = active_bisect().is_some_and(|op| op.op_gen == op_gen && op.worker_running);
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
    BISECT_STATE.with_borrow_mut(|bs| {
        bs.poll_timer = Some(timer);
    });
}

fn launcher_game_running_conflict(u: &AppWindow, action: &str) -> Option<String> {
    if u.get_launching() {
        return Some(format!("游戏正在启动中，请等待或结束后再{action}"));
    }
    if let Some(info) = mc::launch::game_info() {
        return Some(format!(
            "游戏「{}」正在运行，请先结束游戏后再{action}",
            info.version
        ));
    }
    if u.get_game_running() {
        return Some(format!("游戏正在运行中，请先结束游戏后再{action}"));
    }
    None
}

/// 正向互斥检查：开启只读预检或正式开始会话前，拦截所有冲突模块及在途任务。
fn forward_conflict(u: &AppWindow, target: &Target, action: &str) -> Option<String> {
    if let Some(msg) = busy_message_if_busy(u) {
        return Some(msg);
    }
    if let Some(msg) = launcher_game_running_conflict(u, action) {
        return Some(msg);
    }
    if u.get_del_busy() {
        return Some(format!("正在备份并删除版本，请等待完成后再{action}"));
    }
    let mods_dir = if target.isolated {
        target
            .game_root
            .join("versions")
            .join(&target.version)
            .join("mods")
    } else {
        target.game_root.join("mods")
    };
    if let Some(reason) = crate::ui::version::missing::busy_reason_sharing_mods(
        &target.game_root,
        &target.version,
        &mods_dir,
    ) {
        return Some(match reason {
            BusyReason::Delete => format!("「{}」正在删除，无法{action}", target.version),
            BusyReason::Missing => format!(
                "当前实例或共享目录正在补全或检测缺失文件，请等待完成或取消后再{action}"
            ),
        });
    }
    if let Some(msg) = super::busy_conflict_for_mods(&target.game_root, &target.version, target.isolated)
        .or_else(|| super::busy_conflict_for_instance(u, &target.game_root, &target.version))
    {
        return Some(msg);
    }
    if u.get_mod_batch_busy() {
        return Some(format!("正在执行 Mod 批量更新、撤销或恢复，请等待完成后再{action}"));
    }
    if u.get_mod_checking() {
        return Some(format!("正在检查 Mod 更新，请等待完成后再{action}"));
    }
    if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(u)
        .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
    {
        return Some(msg);
    }
    if u.get_exp_busy() {
        return Some(format!("正在导出整合包，请等待完成后再{action}"));
    }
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
    if crate::ui::update::is_installing(u) {
        return Some(format!("正在下载或安装启动器更新，请等待完成后再{action}"));
    }
    None
}

// ---------------------------------------------------------------------------
// 冻结核心适配层（测试时可注入假钩子以测竞态；默认直连真实 core）
// ---------------------------------------------------------------------------

fn run_preview(target: Target, prog: &net::Progress) -> Result<PlanHandle, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_bisect_hook() {
        return (hook.preview)(target, prog).map(|p| PlanHandle::Fake(Box::new(p)));
    }
    backend::preview(target, prog)
        .map(|p| PlanHandle::Real(Box::new(p)))
        .map_err(|e| e.to_string())
}

fn run_begin(plan: PlanHandle, prog: &net::Progress) -> Result<SessionHandle, String> {
    match plan {
        PlanHandle::Real(real) => backend::begin(*real, prog)
            .map(|s| SessionHandle::Real(Box::new(s)))
            .map_err(|e| e.to_string()),
        #[cfg(test)]
        PlanHandle::Fake(fake) => {
            if let Some(hook) = get_test_bisect_hook() {
                (hook.begin)(*fake, prog).map(|s| SessionHandle::Fake(Box::new(s)))
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

fn run_next_round(session: &SessionHandle) -> Result<RoundPreviewHandle, String> {
    match session {
        SessionHandle::Real(real) => backend::next_round(real)
            .map(|r| RoundPreviewHandle::Real(Box::new(r)))
            .map_err(|e| e.to_string()),
        #[cfg(test)]
        SessionHandle::Fake(fake) => {
            if let Some(hook) = get_test_bisect_hook() {
                (hook.next_round)(fake).map(|r| RoundPreviewHandle::Fake(Box::new(r)))
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

fn run_apply_round(
    session: &mut SessionHandle,
    round: RoundPreviewHandle,
    prog: &net::Progress,
) -> Result<View, String> {
    match (session, round) {
        (SessionHandle::Real(real_s), RoundPreviewHandle::Real(real_r)) => {
            backend::apply_round(real_s, *real_r, prog).map_err(|e| e.to_string())
        }
        #[cfg(test)]
        (SessionHandle::Fake(fake_s), RoundPreviewHandle::Fake(fake_r)) => {
            if let Some(hook) = get_test_bisect_hook() {
                (hook.apply_round)(fake_s, *fake_r, prog)
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
        #[cfg(test)]
        _ => Err("会话与轮次预览类型不匹配".to_string()),
    }
}

fn run_feedback(
    session: &mut SessionHandle,
    round_id: u64,
    answer: Feedback,
) -> Result<View, String> {
    match session {
        SessionHandle::Real(real) => {
            backend::feedback(real, round_id, answer).map_err(|e| e.to_string())
        }
        #[cfg(test)]
        SessionHandle::Fake(fake) => {
            if let Some(hook) = get_test_bisect_hook() {
                (hook.feedback)(fake, round_id, answer)
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

fn run_finish(session: &mut SessionHandle) -> Result<View, String> {
    match session {
        SessionHandle::Real(real) => backend::finish(real).map_err(|e| e.to_string()),
        #[cfg(test)]
        SessionHandle::Fake(fake) => {
            if let Some(hook) = get_test_bisect_hook() {
                (hook.finish)(fake)
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

fn run_discover() -> Result<Vec<RecoveryEntry>, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_bisect_hook() {
        return (hook.discover)().map(|list| {
            list.into_iter()
                .map(|(id, view)| RecoveryEntry {
                    id: RecoveryIdHandle::Fake(id),
                    view,
                })
                .collect()
        });
    }
    backend::discover()
        .map(|list| {
            list.into_iter()
                .map(|info| RecoveryEntry {
                    id: RecoveryIdHandle::Real(info.id),
                    view: info.view,
                })
                .collect()
        })
        .map_err(|e| e.to_string())
}

fn run_recover(id: &RecoveryIdHandle) -> Result<View, String> {
    match id {
        RecoveryIdHandle::Real(real) => backend::recover(real).map_err(|e| e.to_string()),
        #[cfg(test)]
        RecoveryIdHandle::Fake(fake) => {
            if let Some(hook) = get_test_bisect_hook() {
                (hook.recover)(fake)
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 后台线程异常退出守卫（非预检阶段异常中止时默认 fail-closed 进入 RecoveryRequired）
// ---------------------------------------------------------------------------

struct BisectWorkerGuard {
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    target_label: String,
    fail_closed_on_drop: bool,
    disarmed: bool,
}

impl BisectWorkerGuard {
    fn new(
        weak: slint::Weak<AppWindow>,
        op_gen: u64,
        target_label: String,
        fail_closed_on_drop: bool,
    ) -> Self {
        Self {
            weak,
            op_gen,
            target_label,
            fail_closed_on_drop,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for BisectWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let op_gen = self.op_gen;
        let fail_closed = self.fail_closed_on_drop;
        if fail_closed {
            transition_active_to_recovery_if(op_gen, self.target_label.clone());
        } else {
            clear_active_if(op_gen);
        }
        let weak = self.weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            BISECT_STATE.with_borrow_mut(|bs| {
                if bs.active_op_gen == Some(op_gen) {
                    bs.active_op_gen = None;
                    if let Some(t) = bs.poll_timer.take() {
                        t.stop();
                    }
                }
            });
            let Some(u) = weak.upgrade() else { return };
            clear_progress_ui(&u);
            u.set_bisect_working(false);
            u.set_bisect_cancelling(false);
            u.set_bisect_can_cancel(false);
            if fail_closed {
                u.set_bisect_busy(true);
                u.set_bisect_phase(SharedString::from("recovery"));
                u.set_bisect_manual_path(SharedString::from(display_path(&manual_bisect_dir())));
                if u.get_bisect_error().is_empty() {
                    u.set_bisect_error(SharedString::from(
                        "辅助排错后台任务异常中止，已保持锁定；请先重试恢复或检查恢复记录目录。",
                    ));
                }
                u.set_show_bisect(true);
            } else if !busy() {
                u.set_bisect_busy(false);
                u.set_bisect_phase(SharedString::from("error"));
                if u.get_bisect_error().is_empty() {
                    u.set_bisect_error(SharedString::from("辅助排错预检任务异常中止，请重试。"));
                }
            }
        });
    }
}

fn enter_recovery_ui(
    u: &AppWindow,
    op_gen: u64,
    target_label: String,
    view: Option<&View>,
    error_msg: Option<&str>,
    recovery_count: usize,
) {
    set_active(ActiveBisect {
        op_gen,
        stage: ActiveStage::RecoveryRequired,
        worker_running: false,
        target_label: target_label.clone(),
        progress: None,
        exit_with_record_confirmed: false,
    });
    clear_round_ui(u);
    clear_progress_ui(u);
    if let Some(v) = view {
        fill_view_ui(u, v, true);
    } else if !target_label.is_empty() {
        u.set_bisect_target_label(SharedString::from(sanitize_inline(&target_label, 240)));
    }
    u.set_bisect_busy(true);
    u.set_bisect_working(false);
    u.set_bisect_cancelling(false);
    u.set_bisect_can_cancel(false);
    u.set_bisect_phase(SharedString::from("recovery"));
    u.set_bisect_manual_path(SharedString::from(display_path(&manual_bisect_dir())));
    u.set_bisect_recovery_count(recovery_count.min(i32::MAX as usize) as i32);
    if let Some(err) = error_msg.filter(|s| !s.trim().is_empty()) {
        u.set_bisect_error(SharedString::from(sanitize_multiline(err, 1200)));
    } else {
        u.set_bisect_error(SharedString::default());
    }
    if u.get_bisect_status().is_empty() {
        u.set_bisect_status(SharedString::from(
            "存在未完成的排错事务或恢复异常，请确认外部游戏已关闭后点击「重试恢复」。",
        ));
    }
    u.set_show_bisect(true);
}

fn enter_finished_ui(u: &AppWindow, op_gen: u64, view: &View, isolated: bool) {
    clear_active_if(op_gen);
    clear_round_ui(u);
    clear_progress_ui(u);
    fill_view_ui(u, view, isolated);
    u.set_bisect_busy(false);
    u.set_bisect_working(false);
    u.set_bisect_cancelling(false);
    u.set_bisect_can_cancel(false);
    u.set_bisect_can_execute(false);
    u.set_bisect_error(SharedString::default());
    u.set_bisect_recovery_count(0);
    u.set_bisect_phase(SharedString::from("finished"));
    if u.get_bisect_status().is_empty() {
        u.set_bisect_status(SharedString::from(
            "全部 Mod 已恢复原状并完成核验；候选组合仅供参考，不宣称唯一根因。",
        ));
    }
}

/// 启动期遗留事务发现入口：必须在正常业务入口之前调用；异步线程安全。
/// - 扫描期间立即持有 `ACTIVE_BISECT` 阻止常规操作抢跑；
/// - 未发现遗留事务时自动释放锁且不弹窗；
/// - 发现遗留事务或发现过程出错时一律 fail-closed 进入 `RecoveryRequired` 并打开恢复弹窗。
pub(crate) fn startup_recovery(ui: &AppWindow) {
    let op_gen = next_op_gen();
    if try_begin_active(ActiveBisect {
        op_gen,
        stage: ActiveStage::StartupDiscovering,
        worker_running: true,
        target_label: String::new(),
        progress: None,
        exit_with_record_confirmed: false,
    })
    .is_err()
    {
        return;
    }

    BISECT_STATE.with_borrow_mut(|bs| {
        bs.plan_gen = bs.plan_gen.wrapping_add(1);
        bs.session_gen = bs.session_gen.wrapping_add(1);
        bs.active_op_gen = Some(op_gen);
        bs.pending_plan = None;
        bs.active_session = None;
        bs.pending_recoveries.clear();
        bs.startup_recovery_mode = true;
        if let Some(t) = bs.poll_timer.take() {
            t.stop();
        }
    });

    ui.set_bisect_busy(true);
    ui.set_bisect_working(true);
    ui.set_bisect_cancelling(false);
    ui.set_bisect_can_cancel(false);
    ui.set_bisect_phase(SharedString::from("discovering"));
    ui.set_bisect_status(SharedString::from("正在检查未完成的辅助排错事务…"));

    let weak = ui.as_weak();
    let spawned = std::thread::Builder::new()
        .name("glaze-bisect-discover".into())
        .spawn(move || {
            let mut guard = BisectWorkerGuard::new(weak.clone(), op_gen, String::new(), true);
            let res = run_discover();
            let _ = slint::invoke_from_event_loop(move || {
                guard.disarm();
                let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                        true
                    } else {
                        false
                    }
                });
                let Some(u) = weak.upgrade() else {
                    if matches!(&res, Ok(list) if list.is_empty()) {
                        clear_active_if(op_gen);
                    } else {
                        transition_active_to_recovery_if(op_gen, String::new());
                    }
                    return;
                };
                if !is_current {
                    return;
                }

                match res {
                    Ok(list) if list.is_empty() => {
                        BISECT_STATE.with_borrow_mut(|bs| {
                            bs.startup_recovery_mode = false;
                        });
                        clear_active_if(op_gen);
                        reset_bisect_dialog_ui(&u);
                        u.set_show_bisect(false);
                    }
                    Ok(list) => {
                        let count = list.len();
                        let first_view = list[0].view.clone();
                        let label = first_view.target_label.clone();
                        log_warn!(
                            "启动发现 {count} 条未完成的辅助排错事务（目标：{}），进入恢复模式",
                            scrub_for_log(&label)
                        );
                        BISECT_STATE.with_borrow_mut(|bs| {
                            bs.pending_recoveries = list;
                        });
                        enter_recovery_ui(&u, op_gen, label, Some(&first_view), None, count);
                    }
                    Err(err) => {
                        let safe = scrub_for_log(&err);
                        log_error!("启动检查辅助排错事务失败（fail-closed）：{safe}");
                        push_log(&u, &format!("[Glaze] 启动检查辅助排错事务失败：{safe}"));
                        BISECT_STATE.with_borrow_mut(|bs| {
                            bs.pending_recoveries.clear();
                        });
                        let msg = format!(
                            "启动检查未完成的辅助排错事务失败，已保守锁定常规操作：{err}"
                        );
                        enter_recovery_ui(&u, op_gen, String::new(), None, Some(&msg), 0);
                    }
                }
            });
        });

    if let Err(e) = spawned {
        let msg = format!(
            "无法启动辅助排错恢复检查线程，已保守锁定常规操作：{}",
            scrub_for_log(&e.to_string())
        );
        log_error!("{msg}");
        BISECT_STATE.with_borrow_mut(|bs| {
            if bs.active_op_gen == Some(op_gen) {
                bs.active_op_gen = None;
            }
        });
        enter_recovery_ui(ui, op_gen, String::new(), None, Some(&msg), 0);
    }
}

enum BeginWorkerOutcome {
    CancelledClean,
    PreSessionError(String),
    Ready {
        session: SessionHandle,
        view: Box<View>,
        round: RoundPreviewHandle,
    },
    Finished(Box<View>),
    Recovery {
        session: Option<SessionHandle>,
        view: Option<Box<View>>,
        recoveries: Vec<RecoveryEntry>,
        error: String,
    },
}

enum ApplyWorkerOutcome {
    Awaiting {
        session: SessionHandle,
        view: Box<View>,
        cancelled_late: bool,
    },
    Ready {
        session: SessionHandle,
        view: Box<View>,
        round: RoundPreviewHandle,
        cancelled_clean: bool,
    },
    Finished(Box<View>),
    Recovery {
        session: SessionHandle,
        view: Box<View>,
        error: String,
    },
}

enum FeedbackWorkerOutcome {
    Ready {
        session: SessionHandle,
        view: Box<View>,
        round: RoundPreviewHandle,
    },
    Finished(Box<View>),
    Recovery {
        session: SessionHandle,
        view: Box<View>,
        error: String,
    },
}

enum FinishWorkerOutcome {
    Finished(Box<View>),
    Recovery {
        session: SessionHandle,
        view: Box<View>,
        error: String,
    },
}

enum RecoverWorkerOutcome {
    AllCleared(Box<View>),
    MoreRemaining {
        recoveries: Vec<RecoveryEntry>,
    },
    NeedsConfirmation {
        recoveries: Vec<RecoveryEntry>,
        error: String,
    },
    Failed {
        recoveries: Vec<RecoveryEntry>,
        session: Option<ActiveSessionState>,
        view: Option<Box<View>>,
        error: String,
    },
}

enum NextRoundResolution {
    Ready {
        session: SessionHandle,
        view: Box<View>,
        round: RoundPreviewHandle,
    },
    Finished(Box<View>),
    Recovery {
        session: SessionHandle,
        view: Box<View>,
        error: String,
    },
}

fn is_next_round_finished_hint(err: &str, view: &View) -> bool {
    if matches!(view.phase, Phase::Finished) || view.groups.len() < 2 {
        return true;
    }
    let lower = err.to_ascii_lowercase();
    const HINTS: &[&str] = &[
        "finished",
        "no more round",
        "no next round",
        "cannot split",
        "single group",
        "single-group",
        "converged",
        "已结束",
        "已完成",
        "已收敛",
        "已终止",
        "不可拆分",
        "无法继续拆分",
        "无法拆分",
        "无需继续",
        "无需更多",
        "没有下一轮",
        "无下一轮",
        "没有更多轮",
        "无更多轮",
        "无可拆分",
        "没有可执行轮",
        "无可测试",
        "单个依赖组",
        "仅 1 个",
        "单组",
        "最小候选",
    ];
    HINTS.iter().any(|h| lower.contains(h) || err.contains(h))
}

fn ensure_finished_status(view: &mut View, detail_hint: &str) {
    if view.groups.len() == 1 {
        let base = sanitize_inline(&view.status, 240);
        if !base.contains("单") && !base.contains("无法继续拆分") && !base.contains("不可拆分") {
            view.status = if base.is_empty() {
                "所有启用 Mod 仅形成 1 个不可拆分的可靠依赖组，无法继续二分拆分；排错会话已正常结束并核验恢复。".to_string()
            } else {
                format!("{base}（仅 1 个不可拆分的可靠依赖组，无法继续拆分，排错会话已正常结束）")
            };
        }
    } else if view.status.trim().is_empty() {
        let hint = sanitize_inline(detail_hint, 200);
        view.status = if hint.is_empty() {
            "当前已无可继续拆分的轮次，全部 Mod 已恢复原状并完成核验。".to_string()
        } else {
            format!("{hint}；全部 Mod 已恢复原状并完成核验。")
        };
    }
}

fn finish_ready_session(
    mut session: SessionHandle,
    reason: &str,
    err_prefix: &str,
) -> NextRoundResolution {
    match run_finish(&mut session) {
        Ok(mut fv) if matches!(fv.phase, Phase::Finished) => {
            ensure_finished_status(&mut fv, reason);
            NextRoundResolution::Finished(Box::new(fv))
        }
        Ok(fv) => NextRoundResolution::Recovery {
            session,
            view: Box::new(fv),
            error: format!(
                "{err_prefix}后自动结束会话未进入完成态（原因：{reason}），已保持锁定，请重试恢复。"
            ),
        },
        Err(f_err) => {
            let v = session.view();
            NextRoundResolution::Recovery {
                session,
                view: Box::new(v),
                error: format!(
                    "{err_prefix}后自动结束会话失败（原提示：{reason}；结束失败：{f_err}），已保持锁定，请重试恢复。"
                ),
            }
        }
    }
}

fn resolve_next_round(
    session: SessionHandle,
    view: View,
    err_prefix: &str,
) -> NextRoundResolution {
    match run_next_round(&session) {
        Ok(round) => {
            if round.view().round_id > 0 {
                NextRoundResolution::Ready {
                    session,
                    view: Box::new(view),
                    round,
                }
            } else {
                finish_ready_session(
                    session,
                    "当前已无可继续执行的轮次，排错会话已正常结束并核验恢复。",
                    err_prefix,
                )
            }
        }
        Err(err) => {
            let v2 = session.view();
            if matches!(v2.phase, Phase::Finished) {
                let mut v2 = v2;
                ensure_finished_status(&mut v2, &err);
                NextRoundResolution::Finished(Box::new(v2))
            } else if matches!(v2.phase, Phase::Ready)
                && is_next_round_finished_hint(&err, &v2)
            {
                finish_ready_session(session, &err, err_prefix)
            } else {
                NextRoundResolution::Recovery {
                    session,
                    view: Box::new(v2),
                    error: format!("{err_prefix}：{err}"),
                }
            }
        }
    }
}

fn spawn_preview(u: &AppWindow, target: Target) {
    let op_gen = next_op_gen();
    let prog = net::Progress::new("正在只读分析启用 Mod 与可靠依赖分组…");
    let target_label = target.version.clone();
    if let Err(msg) = try_begin_active(ActiveBisect {
        op_gen,
        stage: ActiveStage::Previewing,
        worker_running: true,
        target_label: target_label.clone(),
        progress: Some(prog.clone()),
        exit_with_record_confirmed: false,
    }) {
        toast(u, &msg);
        return;
    }

    let preview_plan_gen = BISECT_STATE.with_borrow_mut(|bs| {
        bs.plan_gen = bs.plan_gen.wrapping_add(1);
        bs.pending_plan = None;
        bs.active_op_gen = Some(op_gen);
        bs.plan_gen
    });

    reset_bisect_dialog_ui(u);
    u.set_bisect_busy(true);
    u.set_bisect_working(true);
    u.set_bisect_cancelling(false);
    u.set_bisect_can_cancel(true);
    u.set_bisect_isolated(target.isolated);
    u.set_bisect_target_label(SharedString::from(sanitize_inline(&target_label, 240)));
    u.set_bisect_phase(SharedString::from("previewing"));
    u.set_bisect_status(SharedString::from(
        "正在离线只读分析实例加载器、启用 Mod 元数据与可靠依赖分组…",
    ));
    u.set_show_bisect(true);
    start_poll_timer(u, op_gen, prog.clone());

    let weak = u.as_weak();
    let target_bg = clone_target(&target);
    let spawned = std::thread::Builder::new()
        .name("glaze-bisect-preview".into())
        .spawn(move || {
            let mut guard = BisectWorkerGuard::new(weak.clone(), op_gen, target_label, false);
            let res = run_preview(clone_target(&target_bg), &prog);
            let _ = slint::invoke_from_event_loop(move || {
                guard.disarm();
                clear_active_if(op_gen);
                let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                        if let Some(t) = bs.poll_timer.take() {
                            t.stop();
                        }
                        true
                    } else {
                        false
                    }
                });
                let Some(u) = weak.upgrade() else { return };
                if !is_current {
                    drop(res);
                    return;
                }

                let was_cancelled = prog.cancelled() || u.get_bisect_cancelling();
                clear_progress_ui(&u);
                u.set_bisect_busy(false);
                u.set_bisect_working(false);
                u.set_bisect_cancelling(false);
                u.set_bisect_can_cancel(false);

                let same_gen = BISECT_STATE.with_borrow(|bs| bs.plan_gen == preview_plan_gen);
                let same_ctx = same_gen && u.get_show_bisect() && target_matches_current(&u, &target_bg);

                if was_cancelled {
                    drop(res);
                    BISECT_STATE.with_borrow_mut(|bs| {
                        bs.plan_gen = bs.plan_gen.wrapping_add(1);
                        bs.pending_plan = None;
                    });
                    reset_bisect_dialog_ui(&u);
                    u.set_show_bisect(false);
                    toast(&u, "已取消辅助排错预检");
                    return;
                }

                if !same_ctx {
                    drop(res);
                    u.set_bisect_phase(SharedString::from("error"));
                    u.set_bisect_error(SharedString::from(
                        "当前实例、游戏目录或隔离设置已变化，旧预检结果已丢弃，请关闭后重新进入。",
                    ));
                    return;
                }

                match res {
                    Ok(plan) => {
                        let view = plan.view();
                        let single_group = view.groups.len() == 1;
                        let can_exec =
                            view.can_execute && target_bg.isolated && view.groups.len() >= 2;
                        fill_view_ui(&u, &view, target_bg.isolated);
                        u.set_bisect_can_execute(can_exec);
                        u.set_bisect_error(SharedString::default());
                        u.set_bisect_phase(SharedString::from("preview"));
                        if single_group && target_bg.isolated {
                            u.set_bisect_status(SharedString::from(
                                "所有启用 Mod 仅形成 1 个不可拆分的可靠依赖组，无法继续二分拆分，无需创建排错事务。",
                            ));
                        } else if u.get_bisect_status().is_empty() {
                            if can_exec {
                                u.set_bisect_status(SharedString::from(
                                    "已完成依赖分组预检；请先确认基线问题可复现，再点击「开始排错」。",
                                ));
                            } else {
                                u.set_bisect_status(SharedString::from(
                                    "已完成只读预检，当前实例不满足安全执行条件（详见上方提示）。",
                                ));
                            }
                        }
                        BISECT_STATE.with_borrow_mut(|bs| {
                            if bs.plan_gen == preview_plan_gen {
                                bs.pending_plan = Some(PendingPlan {
                                    plan_gen: preview_plan_gen,
                                    target: target_bg,
                                    plan,
                                });
                            }
                        });
                    }
                    Err(err) => {
                        let safe = scrub_for_log(&err);
                        log_warn!("辅助排错预检失败（{}）：{safe}", target_bg.version);
                        push_log(
                            &u,
                            &format!("[Glaze] 辅助排错预检未完成（{}）：{safe}", target_bg.version),
                        );
                        u.set_bisect_phase(SharedString::from("error"));
                        u.set_bisect_error(SharedString::from(sanitize_multiline(&err, 800)));
                        u.set_bisect_status(SharedString::from("预检未完成，尚未修改任何文件。"));
                    }
                }
            });
        });

    if let Err(e) = spawned {
        clear_active_if(op_gen);
        stop_poll_timer();
        BISECT_STATE.with_borrow_mut(|bs| {
            if bs.active_op_gen == Some(op_gen) {
                bs.active_op_gen = None;
            }
        });
        clear_progress_ui(u);
        u.set_bisect_busy(false);
        u.set_bisect_working(false);
        u.set_bisect_cancelling(false);
        u.set_bisect_can_cancel(false);
        u.set_bisect_phase(SharedString::from("error"));
        let msg = format!("无法启动预检线程：{}", scrub_for_log(&e.to_string()));
        u.set_bisect_error(SharedString::from(msg.as_str()));
        log_error!("{msg}");
    }
}

/// 注册 G12 辅助二分排错全部冻结回调。
pub(super) fn bind(ui: &AppWindow) {
    // 1. bisect-open：从 Mod 管理页打开并执行只读预检
    {
        let u = ui.as_weak();
        ui.on_bisect_open(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(op) = active_bisect() {
                if !op.worker_running
                    && matches!(
                        op.stage,
                        ActiveStage::Ready | ActiveStage::AwaitingFeedback | ActiveStage::RecoveryRequired
                    )
                {
                    u.set_show_bisect(true);
                }
                toast(&u, &op.busy_text());
                return;
            }
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            let version = u.get_sel_name().trim().to_string();
            if version.is_empty() {
                toast(&u, "请先在主页或版本页选择一个版本");
                return;
            }
            let cfg = settings::Settings::load();
            if let Some(err) = cfg.load_error.as_deref() {
                toast(
                    &u,
                    &format!(
                        "全局配置文件读取异常，已保守禁止打开辅助排错：{}",
                        sanitize_inline(err, 120)
                    ),
                );
                return;
            }
            let target = Target {
                game_root: paths::game_dir(),
                version,
                isolated: cfg.version_isolation,
            };
            if let Some(msg) = forward_conflict(&u, &target, "打开辅助排错") {
                toast(&u, &msg);
                return;
            }
            BISECT_STATE.with_borrow_mut(|bs| {
                bs.startup_recovery_mode = false;
            });
            spawn_preview(&u, target);
        });
    }

    // 2. bisect-begin：用户明确基线问题可复现后创建事务会话并拉取首轮预览（尚不改名任何 Mod）
    {
        let u = ui.as_weak();
        ui.on_bisect_begin(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_bisect()
                || worker_is_running(&u)
                || u.get_bisect_phase().as_str() != "preview"
            {
                return;
            }
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }

            enum BeginPrep {
                Missing,
                SingleGroup,
                NotExecutable,
                StaleContext,
                Conflict(String),
                Ready(PendingPlan),
            }

            let prep = BISECT_STATE.with_borrow_mut(|bs| {
                let Some(pending) = bs.pending_plan.take() else {
                    return BeginPrep::Missing;
                };
                if pending.plan_gen != bs.plan_gen {
                    return BeginPrep::StaleContext;
                }
                let view = pending.plan.view();
                if !view.can_execute || !pending.target.isolated {
                    bs.pending_plan = Some(pending);
                    return BeginPrep::NotExecutable;
                }
                if view.groups.len() < 2 {
                    bs.pending_plan = Some(pending);
                    return BeginPrep::SingleGroup;
                }
                if !target_matches_current(&u, &pending.target) {
                    bs.plan_gen = bs.plan_gen.wrapping_add(1);
                    return BeginPrep::StaleContext;
                }
                if let Some(msg) = forward_conflict(&u, &pending.target, "开始辅助排错") {
                    bs.pending_plan = Some(pending);
                    return BeginPrep::Conflict(msg);
                }
                BeginPrep::Ready(pending)
            });

            let pending = match prep {
                BeginPrep::Missing => {
                    toast(&u, "当前无有效预检方案，请关闭后重新进入");
                    return;
                }
                BeginPrep::SingleGroup => {
                    u.set_bisect_can_execute(false);
                    u.set_bisect_status(SharedString::from(
                        "当前可靠依赖组不足 2 组，无法继续二分拆分，无需创建排错事务。",
                    ));
                    toast(&u, "当前可靠依赖组不足 2 组，无法继续二分拆分");
                    return;
                }
                BeginPrep::NotExecutable => {
                    toast(&u, "当前实例仅支持只读预览，不满足安全执行条件");
                    return;
                }
                BeginPrep::StaleContext => {
                    u.set_bisect_can_execute(false);
                    u.set_bisect_phase(SharedString::from("error"));
                    u.set_bisect_error(SharedString::from(
                        "当前实例、游戏目录或隔离设置已变化，旧预检方案已失效，请关闭后重新进入。",
                    ));
                    toast(&u, "上下文已变化，旧预检方案已失效");
                    return;
                }
                BeginPrep::Conflict(msg) => {
                    toast(&u, &msg);
                    return;
                }
                BeginPrep::Ready(p) => p,
            };

            let op_gen = next_op_gen();
            let prog = net::Progress::new("正在创建事务日志并生成首轮预览…");
            let target_label = pending.target.version.clone();
            if let Err(msg) = try_begin_active(ActiveBisect {
                op_gen,
                stage: ActiveStage::Beginning,
                worker_running: true,
                target_label: target_label.clone(),
                progress: Some(prog.clone()),
                exit_with_record_confirmed: false,
            }) {
                BISECT_STATE.with_borrow_mut(|bs| {
                    bs.pending_plan = Some(pending);
                });
                toast(&u, &msg);
                return;
            }

            let session_gen = BISECT_STATE.with_borrow_mut(|bs| {
                bs.session_gen = bs.session_gen.wrapping_add(1);
                bs.active_op_gen = Some(op_gen);
                bs.session_gen
            });

            u.set_bisect_busy(true);
            u.set_bisect_working(true);
            u.set_bisect_cancelling(false);
            u.set_bisect_can_cancel(true);
            u.set_bisect_error(SharedString::default());
            u.set_bisect_phase(SharedString::from("beginning"));
            u.set_bisect_status(SharedString::from(
                "正在写入初始事务快照并计算第一轮分组预览（尚未修改任何 Mod）…",
            ));
            start_poll_timer(&u, op_gen, prog.clone());

            let weak = u.as_weak();
            let target_bg = clone_target(&pending.target);
            let plan = pending.plan;
            let spawned = std::thread::Builder::new()
                .name("glaze-bisect-begin".into())
                .spawn(move || {
                    let mut guard =
                        BisectWorkerGuard::new(weak.clone(), op_gen, target_label.clone(), true);
                    let outcome = match run_begin(plan, &prog) {
                        Ok(mut session) => {
                            if prog.cancelled() {
                                match run_finish(&mut session) {
                                    Ok(view) if matches!(view.phase, Phase::Finished) => {
                                        BeginWorkerOutcome::CancelledClean
                                    }
                                    Ok(view) => BeginWorkerOutcome::Recovery {
                                        session: Some(session),
                                        view: Some(Box::new(view)),
                                        recoveries: Vec::new(),
                                        error: "取消会话后未能确认完成，请核验并恢复。".to_string(),
                                    },
                                    Err(err) => {
                                        let v = session.view();
                                        BeginWorkerOutcome::Recovery {
                                            session: Some(session),
                                            view: Some(Box::new(v)),
                                            recoveries: Vec::new(),
                                            error: format!("取消会话时结束事务失败：{err}"),
                                        }
                                    }
                                }
                            } else {
                                let view = session.view();
                                match view.phase {
                                    Phase::Ready => {
                                        match resolve_next_round(
                                            session,
                                            view,
                                            "生成首轮预览失败",
                                        ) {
                                            NextRoundResolution::Ready {
                                                session,
                                                view,
                                                round,
                                            } => BeginWorkerOutcome::Ready {
                                                session,
                                                view,
                                                round,
                                            },
                                            NextRoundResolution::Finished(view) => {
                                                BeginWorkerOutcome::Finished(view)
                                            }
                                            NextRoundResolution::Recovery {
                                                session,
                                                view,
                                                error,
                                            } => BeginWorkerOutcome::Recovery {
                                                session: Some(session),
                                                view: Some(view),
                                                recoveries: Vec::new(),
                                                error,
                                            },
                                        }
                                    }
                                    Phase::Finished => {
                                        let mut v = view;
                                        ensure_finished_status(&mut v, "");
                                        BeginWorkerOutcome::Finished(Box::new(v))
                                    }
                                    _ => BeginWorkerOutcome::Recovery {
                                        session: Some(session),
                                        view: Some(Box::new(view)),
                                        recoveries: Vec::new(),
                                        error: "会话启动后处于非预期状态，已进入恢复模式。".to_string(),
                                    },
                                }
                            }
                        }
                        Err(err) => match run_discover() {
                            Ok(list) if list.is_empty() => {
                                if prog.cancelled() {
                                    BeginWorkerOutcome::CancelledClean
                                } else {
                                    BeginWorkerOutcome::PreSessionError(err)
                                }
                            }
                            Ok(list) => BeginWorkerOutcome::Recovery {
                                session: None,
                                view: Some(Box::new(list[0].view.clone())),
                                recoveries: list,
                                error: format!("启动会话失败且检测到遗留事务记录：{err}"),
                            },
                            Err(d_err) => BeginWorkerOutcome::Recovery {
                                session: None,
                                view: None,
                                recoveries: Vec::new(),
                                error: format!(
                                    "启动会话失败（{err}），且检查恢复记录失败（{d_err}），已保守锁定。"
                                ),
                            },
                        },
                    };

                    let _ = slint::invoke_from_event_loop(move || {
                        guard.disarm();
                        let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                            if bs.active_op_gen == Some(op_gen) {
                                bs.active_op_gen = None;
                                if let Some(t) = bs.poll_timer.take() {
                                    t.stop();
                                }
                                true
                            } else {
                                false
                            }
                        });
                        let Some(u) = weak.upgrade() else {
                            if matches!(
                                outcome,
                                BeginWorkerOutcome::CancelledClean
                                    | BeginWorkerOutcome::PreSessionError(_)
                                    | BeginWorkerOutcome::Finished(_)
                            ) {
                                clear_active_if(op_gen);
                            } else {
                                transition_active_to_recovery_if(op_gen, target_label);
                            }
                            return;
                        };
                        if !is_current {
                            return;
                        }

                        clear_progress_ui(&u);
                        u.set_bisect_working(false);
                        u.set_bisect_cancelling(false);
                        u.set_bisect_can_cancel(false);

                        match outcome {
                            BeginWorkerOutcome::CancelledClean => {
                                clear_active_if(op_gen);
                                reset_bisect_dialog_ui(&u);
                                u.set_show_bisect(false);
                                toast(&u, "已取消开始辅助排错");
                            }
                            BeginWorkerOutcome::PreSessionError(err) => {
                                clear_active_if(op_gen);
                                u.set_bisect_busy(false);
                                u.set_bisect_phase(SharedString::from("error"));
                                u.set_bisect_error(SharedString::from(sanitize_multiline(&err, 800)));
                                u.set_bisect_status(SharedString::from(
                                    "未能启动排错会话，未改动任何 Mod 文件。",
                                ));
                            }
                            BeginWorkerOutcome::Ready {
                                session,
                                view,
                                round,
                            } => {
                                let rv = round.view();
                                let label = if view.target_label.is_empty() {
                                    target_label
                                } else {
                                    view.target_label.clone()
                                };
                                set_active(ActiveBisect {
                                    op_gen,
                                    stage: ActiveStage::Ready,
                                    worker_running: false,
                                    target_label: label,
                                    progress: None,
                                    exit_with_record_confirmed: false,
                                });
                                fill_view_ui(&u, &view, target_bg.isolated);
                                fill_round_ui(&u, &rv);
                                u.set_bisect_busy(true);
                                u.set_bisect_error(SharedString::default());
                                u.set_bisect_phase(SharedString::from("ready"));
                                if u.get_bisect_status().is_empty() {
                                    u.set_bisect_status(SharedString::from(
                                        "请核对本轮分组与改名清单，确认外部游戏已完全关闭后点击「确认执行本轮」。",
                                    ));
                                }
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: Some(round),
                                        active_round_id: rv.round_id,
                                    });
                                });
                            }
                            BeginWorkerOutcome::Finished(view) => {
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = None;
                                });
                                enter_finished_ui(&u, op_gen, &view, target_bg.isolated);
                            }
                            BeginWorkerOutcome::Recovery {
                                session,
                                view,
                                recoveries,
                                error,
                            } => {
                                let safe = scrub_for_log(&error);
                                log_error!("辅助排错 begin 进入恢复模式：{safe}");
                                push_log(&u, &format!("[Glaze] 辅助排错进入恢复模式：{safe}"));
                                let count = if session.is_some() {
                                    recoveries.len().max(1)
                                } else {
                                    recoveries.len()
                                };
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.pending_recoveries = recoveries;
                                    bs.active_session = session.map(|s| ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session: s,
                                        pending_round: None,
                                        active_round_id: 0,
                                    });
                                });
                                enter_recovery_ui(
                                    &u,
                                    op_gen,
                                    target_label,
                                    view.as_deref(),
                                    Some(&error),
                                    count,
                                );
                            }
                        }
                    });
                });

            if let Err(e) = spawned {
                clear_active_if(op_gen);
                stop_poll_timer();
                BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                    }
                });
                clear_progress_ui(&u);
                u.set_bisect_busy(false);
                u.set_bisect_working(false);
                u.set_bisect_cancelling(false);
                u.set_bisect_can_cancel(false);
                u.set_bisect_phase(SharedString::from("error"));
                let msg = format!("无法启动排错会话线程：{}", scrub_for_log(&e.to_string()));
                u.set_bisect_error(SharedString::from(msg.as_str()));
                log_error!("{msg}");
            }
        });
    }

    // 3. bisect-apply：用户明确外部游戏已结束后，按预览清单临时改名本轮 Mod
    {
        let u = ui.as_weak();
        ui.on_bisect_apply(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_bisect()
                || worker_is_running(&u)
                || u.get_bisect_phase().as_str() != "ready"
            {
                return;
            }
            if let Some(msg) = launcher_game_running_conflict(&u, "执行本轮改名") {
                toast(&u, &msg);
                return;
            }

            let taken = BISECT_STATE.with_borrow_mut(|bs| {
                let mut active = bs.active_session.take()?;
                if active.session_gen != bs.session_gen {
                    bs.active_session = Some(active);
                    return None;
                }
                let Some(round) = active.pending_round.take() else {
                    bs.active_session = Some(active);
                    return None;
                };
                let rv = round.view();
                if rv.round_id == 0
                    || u64::try_from(u.get_bisect_round_id()).ok() != Some(rv.round_id)
                {
                    active.pending_round = Some(round);
                    bs.active_session = Some(active);
                    return None;
                }
                Some((active, round, rv.round_id))
            });

            let Some((mut active, round, round_id)) = taken else {
                toast(&u, "当前无待执行的本轮预览，请核对状态");
                return;
            };

            if !target_matches_current(&u, &active.target) {
                active.pending_round = Some(round);
                BISECT_STATE.with_borrow_mut(|bs| {
                    bs.active_session = Some(active);
                });
                u.set_bisect_error(SharedString::from(
                    "检测到当前选中实例、游戏目录或隔离设置已变化，已拒绝执行本轮改名；可点击「结束并恢复」安全退出。",
                ));
                toast(&u, "上下文已变化，已拒绝执行本轮改名");
                return;
            }

            let op_gen = next_op_gen();
            let prog = net::Progress::new("正在校验并临时禁用本轮 Mod…");
            let target_label = active.target.version.clone();
            set_active(ActiveBisect {
                op_gen,
                stage: ActiveStage::Applying,
                worker_running: true,
                target_label: target_label.clone(),
                progress: Some(prog.clone()),
                exit_with_record_confirmed: false,
            });
            BISECT_STATE.with_borrow_mut(|bs| {
                bs.active_op_gen = Some(op_gen);
            });

            u.set_bisect_busy(true);
            u.set_bisect_working(true);
            u.set_bisect_cancelling(false);
            u.set_bisect_can_cancel(true);
            u.set_bisect_error(SharedString::default());
            u.set_bisect_phase(SharedString::from("applying"));
            u.set_bisect_status(SharedString::from(
                "正在持久化改名意图并临时禁用本轮分组 Mod…",
            ));
            start_poll_timer(&u, op_gen, prog.clone());

            let weak = u.as_weak();
            let session_gen = active.session_gen;
            let target_bg = clone_target(&active.target);
            let target_for_err = clone_target(&active.target);
            let target_label_bg = target_label.clone();
            let session_slot = Arc::new(Mutex::new(Some(active.session)));
            let session_slot_bg = Arc::clone(&session_slot);
            let spawned = std::thread::Builder::new()
                .name("glaze-bisect-apply".into())
                .spawn(move || {
                    let mut guard =
                        BisectWorkerGuard::new(weak.clone(), op_gen, target_label_bg.clone(), true);
                    let Some(mut session) = session_slot_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    else {
                        return;
                    };
                    let outcome = match run_apply_round(&mut session, round, &prog) {
                        Ok(view) => match view.phase {
                            Phase::AwaitingFeedback => ApplyWorkerOutcome::Awaiting {
                                session,
                                view: Box::new(view),
                                cancelled_late: prog.cancelled(),
                            },
                            Phase::Ready => {
                                match resolve_next_round(session, view, "刷新下一轮预览失败") {
                                    NextRoundResolution::Ready {
                                        session,
                                        view,
                                        round,
                                    } => ApplyWorkerOutcome::Ready {
                                        session,
                                        view,
                                        round,
                                        cancelled_clean: prog.cancelled(),
                                    },
                                    NextRoundResolution::Finished(view) => {
                                        ApplyWorkerOutcome::Finished(view)
                                    }
                                    NextRoundResolution::Recovery {
                                        session,
                                        view,
                                        error,
                                    } => ApplyWorkerOutcome::Recovery {
                                        session,
                                        view,
                                        error,
                                    },
                                }
                            }
                            Phase::Finished => {
                                let mut v = view;
                                ensure_finished_status(&mut v, "");
                                ApplyWorkerOutcome::Finished(Box::new(v))
                            }
                            _ => ApplyWorkerOutcome::Recovery {
                                session,
                                view: Box::new(view),
                                error: "应用本轮改名后进入待恢复状态，请先核验并恢复。".to_string(),
                            },
                        },
                        Err(err) => {
                            let view = session.view();
                            if prog.cancelled()
                                && matches!(view.phase, Phase::Ready)
                                && view.changed_files.is_empty()
                            {
                                match resolve_next_round(
                                    session,
                                    view,
                                    "取消本轮改名后重新预览失败",
                                ) {
                                    NextRoundResolution::Ready {
                                        session,
                                        view,
                                        round,
                                    } => ApplyWorkerOutcome::Ready {
                                        session,
                                        view,
                                        round,
                                        cancelled_clean: true,
                                    },
                                    NextRoundResolution::Finished(view) => {
                                        ApplyWorkerOutcome::Finished(view)
                                    }
                                    NextRoundResolution::Recovery {
                                        session,
                                        view,
                                        error,
                                    } => ApplyWorkerOutcome::Recovery {
                                        session,
                                        view,
                                        error: format!("{error}，原错误：{err}"),
                                    },
                                }
                            } else {
                                ApplyWorkerOutcome::Recovery {
                                    session,
                                    view: Box::new(view),
                                    error: format!("应用本轮改名失败：{err}"),
                                }
                            }
                        }
                    };

                    let _ = slint::invoke_from_event_loop(move || {
                        guard.disarm();
                        let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                            if bs.active_op_gen == Some(op_gen) {
                                bs.active_op_gen = None;
                                if let Some(t) = bs.poll_timer.take() {
                                    t.stop();
                                }
                                true
                            } else {
                                false
                            }
                        });
                        let Some(u) = weak.upgrade() else {
                            if matches!(outcome, ApplyWorkerOutcome::Finished(_)) {
                                clear_active_if(op_gen);
                            } else {
                                transition_active_to_recovery_if(op_gen, target_label_bg);
                            }
                            return;
                        };
                        if !is_current {
                            return;
                        }

                        clear_progress_ui(&u);
                        u.set_bisect_working(false);
                        u.set_bisect_cancelling(false);
                        u.set_bisect_can_cancel(false);

                        match outcome {
                            ApplyWorkerOutcome::Awaiting {
                                session,
                                view,
                                cancelled_late,
                            } => {
                                let label = if view.target_label.is_empty() {
                                    target_label_bg
                                } else {
                                    view.target_label.clone()
                                };
                                let eff_round = if view.round_id > 0 {
                                    view.round_id
                                } else {
                                    round_id
                                };
                                set_active(ActiveBisect {
                                    op_gen,
                                    stage: ActiveStage::AwaitingFeedback,
                                    worker_running: false,
                                    target_label: label,
                                    progress: None,
                                    exit_with_record_confirmed: false,
                                });
                                fill_view_ui(&u, &view, target_bg.isolated);
                                u.set_bisect_round_id(eff_round.min(i32::MAX as u64) as i32);
                                u.set_bisect_busy(true);
                                u.set_bisect_error(SharedString::default());
                                u.set_bisect_phase(SharedString::from("awaiting"));
                                if cancelled_late {
                                    u.set_bisect_status(SharedString::from(
                                        "本轮改名在取消生效前已完成；请确认外部游戏未运行后点击「取消并恢复」或提交测试反馈。",
                                    ));
                                } else if u.get_bisect_status().is_empty() {
                                    u.set_bisect_status(SharedString::from(
                                        "请在外部手动启动游戏测试，完全关闭游戏后返回选择反馈结果。",
                                    ));
                                }
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: None,
                                        active_round_id: eff_round,
                                    });
                                });
                            }
                            ApplyWorkerOutcome::Ready {
                                session,
                                view,
                                round,
                                cancelled_clean,
                            } => {
                                let rv = round.view();
                                let label = if view.target_label.is_empty() {
                                    target_label_bg
                                } else {
                                    view.target_label.clone()
                                };
                                set_active(ActiveBisect {
                                    op_gen,
                                    stage: ActiveStage::Ready,
                                    worker_running: false,
                                    target_label: label,
                                    progress: None,
                                    exit_with_record_confirmed: false,
                                });
                                fill_view_ui(&u, &view, target_bg.isolated);
                                fill_round_ui(&u, &rv);
                                u.set_bisect_busy(true);
                                u.set_bisect_error(SharedString::default());
                                u.set_bisect_phase(SharedString::from("ready"));
                                if cancelled_clean {
                                    u.set_bisect_status(SharedString::from(
                                        "已取消本轮改名，原 Mod 状态未改变。",
                                    ));
                                    toast(&u, "已取消本轮改名");
                                }
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: Some(round),
                                        active_round_id: rv.round_id,
                                    });
                                });
                            }
                            ApplyWorkerOutcome::Finished(view) => {
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = None;
                                });
                                enter_finished_ui(&u, op_gen, &view, target_bg.isolated);
                            }
                            ApplyWorkerOutcome::Recovery {
                                session,
                                view,
                                error,
                            } => {
                                let safe = scrub_for_log(&error);
                                log_error!("辅助排错 apply 进入恢复模式：{safe}");
                                push_log(&u, &format!("[Glaze] 辅助排错进入恢复模式：{safe}"));
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: None,
                                        active_round_id: round_id,
                                    });
                                });
                                enter_recovery_ui(
                                    &u,
                                    op_gen,
                                    target_label_bg,
                                    Some(&view),
                                    Some(&error),
                                    1,
                                );
                            }
                        }
                    });
                });

            if let Err(e) = spawned {
                let msg = format!(
                    "无法启动本轮改名线程，已进入恢复检查：{}",
                    scrub_for_log(&e.to_string())
                );
                log_error!("{msg}");
                stop_poll_timer();
                let restored = session_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let view = restored.as_ref().map(SessionHandle::view);
                BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                    }
                    if let Some(session) = restored {
                        bs.active_session = Some(ActiveSessionState {
                            session_gen,
                            target: target_for_err,
                            session,
                            pending_round: None,
                            active_round_id: round_id,
                        });
                    }
                });
                enter_recovery_ui(&u, op_gen, target_label, view.as_ref(), Some(&msg), 1);
            }
        });
    }

    // 4. bisect-feedback(int)：提交人工测试反馈（0 复现 / 1 未复现 / 2 不确定），
    //    先落盘并逆序恢复原状（此阶段不可取消），恢复核验成功后才进入下一轮或结束。
    {
        let u = ui.as_weak();
        ui.on_bisect_feedback(move |code| {
            let Some(u) = u.upgrade() else { return };
            let Some(answer) = feedback_from_code(code) else {
                toast(&u, "无效的测试反馈选项");
                return;
            };
            if !u.get_show_bisect()
                || worker_is_running(&u)
                || u.get_bisect_phase().as_str() != "awaiting"
            {
                return;
            }
            if let Some(msg) = launcher_game_running_conflict(&u, "提交反馈并恢复 Mod") {
                toast(&u, &msg);
                return;
            }

            let taken = BISECT_STATE.with_borrow_mut(|bs| {
                let active = bs.active_session.take()?;
                if active.session_gen != bs.session_gen
                    || active.active_round_id == 0
                    || u64::try_from(u.get_bisect_round_id()).ok() != Some(active.active_round_id)
                {
                    bs.active_session = Some(active);
                    return None;
                }
                Some(active)
            });

            let Some(active) = taken else {
                toast(&u, "当前无等待反馈的活跃轮次");
                return;
            };

            let op_gen = next_op_gen();
            let target_label = active.target.version.clone();
            let round_id = active.active_round_id;
            let session_gen = active.session_gen;
            let target_bg = clone_target(&active.target);
            let target_for_err = clone_target(&active.target);
            let session_slot = Arc::new(Mutex::new(Some(active.session)));
            let session_slot_bg = Arc::clone(&session_slot);

            set_active(ActiveBisect {
                op_gen,
                stage: ActiveStage::FeedbackRestoring,
                worker_running: true,
                target_label: target_label.clone(),
                progress: None,
                exit_with_record_confirmed: false,
            });
            BISECT_STATE.with_borrow_mut(|bs| {
                bs.active_op_gen = Some(op_gen);
            });

            clear_round_ui(&u);
            clear_progress_ui(&u);
            u.set_bisect_busy(true);
            u.set_bisect_working(true);
            u.set_bisect_cancelling(false);
            u.set_bisect_can_cancel(false);
            u.set_bisect_error(SharedString::default());
            u.set_bisect_phase(SharedString::from("restoring"));
            u.set_bisect_status(SharedString::from(
                "正在记录本轮反馈并逆序恢复全部 Mod 原状，恢复完成前不可取消…",
            ));

            let weak = u.as_weak();
            let target_label_bg = target_label.clone();
            let spawned = std::thread::Builder::new()
                .name("glaze-bisect-feedback".into())
                .spawn(move || {
                    let mut guard =
                        BisectWorkerGuard::new(weak.clone(), op_gen, target_label_bg.clone(), true);
                    let Some(mut session) = session_slot_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    else {
                        return;
                    };
                    let outcome = match run_feedback(&mut session, round_id, answer) {
                        Ok(view) => match view.phase {
                            Phase::Ready => match resolve_next_round(
                                session,
                                view,
                                "恢复完成后获取下一轮预览失败",
                            ) {
                                NextRoundResolution::Ready {
                                    session,
                                    view,
                                    round,
                                } => FeedbackWorkerOutcome::Ready {
                                    session,
                                    view,
                                    round,
                                },
                                NextRoundResolution::Finished(view) => {
                                    FeedbackWorkerOutcome::Finished(view)
                                }
                                NextRoundResolution::Recovery {
                                    session,
                                    view,
                                    error,
                                } => FeedbackWorkerOutcome::Recovery {
                                    session,
                                    view,
                                    error,
                                },
                            },
                            Phase::Finished => {
                                let mut v = view;
                                ensure_finished_status(&mut v, "");
                                FeedbackWorkerOutcome::Finished(Box::new(v))
                            }
                            _ => FeedbackWorkerOutcome::Recovery {
                                session,
                                view: Box::new(view),
                                error: "反馈与恢复后会话处于待恢复状态，请先完成恢复。".to_string(),
                            },
                        },
                        Err(err) => {
                            let view = session.view();
                            FeedbackWorkerOutcome::Recovery {
                                session,
                                view: Box::new(view),
                                error: format!("提交反馈或恢复原状失败：{err}"),
                            }
                        }
                    };

                    let _ = slint::invoke_from_event_loop(move || {
                        guard.disarm();
                        let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                            if bs.active_op_gen == Some(op_gen) {
                                bs.active_op_gen = None;
                                true
                            } else {
                                false
                            }
                        });
                        let Some(u) = weak.upgrade() else {
                            if matches!(outcome, FeedbackWorkerOutcome::Finished(_)) {
                                clear_active_if(op_gen);
                            } else {
                                transition_active_to_recovery_if(op_gen, target_label_bg);
                            }
                            return;
                        };
                        if !is_current {
                            return;
                        }

                        clear_progress_ui(&u);
                        u.set_bisect_working(false);
                        u.set_bisect_cancelling(false);
                        u.set_bisect_can_cancel(false);

                        match outcome {
                            FeedbackWorkerOutcome::Ready {
                                session,
                                view,
                                round,
                            } => {
                                let rv = round.view();
                                let label = if view.target_label.is_empty() {
                                    target_label_bg
                                } else {
                                    view.target_label.clone()
                                };
                                set_active(ActiveBisect {
                                    op_gen,
                                    stage: ActiveStage::Ready,
                                    worker_running: false,
                                    target_label: label,
                                    progress: None,
                                    exit_with_record_confirmed: false,
                                });
                                fill_view_ui(&u, &view, target_bg.isolated);
                                fill_round_ui(&u, &rv);
                                u.set_bisect_busy(true);
                                u.set_bisect_error(SharedString::default());
                                u.set_bisect_phase(SharedString::from("ready"));
                                if u.get_bisect_status().is_empty() {
                                    u.set_bisect_status(SharedString::from(
                                        "上一轮 Mod 已恢复并核验完毕；请核对新一轮清单后确认执行。",
                                    ));
                                }
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: Some(round),
                                        active_round_id: rv.round_id,
                                    });
                                });
                            }
                            FeedbackWorkerOutcome::Finished(view) => {
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = None;
                                });
                                enter_finished_ui(&u, op_gen, &view, target_bg.isolated);
                            }
                            FeedbackWorkerOutcome::Recovery {
                                session,
                                view,
                                error,
                            } => {
                                let safe = scrub_for_log(&error);
                                log_error!("辅助排错 feedback/restore 进入恢复模式：{safe}");
                                push_log(&u, &format!("[Glaze] 辅助排错进入恢复模式：{safe}"));
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: None,
                                        active_round_id: round_id,
                                    });
                                });
                                enter_recovery_ui(
                                    &u,
                                    op_gen,
                                    target_label_bg,
                                    Some(&view),
                                    Some(&error),
                                    1,
                                );
                            }
                        }
                    });
                });

            if let Err(e) = spawned {
                let msg = format!(
                    "无法启动反馈恢复线程，已进入恢复模式：{}",
                    scrub_for_log(&e.to_string())
                );
                log_error!("{msg}");
                let restored = session_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let view = restored.as_ref().map(SessionHandle::view);
                BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                    }
                    if let Some(session) = restored {
                        bs.active_session = Some(ActiveSessionState {
                            session_gen,
                            target: target_for_err,
                            session,
                            pending_round: None,
                            active_round_id: round_id,
                        });
                    }
                });
                enter_recovery_ui(&u, op_gen, target_label, view.as_ref(), Some(&msg), 1);
            }
        });
    }

    // 5. bisect-finish：随时主动结束会话并恢复全部 Mod 原状（不可取消）
    {
        let u = ui.as_weak();
        ui.on_bisect_finish(move || {
            let Some(u) = u.upgrade() else { return };
            let phase = u.get_bisect_phase().to_string();
            if !u.get_show_bisect()
                || worker_is_running(&u)
                || !matches!(phase.as_str(), "ready" | "awaiting")
            {
                return;
            }
            if let Some(msg) = launcher_game_running_conflict(&u, "结束排错并恢复 Mod") {
                toast(&u, &msg);
                return;
            }

            let taken = BISECT_STATE.with_borrow_mut(|bs| {
                let active = bs.active_session.take()?;
                if active.session_gen != bs.session_gen {
                    bs.active_session = Some(active);
                    return None;
                }
                Some(active)
            });

            let Some(active) = taken else {
                toast(&u, "当前没有可结束的活跃排错会话");
                return;
            };

            let op_gen = next_op_gen();
            let target_label = active.target.version.clone();
            let session_gen = active.session_gen;
            let round_id = active.active_round_id;
            let target_bg = clone_target(&active.target);
            let target_for_err = clone_target(&active.target);
            let session_slot = Arc::new(Mutex::new(Some(active.session)));
            let session_slot_bg = Arc::clone(&session_slot);

            set_active(ActiveBisect {
                op_gen,
                stage: ActiveStage::Finishing,
                worker_running: true,
                target_label: target_label.clone(),
                progress: None,
                exit_with_record_confirmed: false,
            });
            BISECT_STATE.with_borrow_mut(|bs| {
                bs.active_op_gen = Some(op_gen);
            });

            clear_round_ui(&u);
            clear_progress_ui(&u);
            u.set_bisect_busy(true);
            u.set_bisect_working(true);
            u.set_bisect_cancelling(false);
            u.set_bisect_can_cancel(false);
            u.set_bisect_error(SharedString::default());
            u.set_bisect_phase(SharedString::from("restoring"));
            u.set_bisect_status(SharedString::from(
                "正在恢复全部 Mod 原始状态并结束排错会话，此阶段不可取消…",
            ));

            let weak = u.as_weak();
            let target_label_bg = target_label.clone();
            let spawned = std::thread::Builder::new()
                .name("glaze-bisect-finish".into())
                .spawn(move || {
                    let mut guard =
                        BisectWorkerGuard::new(weak.clone(), op_gen, target_label_bg.clone(), true);
                    let Some(mut session) = session_slot_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    else {
                        return;
                    };
                    let outcome = match run_finish(&mut session) {
                        Ok(view) if matches!(view.phase, Phase::Finished) => {
                            FinishWorkerOutcome::Finished(Box::new(view))
                        }
                        Ok(view) => FinishWorkerOutcome::Recovery {
                            session,
                            view: Box::new(view),
                            error: "结束排错未能确认全部 Mod 恢复，已保持锁定，请重试恢复。"
                                .to_string(),
                        },
                        Err(err) => {
                            let view = session.view();
                            FinishWorkerOutcome::Recovery {
                                session,
                                view: Box::new(view),
                                error: format!("结束排错并恢复原状失败：{err}"),
                            }
                        }
                    };

                    let _ = slint::invoke_from_event_loop(move || {
                        guard.disarm();
                        let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                            if bs.active_op_gen == Some(op_gen) {
                                bs.active_op_gen = None;
                                true
                            } else {
                                false
                            }
                        });
                        let Some(u) = weak.upgrade() else {
                            if matches!(outcome, FinishWorkerOutcome::Finished(_)) {
                                clear_active_if(op_gen);
                            } else {
                                transition_active_to_recovery_if(op_gen, target_label_bg);
                            }
                            return;
                        };
                        if !is_current {
                            return;
                        }

                        clear_progress_ui(&u);
                        u.set_bisect_working(false);
                        u.set_bisect_cancelling(false);
                        u.set_bisect_can_cancel(false);

                        match outcome {
                            FinishWorkerOutcome::Finished(view) => {
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = None;
                                });
                                enter_finished_ui(&u, op_gen, &view, target_bg.isolated);
                            }
                            FinishWorkerOutcome::Recovery {
                                session,
                                view,
                                error,
                            } => {
                                let safe = scrub_for_log(&error);
                                log_error!("辅助排错 finish 进入恢复模式：{safe}");
                                push_log(&u, &format!("[Glaze] 辅助排错进入恢复模式：{safe}"));
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = Some(ActiveSessionState {
                                        session_gen,
                                        target: target_bg,
                                        session,
                                        pending_round: None,
                                        active_round_id: round_id,
                                    });
                                });
                                enter_recovery_ui(
                                    &u,
                                    op_gen,
                                    target_label_bg,
                                    Some(&view),
                                    Some(&error),
                                    1,
                                );
                            }
                        }
                    });
                });

            if let Err(e) = spawned {
                let msg = format!(
                    "无法启动结束恢复线程，已进入恢复模式：{}",
                    scrub_for_log(&e.to_string())
                );
                log_error!("{msg}");
                let restored = session_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let view = restored.as_ref().map(SessionHandle::view);
                BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                    }
                    if let Some(session) = restored {
                        bs.active_session = Some(ActiveSessionState {
                            session_gen,
                            target: target_for_err,
                            session,
                            pending_round: None,
                            active_round_id: round_id,
                        });
                    }
                });
                enter_recovery_ui(&u, op_gen, target_label, view.as_ref(), Some(&msg), 1);
            }
        });
    }

    // 6. bisect-recover：重试恢复未完成事务（不可取消），仅在核验无剩余事务后解锁
    {
        let u = ui.as_weak();
        ui.on_bisect_recover(move || {
            let Some(u) = u.upgrade() else { return };
            let in_recovery = active_bisect()
                .is_some_and(|op| op.stage == ActiveStage::RecoveryRequired && !op.worker_running);
            if !in_recovery || worker_is_running(&u) {
                return;
            }
            if let Some(msg) = launcher_game_running_conflict(&u, "恢复排错事务") {
                toast(&u, &msg);
                return;
            }

            let (expected_identity, active_session, display_target_label) =
                BISECT_STATE.with_borrow_mut(|bs| {
                    let prev_list = std::mem::take(&mut bs.pending_recoveries);
                    let expected = prev_list.first().map(extract_recovery_identity);
                    let prev_label = prev_list
                        .first()
                        .map(|r| r.view.target_label.clone())
                        .unwrap_or_default();
                    let session = bs.active_session.take();
                    (expected, session, prev_label)
                });

            let op_gen = next_op_gen();
            let target_label = active_session
                .as_ref()
                .map(|s| s.target.version.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if display_target_label.is_empty() {
                        None
                    } else {
                        Some(display_target_label)
                    }
                })
                .or_else(|| {
                    let lbl = u.get_bisect_target_label().to_string();
                    if lbl.trim().is_empty() {
                        None
                    } else {
                        Some(lbl)
                    }
                })
                .unwrap_or_default();

            // 开始恢复 worker 时立即清除「保留记录退出」许可标志
            set_active(ActiveBisect {
                op_gen,
                stage: ActiveStage::Recovering,
                worker_running: true,
                target_label: target_label.clone(),
                progress: None,
                exit_with_record_confirmed: false,
            });
            BISECT_STATE.with_borrow_mut(|bs| {
                bs.active_op_gen = Some(op_gen);
            });

            clear_progress_ui(&u);
            u.set_bisect_busy(true);
            u.set_bisect_working(true);
            u.set_bisect_cancelling(false);
            u.set_bisect_can_cancel(false);
            u.set_bisect_error(SharedString::default());
            u.set_bisect_phase(SharedString::from("recovering"));
            u.set_bisect_status(SharedString::from(
                "正在核验磁盘文件身份并恢复未完成的排错事务，此阶段不可取消…",
            ));

            let weak = u.as_weak();
            let target_label_bg = target_label.clone();
            let session_slot = Arc::new(Mutex::new(active_session));
            let session_slot_bg = Arc::clone(&session_slot);
            let spawned = std::thread::Builder::new()
                .name("glaze-bisect-recover".into())
                .spawn(move || {
                    let mut guard =
                        BisectWorkerGuard::new(weak.clone(), op_gen, target_label_bg.clone(), true);
                    let active_session = session_slot_bg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    let outcome = perform_recovery_step(expected_identity, active_session);
                    let _ = slint::invoke_from_event_loop(move || {
                        guard.disarm();
                        let is_current = BISECT_STATE.with_borrow_mut(|bs| {
                            if bs.active_op_gen == Some(op_gen) {
                                bs.active_op_gen = None;
                                true
                            } else {
                                false
                            }
                        });
                        let Some(u) = weak.upgrade() else {
                            if matches!(outcome, RecoverWorkerOutcome::AllCleared(_)) {
                                clear_active_if(op_gen);
                            } else {
                                transition_active_to_recovery_if(op_gen, target_label_bg);
                            }
                            return;
                        };
                        if !is_current {
                            return;
                        }

                        clear_progress_ui(&u);
                        u.set_bisect_working(false);
                        u.set_bisect_cancelling(false);
                        u.set_bisect_can_cancel(false);

                        match outcome {
                            RecoverWorkerOutcome::AllCleared(view) => {
                                let from_startup = BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.active_session = None;
                                    bs.pending_recoveries.clear();
                                    bs.startup_recovery_mode
                                });
                                enter_finished_ui(&u, op_gen, &view, true);
                                if from_startup {
                                    let base = sanitize_inline(&view.status, 240);
                                    let status = if base.is_empty() {
                                        "全部未完成的辅助排错事务已恢复并核验完毕；当前为启动恢复专用窗口，请退出并重新打开 Glaze 进入正常模式。".to_string()
                                    } else {
                                        format!("{base}；当前为启动恢复专用窗口，请退出并重新打开 Glaze 进入正常模式。")
                                    };
                                    u.set_bisect_status(SharedString::from(status.as_str()));
                                    toast(
                                        &u,
                                        "全部事务已恢复，请退出并重新打开 Glaze 进入正常模式",
                                    );
                                } else {
                                    toast(&u, "已完成辅助排错事务恢复");
                                }
                            }
                            RecoverWorkerOutcome::MoreRemaining { recoveries } => {
                                let count = recoveries.len();
                                let first = recoveries[0].view.clone();
                                let label = first.target_label.clone();
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.pending_recoveries = recoveries;
                                    bs.active_session = None;
                                });
                                enter_recovery_ui(&u, op_gen, label, Some(&first), None, count);
                                toast(
                                    &u,
                                    &format!("已恢复一条事务，还有 {count} 条待恢复，请核对后重新确认"),
                                );
                            }
                            RecoverWorkerOutcome::NeedsConfirmation { recoveries, error } => {
                                let safe = scrub_for_log(&error);
                                log_warn!("辅助排错恢复需重新确认：{safe}");
                                push_log(&u, &format!("[Glaze] 辅助排错恢复需重新确认：{safe}"));
                                let count = recoveries.len();
                                let first = recoveries[0].view.clone();
                                let label = first.target_label.clone();
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.pending_recoveries = recoveries;
                                    bs.active_session = None;
                                });
                                enter_recovery_ui(
                                    &u,
                                    op_gen,
                                    label,
                                    Some(&first),
                                    Some(&error),
                                    count,
                                );
                                toast(&u, "待恢复事务已变化，请核对新的详情后重新确认");
                            }
                            RecoverWorkerOutcome::Failed {
                                recoveries,
                                session,
                                view,
                                error,
                            } => {
                                let safe = scrub_for_log(&error);
                                log_error!("辅助排错重试恢复失败：{safe}");
                                push_log(&u, &format!("[Glaze] 辅助排错恢复失败：{safe}"));
                                let count = if session.is_some() {
                                    recoveries.len().max(1)
                                } else {
                                    recoveries.len()
                                };
                                let label = view
                                    .as_ref()
                                    .map(|v| v.target_label.clone())
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        recoveries
                                            .first()
                                            .map(|r| r.view.target_label.clone())
                                            .filter(|s| !s.is_empty())
                                    })
                                    .unwrap_or_else(|| target_label_bg.clone());
                                BISECT_STATE.with_borrow_mut(|bs| {
                                    bs.pending_recoveries = recoveries;
                                    bs.active_session = session;
                                });
                                enter_recovery_ui(
                                    &u,
                                    op_gen,
                                    label,
                                    view.as_deref(),
                                    Some(&error),
                                    count,
                                );
                            }
                        }
                    });
                });

            if let Err(e) = spawned {
                let msg = format!(
                    "无法启动恢复线程：{}",
                    scrub_for_log(&e.to_string())
                );
                log_error!("{msg}");
                let restored = session_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                let count = usize::from(restored.is_some());
                let view = restored.as_ref().map(|s| s.session.view());
                BISECT_STATE.with_borrow_mut(|bs| {
                    if bs.active_op_gen == Some(op_gen) {
                        bs.active_op_gen = None;
                    }
                    if let Some(session) = restored {
                        bs.active_session = Some(session);
                    }
                });
                enter_recovery_ui(&u, op_gen, target_label, view.as_ref(), Some(&msg), count);
            }
        });
    }

    // 7. bisect-close：
    //    - 可取消工作线程（previewing / beginning / applying）运行中：仅设置取消标记并等待安全收尾；
    //    - 不可取消工作线程（restoring / discovering / recovering）：拒绝；
    //    - 活跃会话（ready / awaiting）或待恢复（recovery）：拒绝直接关闭，防止悬空或绕过恢复；
    //    - 预检 / 完成 / 错误 / 空闲：推进代次、销毁计划并关闭弹窗。
    {
        let u = ui.as_weak();
        ui.on_bisect_close(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(op) = active_bisect() {
                if op.worker_running {
                    if op.stage.is_cancellable_worker() {
                        if u.get_bisect_cancelling() {
                            return;
                        }
                        if let Some(prog) = op.progress.as_ref() {
                            prog.cancel.store(true, Ordering::Relaxed);
                            prog.set_label("正在取消…");
                        }
                        u.set_bisect_cancelling(true);
                        u.set_bisect_indeterminate(true);
                        u.set_bisect_progress_text(SharedString::from("正在取消…"));
                        u.set_bisect_status(SharedString::from(
                            "正在取消，等待后台任务安全收尾…",
                        ));
                        toast(&u, "正在取消…");
                    } else {
                        toast(&u, "恢复或校验阶段不可取消，请等待完成");
                    }
                    return;
                }
                match op.stage {
                    ActiveStage::Ready | ActiveStage::AwaitingFeedback => {
                        toast(&u, "辅助排错会话尚未结束，请先点击「结束并恢复」安全退出");
                    }
                    ActiveStage::RecoveryRequired => {
                        toast(
                            &u,
                            "存在待恢复的排错事务，请先「重试恢复」或通过「保留恢复记录并退出」确认退出",
                        );
                    }
                    _ => {
                        toast(&u, &op.busy_text());
                    }
                }
                return;
            }

            if worker_is_running(&u) || u.get_bisect_cancelling() {
                return;
            }

            let exit_startup_window = BISECT_STATE.with_borrow_mut(|bs| {
                bs.plan_gen = bs.plan_gen.wrapping_add(1);
                bs.pending_plan = None;
                if let Some(t) = bs.poll_timer.take() {
                    t.stop();
                }
                std::mem::take(&mut bs.startup_recovery_mode)
            });
            reset_bisect_dialog_ui(&u);
            u.set_show_bisect(false);
            if exit_startup_window {
                toast(&u, "恢复已完成，请重新打开 Glaze 进入正常模式");
                u.invoke_quit();
            }
        });
    }

    // 8. bisect-exit-with-record：
    //    仅在无运行中 worker 的 RecoveryRequired 阶段生效；在保持 ACTIVE_BISECT 锁定的前提下
    //    设置保留记录退出许可并触发 `ui.invoke_quit()`（由根的关闭保护统一核验）。
    {
        let u = ui.as_weak();
        ui.on_bisect_exit_with_record(move || {
            let Some(u) = u.upgrade() else { return };
            if worker_is_running(&u) {
                toast(&u, "后台恢复任务正在运行，请等待收尾后再操作");
                return;
            }
            let allowed = {
                let mut guard = ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(op)
                        if op.stage == ActiveStage::RecoveryRequired && !op.worker_running =>
                    {
                        op.exit_with_record_confirmed = true;
                        true
                    }
                    _ => false,
                }
            };
            if !allowed {
                toast(&u, "当前不处于待恢复状态，无法执行保留记录退出");
                return;
            }
            log_warn!(
                "用户已确认在保留辅助排错恢复记录的前提下退出启动器（记录目录：{}）",
                scrub_for_log(&manual_bisect_dir().to_string_lossy())
            );
            u.invoke_quit();
        });
    }
}

fn is_concrete_debug_repr(dbg: &str) -> bool {
    let trimmed = dbg.trim();
    if trimmed.is_empty() {
        return false;
    }
    let rest = trimmed
        .strip_prefix("RecoveryId")
        .unwrap_or(trimmed)
        .trim();
    if rest.is_empty()
        || matches!(rest, "()" | "(..)" | "{}" | "{ .. }" | "{..}" | "..")
    {
        return false;
    }
    let lower = rest.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "(redacted)" | "(\"redacted\")" | "(opaque)" | "(\"opaque\")"
    ) {
        return false;
    }
    rest.chars().any(|c| c.is_ascii_alphanumeric())
}

fn extract_canonical_uuid(text: &str) -> Option<String> {
    let b = text.as_bytes();
    if b.len() < 36 {
        return None;
    }
    for i in 0..=(b.len() - 36) {
        if i > 0 && b[i - 1].is_ascii_hexdigit() {
            continue;
        }
        if i + 36 < b.len() && b[i + 36].is_ascii_hexdigit() {
            continue;
        }
        let s = &b[i..i + 36];
        if s[8] != b'-' || s[13] != b'-' || s[18] != b'-' || s[23] != b'-' {
            continue;
        }
        let ok = s
            .iter()
            .enumerate()
            .all(|(j, &ch)| matches!(j, 8 | 13 | 18 | 23) || ch.is_ascii_hexdigit());
        if ok {
            if let Ok(uuid) = std::str::from_utf8(s) {
                return Some(uuid.to_ascii_lowercase());
            }
        }
    }
    None
}

fn parse_debug_quoted_str(quoted: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = quoted.chars();
    let mut closed = false;
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(esc) = chars.next() {
                out.push(esc);
            }
        } else if ch == '"' {
            closed = true;
            break;
        } else {
            out.push(ch);
        }
    }
    if !closed {
        return None;
    }
    let val = out.trim();
    if val.is_empty() || val == ".." {
        None
    } else {
        Some(val.to_ascii_lowercase())
    }
}

fn extract_debug_field_value(dbg: &str, key: &str) -> Option<String> {
    let bytes = dbg.as_bytes();
    for (pos, _) in dbg.match_indices(key) {
        if pos > 0 && !matches!(bytes[pos - 1], b'{' | b',' | b' ' | b'\t' | b'\n') {
            continue;
        }
        let after = dbg[pos + key.len()..].trim_start();
        let Some(after) = after.strip_prefix(':') else {
            continue;
        };
        let after = after.trim_start();
        if let Some(quoted) = after.strip_prefix('"') {
            if let Some(val) = parse_debug_quoted_str(quoted) {
                return Some(val);
            }
            continue;
        }
        if let Some(quoted) = after.strip_prefix("Some(\"") {
            if let Some(val) = parse_debug_quoted_str(quoted) {
                return Some(val);
            }
            continue;
        }
        let end = after
            .find(|c: char| matches!(c, ',' | '}' | ')' | ' ' | '\t' | '\n'))
            .unwrap_or(after.len());
        let val = after[..end].trim();
        if !val.is_empty() && !matches!(val, ".." | "None") {
            return Some(val.to_ascii_lowercase());
        }
    }
    None
}

fn parse_debug_identity_field(dbg: &str) -> Option<String> {
    const STABLE_KEYS: &[&str] = &[
        "tx_id",
        "transaction_id",
        "journal_id",
        "journal_dir",
        "tx_dir",
        "journal_path",
        "dir",
        "path",
        "uuid",
        "id",
    ];
    for &key in STABLE_KEYS {
        if let Some(val) = extract_debug_field_value(dbg, key) {
            if let Some(uuid) = extract_canonical_uuid(&val) {
                return Some(format!("uuid:{uuid}"));
            }
            return Some(format!("dbg:{key}:{val}"));
        }
    }
    extract_canonical_uuid(dbg).map(|uuid| format!("uuid:{uuid}"))
}

fn extract_detail_identity(detail: &str) -> Option<String> {
    const LABELS: &[&str] = &[
        "事务 id",
        "事务id",
        "事务标识",
        "事务编号",
        "事务目录",
        "日志目录",
        "记录目录",
        "日志文件",
        "记录文件",
        "tx_id",
        "tx id",
        "transaction_id",
        "transaction id",
        "journal_id",
        "journal_dir",
        "journal_path",
        "tx_dir",
    ];
    for raw_line in detail.lines() {
        let trimmed = raw_line
            .trim()
            .trim_start_matches(['•', '-', '*', '·'])
            .trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        for &label in LABELS {
            if lower.starts_with(label) {
                let rest = trimmed[label.len()..].trim_start();
                let val_raw = rest
                    .strip_prefix(':')
                    .or_else(|| rest.strip_prefix('：'))
                    .or_else(|| rest.strip_prefix('='))
                    .map(str::trim);
                if let Some(val_raw) = val_raw.filter(|s| !s.is_empty()) {
                    if let Some(uuid) = extract_canonical_uuid(val_raw) {
                        return Some(format!("uuid:{uuid}"));
                    }
                    let base = val_raw
                        .split(['（', '(', '|'])
                        .next()
                        .unwrap_or(val_raw)
                        .trim()
                        .trim_end_matches(['.', '。', ',', '，', ';', '；']);
                    if !base.is_empty() {
                        return Some(format!("detail:{}", base.to_ascii_lowercase()));
                    }
                }
            }
        }
    }
    extract_canonical_uuid(detail).map(|uuid| format!("uuid:{uuid}"))
}

fn extract_recovery_identity(entry: &RecoveryEntry) -> RecoveryIdentity {
    let (exact_opaque, debug_stable) = match &entry.id {
        RecoveryIdHandle::Real(real) => {
            let dbg = format!("{real:?}");
            let exact = is_concrete_debug_repr(&dbg).then(|| format!("real:{dbg}"));
            let stable = parse_debug_identity_field(&dbg);
            (exact, stable)
        }
        #[cfg(test)]
        RecoveryIdHandle::Fake(fake) => {
            let trimmed = fake.trim();
            let exact = (!trimmed.is_empty()).then(|| format!("fake:{trimmed}"));
            let stable = extract_canonical_uuid(trimmed).map(|uuid| format!("uuid:{uuid}"));
            (exact, stable)
        }
    };
    let stable_journal_id = debug_stable.or_else(|| extract_detail_identity(&entry.view.recovery_detail));
    RecoveryIdentity {
        exact_opaque,
        stable_journal_id,
    }
}

fn find_matching_recovery_index(
    expected: &RecoveryIdentity,
    candidates: &[RecoveryEntry],
) -> Option<usize> {
    // 1. 优先按完整不透明 ID 精确唯一匹配
    if let Some(exp_exact) = expected.exact_opaque.as_deref() {
        let mut matched = None;
        let mut count = 0usize;
        for (i, c) in candidates.iter().enumerate() {
            if extract_recovery_identity(c).exact_opaque.as_deref() == Some(exp_exact) {
                matched = Some(i);
                count += 1;
            }
        }
        if count == 1 {
            return matched;
        }
        if count > 1 {
            return None;
        }
    }

    // 2. 同一日志追加记录导致最新不透明 ID 变化时，仅按明确事务/日志标识唯一核对；
    //    严禁按 target_label 匹配或默认回退到其他事务。
    if let Some(exp_stable) = expected.stable_journal_id.as_deref() {
        let mut matched = None;
        let mut count = 0usize;
        for (i, c) in candidates.iter().enumerate() {
            if extract_recovery_identity(c).stable_journal_id.as_deref() == Some(exp_stable) {
                matched = Some(i);
                count += 1;
            }
        }
        if count == 1 {
            return matched;
        }
    }

    None
}

fn refresh_after_recover_failure(
    expected: &RecoveryIdentity,
    fallback_view: View,
    base_error: String,
) -> RecoverWorkerOutcome {
    match run_discover() {
        Ok(mut refreshed) if !refreshed.is_empty() => {
            if let Some(idx) = find_matching_recovery_index(expected, &refreshed) {
                if idx != 0 {
                    let item = refreshed.remove(idx);
                    refreshed.insert(0, item);
                }
                let mut disp = refreshed[0].view.clone();
                if disp.recovery_detail.trim().is_empty()
                    && !fallback_view.recovery_detail.trim().is_empty()
                {
                    disp.recovery_detail = fallback_view.recovery_detail;
                }
                RecoverWorkerOutcome::Failed {
                    recoveries: refreshed,
                    session: None,
                    view: Some(Box::new(disp)),
                    error: base_error,
                }
            } else {
                let first = refreshed[0].view.clone();
                RecoverWorkerOutcome::Failed {
                    recoveries: refreshed,
                    session: None,
                    view: Some(Box::new(first)),
                    error: format!(
                        "{base_error}；同时检测到待恢复事务列表已变化，请核对更新后的事务详情后重新勾选确认。"
                    ),
                }
            }
        }
        Ok(_) => RecoverWorkerOutcome::Failed {
            recoveries: Vec::new(),
            session: None,
            view: Some(Box::new(fallback_view)),
            error: format!(
                "{base_error}（刷新恢复列表未发现可重试记录，已保持锁定，请检查恢复记录目录后重试）"
            ),
        },
        Err(d_err) => RecoverWorkerOutcome::Failed {
            recoveries: Vec::new(),
            session: None,
            view: Some(Box::new(fallback_view)),
            error: format!("{base_error}；且刷新最新恢复列表失败（已保守锁定）：{d_err}"),
        },
    }
}

fn perform_recovery_step(
    expected_identity: Option<RecoveryIdentity>,
    active_session: Option<ActiveSessionState>,
) -> RecoverWorkerOutcome {
    // 1. 存在活跃 Session 时必须优先通过 finish(&mut session) 恢复并保持 Session 可达；
    //    绝不调用会触发自身互斥 Busy 的 recover(id)。
    if let Some(mut active) = active_session {
        return match run_finish(&mut active.session) {
            Ok(view) if matches!(view.phase, Phase::Finished) => {
                drop(active);
                RecoverWorkerOutcome::AllCleared(Box::new(view))
            }
            Ok(view) => RecoverWorkerOutcome::Failed {
                recoveries: Vec::new(),
                session: Some(active),
                view: Some(Box::new(view)),
                error: "会话恢复未进入完成状态，已保持锁定，请核对文件与占用状态后重试。"
                    .to_string(),
            },
            Err(err) => {
                let view = active.session.view();
                RecoverWorkerOutcome::Failed {
                    recoveries: Vec::new(),
                    session: Some(active),
                    view: Some(Box::new(view)),
                    error: format!("恢复当前排错会话失败：{err}"),
                }
            }
        };
    }

    // 2. 无活跃 Session 时，每次重试都从 discover() 获取最新真实不透明 RecoveryId，不沿用旧失效 ID。
    let latest = match run_discover() {
        Ok(found) => found,
        Err(err) => {
            return RecoverWorkerOutcome::Failed {
                recoveries: Vec::new(),
                session: None,
                view: None,
                error: format!("读取最新恢复事务记录失败，已保持锁定：{err}"),
            };
        }
    };

    if latest.is_empty() {
        return RecoverWorkerOutcome::AllCleared(Box::new(View {
            phase: Phase::Finished,
            target_label: String::new(),
            status: "复查未发现遗留的辅助排错事务，已解除常规操作锁定。".to_string(),
            groups: Vec::new(),
            candidates: Vec::new(),
            history: Vec::new(),
            changed_files: Vec::new(),
            warnings: Vec::new(),
            recovery_detail: String::new(),
            round_id: 0,
            can_execute: false,
        }));
    }

    let Some(expected) = expected_identity else {
        return RecoverWorkerOutcome::NeedsConfirmation {
            recoveries: latest,
            error: "已重新发现待恢复事务，请核对下方目标与详情后重新勾选确认并点击「重试恢复」。"
                .to_string(),
        };
    };

    let Some(pick_idx) = find_matching_recovery_index(&expected, &latest) else {
        return RecoverWorkerOutcome::NeedsConfirmation {
            recoveries: latest,
            error: "检测到待恢复事务已变化（原事务已不存在或发现其他事务），已取消自动恢复；请核对新的事务详情后重新勾选确认并点击「重试恢复」。".to_string(),
        };
    };

    let chosen_id = latest[pick_idx].id.clone();
    let chosen_fallback = latest[pick_idx].view.clone();

    match run_recover(&chosen_id) {
        Ok(view) => {
            if matches!(view.phase, Phase::RecoveryRequired) {
                refresh_after_recover_failure(
                    &expected,
                    view,
                    "恢复未完全通过安全核验，请查看下方异常详情与手动恢复路径。".to_string(),
                )
            } else {
                match run_discover() {
                    Ok(remaining) if remaining.is_empty() => {
                        RecoverWorkerOutcome::AllCleared(Box::new(view))
                    }
                    Ok(remaining) => RecoverWorkerOutcome::MoreRemaining {
                        recoveries: remaining,
                    },
                    Err(d_err) => RecoverWorkerOutcome::Failed {
                        recoveries: Vec::new(),
                        session: None,
                        view: Some(Box::new(view)),
                        error: format!(
                            "单条事务已恢复，但复查剩余恢复记录失败（已保守锁定）：{d_err}"
                        ),
                    },
                }
            }
        }
        Err(err) => refresh_after_recover_failure(
            &expected,
            chosen_fallback,
            format!("恢复事务失败：{err}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;
    use std::io::Write as _;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Instant;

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

    fn set_hooks(hooks: Option<TestBisectHooks>) {
        *TEST_BISECT_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hooks;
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

    fn create_synthetic_fabric_instance(game_root: &Path, id: &str) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(vdir.join("mods")).unwrap();
        std::fs::write(
            vdir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","type":"release","clientVersion":"1.21.1","mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient","libraries":[{{"name":"net.fabricmc:fabric-loader:0.16.14"}}]}}"#
            ),
        )
        .unwrap();
    }

    fn write_synthetic_fabric_jar(
        path: &Path,
        id: &str,
        name: &str,
        version: &str,
        depends_json: Option<&str>,
    ) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("fabric.mod.json", opt).unwrap();
        let body = match depends_json {
            Some(dep) => format!(
                r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}","depends":{dep}}}"#
            ),
            None => format!(
                r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}"}}"#
            ),
        };
        zw.write_all(body.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    fn sample_view(phase: Phase, can_execute: bool, round_id: u64) -> View {
        View {
            phase,
            target_label: "InstA (1.21.1 · Fabric)".to_string(),
            status: "合成状态".to_string(),
            groups: vec![
                GroupView {
                    label: "组 1（moda + modb）".to_string(),
                    files: vec!["mod_a.jar".to_string(), "mod_b.jar".to_string()],
                },
                GroupView {
                    label: "组 2（modc）".to_string(),
                    files: vec!["mod_c.jar".to_string()],
                },
            ],
            candidates: vec!["组 1（moda + modb）".to_string()],
            history: Vec::new(),
            changed_files: vec!["mod_c.jar -> mod_c.jar.disabled".to_string()],
            warnings: Vec::new(),
            recovery_detail: String::new(),
            round_id,
            can_execute,
        }
    }

    fn sample_round(round_id: u64) -> RoundView {
        RoundView {
            round_id,
            keep: vec!["组 1（moda + modb）".to_string()],
            disable: vec!["组 2（modc）".to_string()],
            changed_files: vec!["mod_c.jar -> mod_c.jar.disabled".to_string()],
            warning: "请确认外部游戏已关闭".to_string(),
        }
    }

    #[test]
    fn sanitize_helpers_strip_control_chars_and_preserve_multiline_detail() {
        let inline = sanitize_inline("a\r\n\t\x07b   c", 64);
        assert_eq!(inline, "a b c");
        assert!(!inline.chars().any(|c| c.is_control()));

        let multi = sanitize_multiline("line1\r\n\x07line2\nline3", 64);
        assert_eq!(multi, "line1\nline2\nline3");

        assert!(matches!(feedback_from_code(0), Some(Feedback::Reproduced)));
        assert!(matches!(
            feedback_from_code(1),
            Some(Feedback::NotReproduced)
        ));
        assert!(matches!(
            feedback_from_code(2),
            Some(Feedback::Inconclusive)
        ));
        assert!(feedback_from_code(-1).is_none());
        assert!(feedback_from_code(3).is_none());
    }

    #[test]
    fn exit_with_record_allowed_only_on_idle_recovery_with_confirmation() {
        reset_test_state();
        assert!(!busy());
        assert!(!exit_with_record_allowed());

        // 活跃工作线程期间绝不允许
        set_active(ActiveBisect {
            op_gen: 1,
            stage: ActiveStage::RecoveryRequired,
            worker_running: true,
            target_label: "InstA".into(),
            progress: None,
            exit_with_record_confirmed: true,
        });
        assert!(busy());
        assert!(!exit_with_record_allowed());

        // 未经明确确认的 RecoveryRequired 绝不允许
        set_active(ActiveBisect {
            op_gen: 2,
            stage: ActiveStage::RecoveryRequired,
            worker_running: false,
            target_label: "InstA".into(),
            progress: None,
            exit_with_record_confirmed: false,
        });
        assert!(busy());
        assert!(!exit_with_record_allowed());

        // 非 RecoveryRequired 阶段（如 AwaitingFeedback）即使标志为 true 也绝不允许
        set_active(ActiveBisect {
            op_gen: 3,
            stage: ActiveStage::AwaitingFeedback,
            worker_running: false,
            target_label: "InstA".into(),
            progress: None,
            exit_with_record_confirmed: true,
        });
        assert!(busy());
        assert!(!exit_with_record_allowed());

        // 仅无 worker 的 RecoveryRequired 且明确确认后才放行退出，同时保持 busy() == true
        set_active(ActiveBisect {
            op_gen: 4,
            stage: ActiveStage::RecoveryRequired,
            worker_running: false,
            target_label: "InstA".into(),
            progress: None,
            exit_with_record_confirmed: true,
        });
        assert!(busy());
        assert!(exit_with_record_allowed());

        reset_test_state();
    }

    #[test]
    fn recovery_identity_matches_exact_and_stable_journal_without_target_label_fallback() {
        let mk = |id: &str, label: &str, detail: &str| {
            let mut v = sample_view(Phase::RecoveryRequired, false, 1);
            v.target_label = label.to_string();
            v.recovery_detail = detail.to_string();
            RecoveryEntry {
                id: RecoveryIdHandle::Fake(id.to_string()),
                view: v,
            }
        };

        // 1. 精确不透明 ID 唯一匹配
        let e1 = mk(
            "rec-1",
            "InstA (1.21.1 · Fabric)",
            "事务 ID：11111111-1111-4111-8111-111111111111",
        );
        let id1 = extract_recovery_identity(&e1);
        let list_same = vec![
            mk(
                "rec-other",
                "InstA (1.21.1 · Fabric)",
                "事务 ID：22222222-2222-4222-8222-222222222222",
            ),
            mk(
                "rec-1",
                "InstA (1.21.1 · Fabric)",
                "事务 ID：11111111-1111-4111-8111-111111111111",
            ),
        ];
        assert_eq!(find_matching_recovery_index(&id1, &list_same), Some(1));

        // 2. 同一日志追加记录后不透明 ID 变化：按明确 UUID 唯一核对到最新条目
        let list_rotated = vec![mk(
            "rec-1-seq2",
            "InstA (1.21.1 · Fabric)",
            "事务 ID：11111111-1111-4111-8111-111111111111（序号 2）",
        )];
        assert_eq!(find_matching_recovery_index(&id1, &list_rotated), Some(0));

        // 3. 不同事务即便 target_label 完全一致，也绝不允许匹配或回退到 index 0
        let list_diff_same_label = vec![mk(
            "rec-2",
            "InstA (1.21.1 · Fabric)",
            "事务 ID：99999999-9999-4999-8999-999999999999",
        )];
        assert_eq!(
            find_matching_recovery_index(&id1, &list_diff_same_label),
            None
        );

        // 4. 重复/歧义标识必须保守拒绝
        let list_ambiguous = vec![
            mk(
                "rec-a",
                "InstA (1.21.1 · Fabric)",
                "事务 ID：11111111-1111-4111-8111-111111111111",
            ),
            mk(
                "rec-b",
                "InstA (1.21.1 · Fabric)",
                "事务 ID：11111111-1111-4111-8111-111111111111",
            ),
        ];
        assert_eq!(find_matching_recovery_index(&id1, &list_ambiguous), None);

        // 5. Debug 稳定字段解析忽略 head_hash/seq，并拒绝脱敏占位输出
        assert!(!is_concrete_debug_repr("RecoveryId(..)"));
        assert!(!is_concrete_debug_repr("RecoveryId { .. }"));
        assert!(is_concrete_debug_repr(
            r#"RecoveryId { tx_id: "11111111-1111-4111-8111-111111111111", head_hash: "abcd" }"#
        ));
        let stable_a = parse_debug_identity_field(
            r#"RecoveryId { tx_id: "11111111-1111-4111-8111-111111111111", head_hash: "aaaa", seq: 2 }"#,
        );
        let stable_b = parse_debug_identity_field(
            r#"RecoveryId { tx_id: "11111111-1111-4111-8111-111111111111", head_hash: "bbbb", seq: 3 }"#,
        );
        assert_eq!(stable_a, stable_b);
        assert_eq!(
            stable_a.as_deref(),
            Some("uuid:11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn next_round_finished_hint_detects_single_group_and_converged_only() {
        let multi = sample_view(Phase::Ready, true, 1);
        assert!(is_next_round_finished_hint("Finished", &multi));
        assert!(is_next_round_finished_hint("排错已结束，无可拆分轮次", &multi));
        assert!(!is_next_round_finished_hint("文件被占用", &multi));
        assert!(!is_next_round_finished_hint("Busy", &multi));

        let mut single = sample_view(Phase::Ready, true, 1);
        single.groups.truncate(1);
        assert!(is_next_round_finished_hint("任意错误", &single));
    }

    #[test]
    #[ignore = "G12 isolated Slint callback integration"]
    fn bisect_callbacks() {
        reset_test_state();
        crate::ui::version::cloning::reset_test_state();
        crate::ui::version::saves::reset_test_state();
        crate::ui::version::upgrade::reset_test_state();
        crate::ui::version::health::reset_test_state();
        crate::ui::version::missing::reset_test_state();
        crate::ui::mods::reset_test_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("project directory")
            .join("Temp")
            .join(format!("g12-{}", uuid::Uuid::new_v4()));
        let launcher_dir = root.join("launcher");
        let root_a = root.join("root-a");
        let root_b = root.join("root-b");
        std::fs::create_dir_all(&launcher_dir).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &launcher_dir);
        let _ = paths::init();
        configure_two_roots(&root_a, &root_b, true);

        // 合成最小可靠 Fabric 实例与 4 个启用 JAR（moda+modb 依赖同组、modc、modd）+ 1 个原禁用 JAR
        create_synthetic_fabric_instance(&root_a, "InstA");
        create_synthetic_fabric_instance(&root_a, "InstB");
        let mods_a = root_a.join("versions").join("InstA").join("mods");
        let mod_a = mods_a.join("mod_a.jar");
        let mod_b = mods_a.join("mod_b.jar");
        let mod_c = mods_a.join("mod_c.jar");
        let mod_d = mods_a.join("mod_d.jar");
        let kept_disabled = mods_a.join("kept_disabled.jar.disabled");
        write_synthetic_fabric_jar(&mod_a, "moda", "Mod A", "1.0.0", None);
        write_synthetic_fabric_jar(
            &mod_b,
            "modb",
            "Mod B",
            "1.0.0",
            Some(r#"{"moda":">=1.0.0"}"#),
        );
        write_synthetic_fabric_jar(&mod_c, "modc", "Mod C", "1.0.0", None);
        write_synthetic_fabric_jar(&mod_d, "modd", "Mod D", "1.0.0", None);
        write_synthetic_fabric_jar(&kept_disabled, "keptoff", "Kept Off", "1.0.0", None);

        let ui = AppWindow::new().unwrap();
        ui.set_cfg_isolation(true);
        let state = Rc::new(RefCell::new(AppState {
            root: launcher_dir.clone(), versions: Vec::new(), manifest: Vec::new(),
            accounts: Vec::new(), sel: None, dl_filter: String::new(), dl_search: String::new(),
            ip_edited: false, res_cat: 0, res_q: String::new(), res_all_mc: false,
            res_loader: "auto".into(), res_sort: 0, res_src: 0, res_page: 1,
        }));
        crate::ui::home::bind(&ui, state.clone());
        crate::ui::settings::bind(&ui, state.clone());
        crate::ui::version::bind(&ui, state.clone());
        crate::ui::resource::bind(&ui, state.clone());
        crate::ui::install::bind(&ui, state.clone());
        crate::ui::mods::bind(&ui);
        crate::ui::downloads::bind(&ui);
        crate::ui::update::bind(&ui);
        crate::ui::shell::bind(&ui, state.clone());
        {
            let mut st = state.borrow_mut();
            crate::ui::common::rescan_into(&ui, &mut st);
            crate::ui::common::refresh_dl(&ui, &st);
        }
        let quit_calls = Arc::new(AtomicUsize::new(0));
        {
            let qc = Arc::clone(&quit_calls);
            ui.on_quit(move || {
                qc.fetch_add(1, Ordering::SeqCst);
            });
        }

        // ===== 1. 未选版本打开：拒绝并提示 =====
        ui.set_sel_name(SharedString::default());
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect(), "未选中实例不得打开辅助排错弹窗");
        assert!(ui.get_show_toast());

        // ===== 2. 真实核心端到端（隔离实例 + 合成最小可靠 JAR，无假钩子） =====
        set_hooks(None);
        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstA");
        ui.invoke_bisect_open();
        assert!(ui.get_show_bisect());
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "preview",
            Duration::from_secs(15),
            "真实核心预检超时或失败",
        );
        assert!(!busy(), "只读预检完成后不应占锁");
        assert!(!ui.get_bisect_busy());
        assert!(
            ui.get_bisect_can_execute(),
            "可靠 Fabric 隔离实例应允许执行，warnings={:?}",
            (0..ui.get_bisect_warnings().row_count())
                .filter_map(|i| ui.get_bisect_warnings().row_data(i))
                .collect::<Vec<_>>()
        );
        assert!(ui.get_bisect_groups().row_count() >= 2);
        assert!(mod_a.is_file() && mod_b.is_file() && mod_c.is_file() && mod_d.is_file());
        assert!(kept_disabled.is_file());

        // 开始会话（仅写事务日志 + 首轮预览，不改名任何 Mod）
        ui.invoke_bisect_begin();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "ready",
            Duration::from_secs(15),
            "真实核心 begin + next_round 超时",
        );
        assert!(busy(), "进入活跃会话后必须持有 ACTIVE_BISECT");
        assert!(ui.get_bisect_busy());
        assert!(!exit_with_record_allowed());
        assert!(ui.get_bisect_round_id() >= 1);
        assert!(ui.get_bisect_round_changed_files().row_count() > 0);
        // G12 reverse mutual exclusion: actual callbacks may not mutate the instance or
        // switch the target, even if their Slint button would normally be disabled.
        let assert_reverse = |label: &str| {
            assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("辅助排错"),
                "{label}: expected G12 guard, got {:?}", ui.get_toast_text());
            clear_toast(&ui);
        };
        clear_toast(&ui);
        ui.invoke_select_version("InstB".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstA"); assert_reverse("select_version");
        ui.invoke_switch_root("r_b".into());
        assert_eq!(settings::Settings::load().active_root, "r_a"); assert_reverse("switch_root");
        ui.invoke_launch(); assert!(!ui.get_launching()); assert_reverse("launch");
        ui.invoke_open_health(); assert!(!ui.get_show_health()); assert_reverse("health");
        ui.invoke_open_clone(); assert!(!ui.get_show_clone()); assert_reverse("clone");
        ui.invoke_open_saves(); assert!(!ui.get_show_saves()); assert_reverse("saves");
        ui.invoke_open_upgrade(); assert!(!ui.get_show_upgrade()); assert_reverse("upgrade");
        ui.invoke_open_loader(); assert!(!ui.get_show_loader()); assert_reverse("loader");
        ui.invoke_prepare_delete(); assert!(!ui.get_show_del()); assert_reverse("delete");
        ui.invoke_mod_batch_update(); assert!(!ui.get_mod_batch_busy()); assert_reverse("mod batch");
        ui.invoke_mod_toggle(0); assert_reverse("mod toggle");
        assert_eq!(crate::window_state::handle_close_request(&ui), slint::CloseRequestResponse::KeepWindowShown);
        assert_reverse("Alt+F4");

        assert!(
            mod_a.is_file() && mod_b.is_file() && mod_c.is_file() && mod_d.is_file(),
            "begin 阶段绝不能提前改名任何 Mod"
        );

        // Ready 态直接 close 必须被拒绝
        clear_toast(&ui);
        ui.invoke_bisect_close();
        assert!(ui.get_show_bisect(), "活跃会话中不得直接关闭弹窗");
        assert!(busy());
        assert!(ui.get_show_toast());

        // 应用本轮改名 -> AwaitingFeedback
        ui.invoke_bisect_apply();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "awaiting",
            Duration::from_secs(15),
            "真实核心 apply_round 超时",
        );
        assert!(busy(), "等待外部测试反馈期间必须持续持有锁");
        assert!(kept_disabled.is_file(), "原已禁用文件必须保持禁用不变");
        let disabled_now = [&mod_a, &mod_b, &mod_c, &mod_d]
            .iter()
            .filter(|p| !p.exists())
            .count();
        assert!(disabled_now >= 1, "应用本轮后至少应临时禁用一个 Mod");

        // 非法反馈码必须被拒绝
        clear_toast(&ui);
        ui.invoke_bisect_feedback(99);
        assert_eq!(ui.get_bisect_phase().as_str(), "awaiting");
        assert!(ui.get_show_toast());

        // 合法反馈（0 = Reproduced）-> 先恢复原状再进下一轮或完成
        ui.invoke_bisect_feedback(0);
        wait_until(
            &ui,
            |u| {
                !u.get_bisect_working()
                    && matches!(u.get_bisect_phase().as_str(), "ready" | "finished")
            },
            Duration::from_secs(15),
            "真实核心 feedback + restore 超时",
        );
        assert!(
            mod_a.is_file() && mod_b.is_file() && mod_c.is_file() && mod_d.is_file(),
            "反馈后必须先完整恢复全部原启用 Mod"
        );
        assert!(kept_disabled.is_file());

        // 若仍处于 ready，调用 finish 结束并释放锁
        if ui.get_bisect_phase().as_str() == "ready" {
            ui.invoke_bisect_finish();
            wait_until(
                &ui,
                |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
                Duration::from_secs(15),
                "真实核心 finish 超时",
            );
        }
        assert!(!busy(), "完成后必须释放 ACTIVE_BISECT");
        assert!(!ui.get_bisect_busy());
        assert!(!exit_with_record_allowed());
        assert!(mod_a.is_file() && mod_b.is_file() && mod_c.is_file() && mod_d.is_file());
        assert!(kept_disabled.is_file());

        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        // ===== 3. 真实核心共享目录：只读预览且阻止执行 =====
        configure_two_roots(&root_a, &root_b, false);
        ui.invoke_bisect_open();
        wait_until(
            &ui,
            |u| {
                !u.get_bisect_working()
                    && matches!(u.get_bisect_phase().as_str(), "preview" | "error")
            },
            Duration::from_secs(15),
            "共享目录真实预检超时",
        );
        assert!(!busy());
        assert!(!ui.get_bisect_can_execute(), "共享目录绝不允许执行");
        clear_toast(&ui);
        ui.invoke_bisect_begin();
        assert!(!busy(), "共享目录点击 begin 必须被拒绝");
        ui.invoke_bisect_close();
        configure_two_roots(&root_a, &root_b, true);

        // ===== 4. 假钩子：可取消预检、不可取消会话恢复（优先 finish 且不调 recover）、保留记录退出 =====
        let (prev_in_tx, prev_in_rx) = mpsc::channel::<()>();
        let (prev_go_tx, prev_go_rx) = mpsc::channel::<()>();
        let prev_in_tx = Mutex::new(Some(prev_in_tx));
        let prev_go_rx = Mutex::new(prev_go_rx);

        let (rec_in_tx, rec_in_rx) = mpsc::channel::<()>();
        let (rec_go_tx, rec_go_rx) = mpsc::channel::<()>();
        let rec_in_tx = Mutex::new(Some(rec_in_tx));
        let rec_go_rx = Mutex::new(rec_go_rx);
        let finish_calls = Arc::new(AtomicUsize::new(0));
        let recover_calls = Arc::new(AtomicUsize::new(0));
        let fail_apply_once = Arc::new(AtomicBool::new(true));

        let make_race_hooks = {
            let finish_calls = Arc::clone(&finish_calls);
            let recover_calls = Arc::clone(&recover_calls);
            let fail_apply_once = Arc::clone(&fail_apply_once);
            TestBisectHooks {
                preview: Arc::new(move |_target, prog| {
                    if let Some(tx) = prev_in_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                        let _ = prev_go_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5));
                        if prog.cancelled() {
                            return Err("已取消预检".into());
                        }
                    }
                    Ok(FakePlan {
                        view: sample_view(Phase::Ready, true, 0),
                    })
                }),
                begin: Arc::new(|_plan, _prog| {
                    Ok(FakeSession {
                        view: sample_view(Phase::Ready, true, 1),
                    })
                }),
                next_round: Arc::new(|_s| {
                    Ok(FakeRoundPreview {
                        view: sample_round(1),
                    })
                }),
                apply_round: Arc::new(move |s, _r, _prog| {
                    if fail_apply_once.swap(false, Ordering::SeqCst) {
                        s.view.phase = Phase::RecoveryRequired;
                        s.view.recovery_detail =
                            "mod_c.jar 改名中断；原名 mod_c.jar，临时名 mod_c.jar.disabled"
                                .to_string();
                        return Err("模拟改名后校验异常".into());
                    }
                    s.view.phase = Phase::AwaitingFeedback;
                    s.view.round_id = 1;
                    Ok(s.view.clone())
                }),
                feedback: Arc::new(|s, _rid, _ans| {
                    s.view.phase = Phase::Finished;
                    Ok(s.view.clone())
                }),
                finish: Arc::new(move |s| {
                    let n = finish_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        if let Some(tx) = rec_in_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = rec_go_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5));
                        return Err("外部文件仍被占用，会话恢复失败".into());
                    }
                    s.view.phase = Phase::Finished;
                    Ok(s.view.clone())
                }),
                discover: Arc::new(|| {
                    let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                    v.recovery_detail = "不应在活跃 Session 期间调用 discover/recover".to_string();
                    Ok(vec![("rec-1".to_string(), v)])
                }),
                recover: Arc::new(move |_id| {
                    recover_calls.fetch_add(1, Ordering::SeqCst);
                    Err("Busy: 活跃会话期间禁止调用 recover".into())
                }),
            }
        };
        set_hooks(Some(make_race_hooks));

        // 4A. 预检取消：请求取消后不得提前解锁，直到工作线程真正退出
        ui.invoke_bisect_open();
        prev_in_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("预检线程未启动");
        assert!(busy() && ui.get_bisect_working() && ui.get_bisect_can_cancel());
        ui.invoke_bisect_close();
        assert!(ui.get_bisect_cancelling());
        assert!(busy(), "取消收尾前不得提前释放锁");
        let _ = prev_go_tx.send(());
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && !u.get_show_bisect(),
            Duration::from_secs(10),
            "预检取消收尾超时",
        );
        assert!(!busy());

        // 4B. 正常预检 -> ABA / 上下文变化拒绝 begin
        ui.invoke_bisect_open();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "preview",
            Duration::from_secs(10),
            "假钩子预检超时",
        );
        ui.set_sel_name("InstB".into());
        clear_toast(&ui);
        ui.invoke_bisect_begin();
        assert!(!busy(), "切换实例后旧预检方案不得进入 begin");
        assert_eq!(ui.get_bisect_phase().as_str(), "error");
        ui.invoke_bisect_close();
        ui.set_sel_name("InstA".into());

        // 4C. begin -> apply 失败 -> RecoveryRequired（不解锁，展示恢复详情与手动路径）
        ui.invoke_bisect_open();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "preview",
            Duration::from_secs(10),
            "异常路径预检超时",
        );
        ui.invoke_bisect_begin();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "ready",
            Duration::from_secs(10),
            "异常路径 begin 超时",
        );
        ui.invoke_bisect_apply();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "apply 失败未进入 recovery",
        );
        assert!(busy(), "RecoveryRequired 必须持续保持锁定");
        assert!(!exit_with_record_allowed(), "未确认前绝不允许保留记录退出");
        assert!(ui.get_bisect_recovery_detail().as_str().contains("mod_c.jar"));
        assert!(ui.get_bisect_manual_path().as_str().contains("bisect"));
        // RecoveryRequired 直接 close 必须被拒绝
        clear_toast(&ui);
        ui.invoke_bisect_close();
        assert!(ui.get_show_bisect() && busy());

        // 4D. 恢复 worker 运行期间：不可取消且拒绝保留记录退出
        ui.invoke_bisect_recover();
        rec_in_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("恢复线程未进入");
        assert!(ui.get_bisect_working() && !ui.get_bisect_can_cancel());
        ui.invoke_bisect_close();
        assert!(!ui.get_bisect_cancelling(), "恢复阶段绝不允许取消");
        ui.invoke_bisect_exit_with_record();
        assert!(!exit_with_record_allowed(), "worker 运行中绝不允许保留记录退出");
        assert_eq!(quit_calls.load(Ordering::SeqCst), 0);
        let _ = rec_go_tx.send(());
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "首次恢复失败收尾超时",
        );
        assert!(busy());

        // 4E. 无 worker 的 RecoveryRequired：显式确认保留记录退出 -> 设置标志、保持 busy、调用 quit
        ui.invoke_bisect_exit_with_record();
        assert!(exit_with_record_allowed());
        assert!(busy(), "保留记录退出仍须保持常规操作阻断");
        assert_eq!(quit_calls.load(Ordering::SeqCst), 1);

        // 再次点击恢复成功（仍通过活跃 Session 的 finish(&mut session)，不调用 recover）
        ui.invoke_bisect_recover();
        assert!(
            !exit_with_record_allowed(),
            "重新进入恢复 worker 必须立即撤销退出许可"
        );
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
            Duration::from_secs(10),
            "二次恢复成功超时",
        );
        assert!(!busy());
        assert!(!exit_with_record_allowed());
        assert_eq!(
            finish_calls.load(Ordering::SeqCst),
            2,
            "活跃 Session 恢复必须经由 finish(&mut session) 重试并保持 Session 可达"
        );
        assert_eq!(
            recover_calls.load(Ordering::SeqCst),
            0,
            "活跃 Session 存在时绝不能调用自身互斥的 recover(id)"
        );
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        // ===== 5. startup_recovery：无记录放行 / 发现出错 fail-closed / 发现记录强制恢复 =====
        // 5A. 无记录 -> 解锁不弹窗
        set_hooks(Some(TestBisectHooks {
            preview: Arc::new(|_, _| Err("unused".into())),
            begin: Arc::new(|_, _| Err("unused".into())),
            next_round: Arc::new(|_| Err("unused".into())),
            apply_round: Arc::new(|_, _, _| Err("unused".into())),
            feedback: Arc::new(|_, _, _| Err("unused".into())),
            finish: Arc::new(|_| Err("unused".into())),
            discover: Arc::new(|| Ok(Vec::new())),
            recover: Arc::new(|_| Err("unused".into())),
        }));
        startup_recovery(&ui);
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && !busy(),
            Duration::from_secs(10),
            "无遗留事务的 startup_recovery 应自动解锁",
        );
        assert!(!ui.get_show_bisect());

        // 5B. discover 报错 -> fail-closed 进入 RecoveryRequired 并弹窗
        set_hooks(Some(TestBisectHooks {
            preview: Arc::new(|_, _| Err("unused".into())),
            begin: Arc::new(|_, _| Err("unused".into())),
            next_round: Arc::new(|_| Err("unused".into())),
            apply_round: Arc::new(|_, _, _| Err("unused".into())),
            feedback: Arc::new(|_, _, _| Err("unused".into())),
            finish: Arc::new(|_| Err("unused".into())),
            discover: Arc::new(|| Err("事务目录损坏".into())),
            recover: Arc::new(|_| Err("unused".into())),
        }));
        startup_recovery(&ui);
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "discover 出错必须 fail-closed 进入 recovery",
        );
        assert!(busy());
        assert!(ui.get_show_bisect());
        assert!(ui.get_bisect_error().as_str().contains("事务目录损坏"));
        reset_test_state();
        reset_bisect_dialog_ui(&ui);
        ui.set_show_bisect(false);

        // 5C. discover 返回遗留事务 -> 强制弹窗恢复 -> recover 成功后释放锁
        let startup_rec_cleared = Arc::new(AtomicBool::new(false));
        {
            let cleared_d = Arc::clone(&startup_rec_cleared);
            let cleared_r = Arc::clone(&startup_rec_cleared);
            set_hooks(Some(TestBisectHooks {
                preview: Arc::new(|_, _| Err("unused".into())),
                begin: Arc::new(|_, _| Err("unused".into())),
                next_round: Arc::new(|_| Err("unused".into())),
                apply_round: Arc::new(|_, _, _| Err("unused".into())),
                feedback: Arc::new(|_, _, _| Err("unused".into())),
                finish: Arc::new(|_| Err("unused".into())),
                discover: Arc::new(move || {
                    if cleared_d.load(Ordering::SeqCst) {
                        Ok(Vec::new())
                    } else {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 2);
                        v.recovery_detail = "启动发现遗留事务 #2".to_string();
                        Ok(vec![("startup-rec-2".to_string(), v)])
                    }
                }),
                recover: Arc::new(move |_| {
                    cleared_r.store(true, Ordering::SeqCst);
                    Ok(sample_view(Phase::Finished, false, 0))
                }),
            }));
        }
        startup_recovery(&ui);
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "startup_recovery 发现遗留事务未进入 recovery",
        );
        assert!(busy());
        assert!(ui.get_show_bisect());
        assert_eq!(ui.get_bisect_recovery_count(), 1);
        assert!(ui
            .get_bisect_recovery_detail()
            .as_str()
            .contains("启动发现遗留事务 #2"));
        ui.invoke_bisect_recover();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
            Duration::from_secs(10),
            "startup_recovery 执行恢复超时",
        );
        assert!(!busy());
        assert!(
            ui.get_bisect_status().as_str().contains("退出")
                && ui.get_bisect_status().as_str().contains("重新打开")
                && ui.get_bisect_status().as_str().contains("正常模式"),
            "startup_recovery 恢复完成后应提示退出重开 Glaze 进入正常模式，got={:?}",
            ui.get_bisect_status()
        );
        let quit_before_close = quit_calls.load(Ordering::SeqCst);
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());
        assert_eq!(
            quit_calls.load(Ordering::SeqCst),
            quit_before_close + 1,
            "启动恢复专用窗口关闭完成页应触发退出"
        );

        // 5D. 重启恢复失败后核心追加 RecoveryRequired 导致旧 ID 失效 -> 刷新列表并丢弃旧 ID，重试用新 ID 成功
        let stale_stage = Arc::new(AtomicUsize::new(1)); // 1=opaque-v1, 2=opaque-v2, 0=cleared
        let seen_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let stage_d = Arc::clone(&stale_stage);
            let stage_r = Arc::clone(&stale_stage);
            let seen_r = Arc::clone(&seen_ids);
            set_hooks(Some(TestBisectHooks {
                preview: Arc::new(|_, _| Err("unused".into())),
                begin: Arc::new(|_, _| Err("unused".into())),
                next_round: Arc::new(|_| Err("unused".into())),
                apply_round: Arc::new(|_, _, _| Err("unused".into())),
                feedback: Arc::new(|_, _, _| Err("unused".into())),
                finish: Arc::new(|_| Err("unused".into())),
                discover: Arc::new(move || match stage_d.load(Ordering::SeqCst) {
                    1 => {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                        v.recovery_detail =
                            "事务 ID：aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\n状态：首次发现"
                                .to_string();
                        Ok(vec![("opaque-v1".to_string(), v)])
                    }
                    2 => {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                        v.recovery_detail =
                            "事务 ID：aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\n状态：已追加 RecoveryRequired"
                                .to_string();
                        Ok(vec![("opaque-v2".to_string(), v)])
                    }
                    _ => Ok(Vec::new()),
                }),
                recover: Arc::new(move |id| {
                    seen_r.lock().unwrap().push(id.to_string());
                    let cur = stage_r.load(Ordering::SeqCst);
                    if cur == 1 && id == "opaque-v1" {
                        // 模拟文件占用失败并追加 RecoveryRequired，旧 ID 随即失效
                        stage_r.store(2, Ordering::SeqCst);
                        return Err("外部文件被占用".into());
                    }
                    if cur == 2 && id == "opaque-v2" {
                        stage_r.store(0, Ordering::SeqCst);
                        return Ok(sample_view(Phase::Finished, false, 0));
                    }
                    Err(format!("PlanStale: 收到失效 ID {id}"))
                }),
            }));
        }
        startup_recovery(&ui);
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "5D startup_recovery 超时",
        );
        // 首次点击：使用 opaque-v1 失败 -> 立即刷新恢复列表为 opaque-v2，保持锁定
        ui.invoke_bisect_recover();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "5D 首次恢复失败刷新超时",
        );
        assert!(busy(), "recover 失败后必须继续锁定所有业务");
        assert_eq!(ui.get_bisect_recovery_count(), 1);
        assert!(
            ui.get_bisect_recovery_detail()
                .as_str()
                .contains("已追加 RecoveryRequired"),
            "recover 失败后必须刷新为最新恢复记录详情"
        );
        // 二次点击：必须使用刷新后的最新 opaque-v2 成功，绝不复用旧失效 opaque-v1
        ui.invoke_bisect_recover();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
            Duration::from_secs(10),
            "5D 二次恢复超时",
        );
        assert!(!busy());
        assert_eq!(
            *seen_ids.lock().unwrap(),
            vec!["opaque-v1".to_string(), "opaque-v2".to_string()]
        );
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        // 5E. 重发现不同事务（即使 target_label 完全相同）必须拒绝自动恢复并要求用户重新明确确认
        let swap_state = Arc::new(AtomicUsize::new(1)); // 1=tx-a, 2=tx-b, 0=cleared
        let swap_recover_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let st_d = Arc::clone(&swap_state);
            let st_r = Arc::clone(&swap_state);
            let rec_ids = Arc::clone(&swap_recover_ids);
            set_hooks(Some(TestBisectHooks {
                preview: Arc::new(|_, _| Err("unused".into())),
                begin: Arc::new(|_, _| Err("unused".into())),
                next_round: Arc::new(|_| Err("unused".into())),
                apply_round: Arc::new(|_, _, _| Err("unused".into())),
                feedback: Arc::new(|_, _, _| Err("unused".into())),
                finish: Arc::new(|_| Err("unused".into())),
                discover: Arc::new(move || match st_d.load(Ordering::SeqCst) {
                    1 => {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                        v.target_label = "InstA (1.21.1 · Fabric)".to_string();
                        v.recovery_detail =
                            "事务 ID：11111111-1111-4111-8111-111111111111".to_string();
                        Ok(vec![("tx-a-v1".to_string(), v)])
                    }
                    2 => {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                        // 刻意使用完全相同的 target_label 验证绝不按 target_label 误恢复其他事务
                        v.target_label = "InstA (1.21.1 · Fabric)".to_string();
                        v.recovery_detail =
                            "事务 ID：22222222-2222-4222-8222-222222222222".to_string();
                        Ok(vec![("tx-b-v1".to_string(), v)])
                    }
                    _ => Ok(Vec::new()),
                }),
                recover: Arc::new(move |id| {
                    rec_ids.lock().unwrap().push(id.to_string());
                    st_r.store(0, Ordering::SeqCst);
                    Ok(sample_view(Phase::Finished, false, 0))
                }),
            }));
        }
        startup_recovery(&ui);
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "5E startup_recovery 超时",
        );
        // 模拟磁盘上原事务消失并出现不同事务（同 target_label）
        swap_state.store(2, Ordering::SeqCst);
        ui.invoke_bisect_recover();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "5E 事务变化等待重新确认超时",
        );
        assert!(busy(), "发现不同事务后必须保持锁定");
        assert!(
            swap_recover_ids.lock().unwrap().is_empty(),
            "重新发现不同事务时绝不能自动调用 recover 恢复其他实例"
        );
        assert!(ui
            .get_bisect_recovery_detail()
            .as_str()
            .contains("22222222-2222-4222-8222-222222222222"));
        assert!(ui.get_bisect_error().as_str().contains("重新勾选确认"));
        // 用户看到更新后的 tx-b 并再次明确确认后，才允许恢复 tx-b-v1
        ui.invoke_bisect_recover();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
            Duration::from_secs(10),
            "5E 用户确认新事务后恢复超时",
        );
        assert!(!busy());
        assert_eq!(*swap_recover_ids.lock().unwrap(), vec!["tx-b-v1".to_string()]);
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        // 5F. 同一日志（明确 UUID 相同）外部刷新了不透明 ID -> 每次从 discover 取最新 ID 并直接恢复
        let ext_rot_state = Arc::new(AtomicUsize::new(1)); // 1=tx-c-v1, 2=tx-c-v2, 0=cleared
        let ext_rot_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let st_d = Arc::clone(&ext_rot_state);
            let st_r = Arc::clone(&ext_rot_state);
            let ids_r = Arc::clone(&ext_rot_ids);
            set_hooks(Some(TestBisectHooks {
                preview: Arc::new(|_, _| Err("unused".into())),
                begin: Arc::new(|_, _| Err("unused".into())),
                next_round: Arc::new(|_| Err("unused".into())),
                apply_round: Arc::new(|_, _, _| Err("unused".into())),
                feedback: Arc::new(|_, _, _| Err("unused".into())),
                finish: Arc::new(|_| Err("unused".into())),
                discover: Arc::new(move || match st_d.load(Ordering::SeqCst) {
                    1 => {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                        v.recovery_detail =
                            "事务 ID：33333333-3333-4333-8333-333333333333".to_string();
                        Ok(vec![("tx-c-v1".to_string(), v)])
                    }
                    2 => {
                        let mut v = sample_view(Phase::RecoveryRequired, false, 1);
                        v.recovery_detail =
                            "事务 ID：33333333-3333-4333-8333-333333333333（最新序号）"
                                .to_string();
                        Ok(vec![("tx-c-v2".to_string(), v)])
                    }
                    _ => Ok(Vec::new()),
                }),
                recover: Arc::new(move |id| {
                    ids_r.lock().unwrap().push(id.to_string());
                    if id == "tx-c-v2" {
                        st_r.store(0, Ordering::SeqCst);
                        Ok(sample_view(Phase::Finished, false, 0))
                    } else {
                        Err(format!("PlanStale: {id}"))
                    }
                }),
            }));
        }
        startup_recovery(&ui);
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "recovery",
            Duration::from_secs(10),
            "5F startup_recovery 超时",
        );
        ext_rot_state.store(2, Ordering::SeqCst);
        ui.invoke_bisect_recover();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
            Duration::from_secs(10),
            "5F 使用最新不透明 ID 恢复超时",
        );
        assert!(!busy());
        assert_eq!(*ext_rot_ids.lock().unwrap(), vec!["tx-c-v2".to_string()]);
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        // 5G. 单组预览阻断 + begin/next_round 返回 Finished 时正常调用 finish 并进入完成页（不卡死、不误进异常恢复）
        ui.set_sel_name("InstA".into());
        set_hooks(Some(TestBisectHooks {
            preview: Arc::new(|_, _| {
                let mut v = sample_view(Phase::Ready, true, 0);
                v.groups.truncate(1);
                Ok(FakePlan { view: v })
            }),
            begin: Arc::new(|_, _| Err("单组预览不得进入 begin".into())),
            next_round: Arc::new(|_| Err("unused".into())),
            apply_round: Arc::new(|_, _, _| Err("unused".into())),
            feedback: Arc::new(|_, _, _| Err("unused".into())),
            finish: Arc::new(|_| Err("unused".into())),
            discover: Arc::new(|| Ok(Vec::new())),
            recover: Arc::new(|_| Err("unused".into())),
        }));
        ui.invoke_bisect_open();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "preview",
            Duration::from_secs(10),
            "5G 单组预检超时",
        );
        assert!(!ui.get_bisect_can_execute(), "单组预览必须禁止执行");
        assert!(ui.get_bisect_status().as_str().contains("1 个"));
        ui.invoke_bisect_begin();
        assert!(!busy(), "单组点击 begin 必须被拒绝");
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        let sg_finish_calls = Arc::new(AtomicUsize::new(0));
        {
            let sg_fin = Arc::clone(&sg_finish_calls);
            set_hooks(Some(TestBisectHooks {
                preview: Arc::new(|_, _| {
                    Ok(FakePlan {
                        view: sample_view(Phase::Ready, true, 0),
                    })
                }),
                begin: Arc::new(|_, _| {
                    let mut v = sample_view(Phase::Ready, true, 0);
                    v.groups.truncate(1);
                    Ok(FakeSession { view: v })
                }),
                next_round: Arc::new(|_| Err("Finished: 仅 1 个依赖组，无法继续拆分".into())),
                apply_round: Arc::new(|_, _, _| Err("unused".into())),
                feedback: Arc::new(|_, _, _| Err("unused".into())),
                finish: Arc::new(move |s| {
                    sg_fin.fetch_add(1, Ordering::SeqCst);
                    s.view.phase = Phase::Finished;
                    s.view.status.clear();
                    Ok(s.view.clone())
                }),
                discover: Arc::new(|| Ok(Vec::new())),
                recover: Arc::new(|_| Err("unused".into())),
            }));
        }
        ui.invoke_bisect_open();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "preview",
            Duration::from_secs(10),
            "5G-2 预检超时",
        );
        ui.invoke_bisect_begin();
        wait_until(
            &ui,
            |u| !u.get_bisect_working() && u.get_bisect_phase().as_str() == "finished",
            Duration::from_secs(10),
            "5G-2 begin/next_round Finished 未正常进入完成页",
        );
        assert!(!busy(), "单组 Finished 自动结束后必须释放锁");
        assert_eq!(sg_finish_calls.load(Ordering::SeqCst), 1);
        assert!(
            ui.get_bisect_status().as_str().contains("不可拆分")
                || ui.get_bisect_status().as_str().contains("无法继续拆分"),
            "单组 Finished 应给出明确提示，got={:?}",
            ui.get_bisect_status()
        );
        ui.invoke_bisect_close();
        assert!(!ui.get_show_bisect());

        // ===== 6. 正向互斥检查（冲突模块忙碌时拒绝打开辅助排错） =====
        set_hooks(None);
        ui.set_sel_name("InstA".into());

        ui.set_del_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_del_busy(false);

        ui.set_mod_batch_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_mod_batch_busy(false);

        ui.set_mod_checking(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_mod_checking(false);

        ui.set_clone_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_clone_busy(false);

        ui.set_saves_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_saves_busy(false);

        ui.set_upgrade_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_upgrade_busy(false);

        ui.set_health_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_health_busy(false);

        ui.set_exp_busy(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_exp_busy(false);

        ui.set_launching(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_launching(false);

        ui.set_game_running(true);
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_game_running(false);

        ui.set_update_busy(true);
        ui.set_update_status("downloading".into());
        clear_toast(&ui);
        ui.invoke_bisect_open();
        assert!(!ui.get_show_bisect() && ui.get_show_toast());
        ui.set_update_busy(false);
        ui.set_update_status(SharedString::default());

        reset_test_state();
        let _ = std::fs::remove_dir_all(&root);
    }
}
