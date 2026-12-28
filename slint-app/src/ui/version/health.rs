//! 版本设置页 - 实例健康检查（G11）
//!
//! 只读诊断、预览与定向补全均调用冻结核心接口 `crate::mc::install::health`：
//! - 扫描阶段严格离线、只读，不占全局安装槽，但与所有写操作及游戏运行互斥；
//! - 修复阶段严格仅处理用户在二次确认清单中选定的缺失游戏文件，复用 `DownloadSlot::Install`
//!   并通过 `finish_if_owner` 保证旧工作线程不会误清后续任务槽位；
//! - 修复完成后通过全新的只读 `scan()` 进行真实复查，绝不通过本地删行模拟复查；
//! - 外部取消或上下文变更时立即废弃旧计划、请求取消活动任务并等待工作线程安全收尾。

use crate::mc::install::health::{
    self as backend, HealthAction, HealthError, HealthGroup, HealthIssue, HealthKind, HealthLevel,
    HealthPlan, HealthReport, HealthTarget, RepairOptions, RepairOutcome, RepairPreview,
};
use crate::prelude::*;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::cloning::{format_progress_text, path_eq, reverse_conflict_base};

const POLL_INTERVAL_MS: u64 = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePhase {
    Scanning,
    Repairing,
    Rechecking,
}

#[derive(Clone)]
struct ActiveHealthOp {
    op_gen: u64,
    phase: ActivePhase,
    target: HealthTarget,
    progress: net::Progress,
}

impl ActiveHealthOp {
    fn busy_text(&self) -> String {
        match self.phase {
            ActivePhase::Scanning => {
                format!(
                    "正在对「{}」执行健康检查，请等待完成或取消后再操作",
                    self.target.version
                )
            }
            ActivePhase::Repairing => {
                format!(
                    "正在定向补全「{}」的缺失文件，请等待完成或取消后再操作",
                    self.target.version
                )
            }
            ActivePhase::Rechecking => {
                format!(
                    "正在复查「{}」的修复结果，请等待完成或取消后再操作",
                    self.target.version
                )
            }
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
struct FakeHealthPlan {
    target: HealthTarget,
    report: HealthReport,
}

enum HealthPlanHandle {
    Real(Box<HealthPlan>),
    #[cfg(test)]
    Fake(Box<FakeHealthPlan>),
}

impl HealthPlanHandle {
    fn target(&self) -> &HealthTarget {
        match self {
            Self::Real(plan) => plan.target(),
            #[cfg(test)]
            Self::Fake(plan) => &plan.target,
        }
    }

    fn report(&self) -> &HealthReport {
        match self {
            Self::Real(plan) => plan.report(),
            #[cfg(test)]
            Self::Fake(plan) => &plan.report,
        }
    }
}

struct PendingRepair {
    plan_gen: u64,
    selected: Vec<String>,
    preview: RepairPreview,
    options: RepairOptions,
}

struct HealthUiState {
    plan_gen: u64,
    active_op_gen: Option<u64>,
    plan: Option<HealthPlanHandle>,
    extra_issues: Vec<HealthIssue>,
    selected: BTreeSet<String>,
    pending: Option<PendingRepair>,
    poll_timer: Option<slint::Timer>,
}

impl HealthUiState {
    const fn new() -> Self {
        Self {
            plan_gen: 0,
            active_op_gen: None,
            plan: None,
            extra_issues: Vec::new(),
            selected: BTreeSet::new(),
            pending: None,
            poll_timer: None,
        }
    }
}

static ACTIVE_HEALTH: Mutex<Option<ActiveHealthOp>> = Mutex::new(None);
static HEALTH_OP_GEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static HEALTH_STATE: RefCell<HealthUiState> = const { RefCell::new(HealthUiState::new()) };
    static HEALTH_APP_STATE: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

#[cfg(test)]
type ScanHookFn = Arc<
    dyn Fn(HealthTarget, &net::Progress) -> Result<FakeHealthPlan, HealthError> + Send + Sync,
>;

#[cfg(test)]
type PreviewHookFn =
    Arc<dyn Fn(&FakeHealthPlan, &[String]) -> Result<RepairPreview, HealthError> + Send + Sync>;

#[cfg(test)]
type RepairHookFn = Arc<
    dyn Fn(FakeHealthPlan, Vec<String>, RepairOptions, &net::Progress) -> Result<RepairOutcome, HealthError>
        + Send
        + Sync,
>;

#[cfg(test)]
#[derive(Clone)]
struct TestHealthHooks {
    scan: ScanHookFn,
    preview: PreviewHookFn,
    repair: RepairHookFn,
    fail_runtime_init: bool,
}

#[cfg(test)]
static TEST_HEALTH_HOOK: Mutex<Option<TestHealthHooks>> = Mutex::new(None);

#[cfg(test)]
fn get_test_health_hook() -> Option<TestHealthHooks> {
    TEST_HEALTH_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn active_health() -> Option<ActiveHealthOp> {
    ACTIVE_HEALTH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn try_begin_active(op: ActiveHealthOp) -> Result<(), String> {
    let mut guard = ACTIVE_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Err(existing.busy_text());
    }
    *guard = Some(op);
    Ok(())
}

fn transition_active_to_rechecking(op_gen: u64, recheck_prog: net::Progress) -> bool {
    let mut guard = ACTIVE_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    let Some(op) = guard.as_mut() else {
        return false;
    };
    if op.op_gen != op_gen || op.progress.cancelled() {
        return false;
    }
    op.phase = ActivePhase::Rechecking;
    op.progress = recheck_prog;
    true
}

fn clear_active(op_gen: u64) {
    let mut guard = ACTIVE_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = None;
    }
}

/// 当前是否有健康检查、定向修复或修复后复查工作线程在运行（报告就绪与确认页等待期间不占锁）。
pub(crate) fn busy() -> bool {
    ACTIVE_HEALTH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// 若当前正在执行健康检查相关后台任务，返回面向用户的中文提示。
pub(crate) fn busy_message_if_busy(u: &AppWindow) -> Option<String> {
    if let Some(op) = active_health() {
        return Some(op.busy_text());
    }
    if u.get_health_busy() {
        return Some("正在执行实例健康检查或修复，请等待完成或取消后再操作".to_string());
    }
    None
}

/// 切游戏根、切选中版本、修改版本隔离、修改 Java / 实例覆盖或相关设置时调用：
/// - 立即递增计划世代并废弃旧报告、选择和待确认清单（防 ABA 重放）；
/// - 若存在活动后台任务，立即请求取消并保持忙态直至工作线程安全收尾；
/// - 绝不自动改用新根或新上下文继续执行，也不将旧结果回填到新上下文。
pub(crate) fn on_context_changed(u: &AppWindow) {
    let busy_now = health_is_busy(u);
    let had_state = HEALTH_STATE.with_borrow_mut(|hs| {
        hs.plan_gen = hs.plan_gen.wrapping_add(1);
        let had_plan = hs.plan.take().is_some();
        let had_pending = hs.pending.take().is_some();
        let had_sel = !hs.selected.is_empty();
        hs.selected.clear();
        hs.extra_issues.clear();
        had_plan || had_pending || had_sel
    });

    if busy_now {
        if let Some(op) = active_health() {
            op.progress.cancel.store(true, Ordering::Relaxed);
            op.progress.set_label("上下文已变化，正在取消…");
            if op.phase == ActivePhase::Repairing {
                mark_install_task_cancelling_if_owner(u, &op.progress.cancel);
            }
        }
        if u.get_show_health() {
            u.set_health_cancelling(true);
            u.set_health_can_confirm(false);
            clear_confirm_fields(u);
            u.set_health_indeterminate(true);
            u.set_health_progress_text(SharedString::from("正在取消…"));
            u.set_health_status(SharedString::from(
                "当前实例、游戏目录或配置已变化，正在取消当前任务并等待收尾…",
            ));
        }
        return;
    }

    if u.get_show_health() {
        let cur_isolated = settings::Settings::load().version_isolation;
        let cur_root = paths::game_dir();
        u.set_health_isolated(cur_isolated);
        u.set_health_root(SharedString::from(display_path(&cur_root)));
        let was_active_report = matches!(u.get_health_phase().as_str(), "ready" | "confirm");
        if had_state || was_active_report {
            clear_report_fields(u);
            clear_confirm_fields(u);
            u.set_health_phase(SharedString::from("idle"));
            u.set_health_error(SharedString::from(
                "实例、游戏目录或相关配置已变化，旧检查结果已失效，请重新检查。",
            ));
            u.set_health_status(SharedString::from("实例或文件已变化，请重新检查。"));
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    *ACTIVE_HEALTH.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *TEST_HEALTH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    HEALTH_STATE.with_borrow_mut(|hs| {
        hs.plan_gen = 0;
        hs.active_op_gen = None;
        hs.plan = None;
        hs.extra_issues.clear();
        hs.selected.clear();
        hs.pending = None;
        if let Some(t) = hs.poll_timer.take() {
            t.stop();
        }
    });
}

fn health_is_busy(u: &AppWindow) -> bool {
    busy() || u.get_health_busy() || HEALTH_STATE.with_borrow(|hs| hs.active_op_gen.is_some())
}

fn selected_version(st: &Rc<RefCell<AppState>>) -> Option<String> {
    let s = st.borrow();
    s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
}

fn selected_version_from_tls() -> Option<String> {
    HEALTH_APP_STATE.with_borrow(|weak| {
        let rc = weak.as_ref()?.upgrade()?;
        let s = rc.borrow();
        s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
    })
}

fn version_exists_in_state(version: &str) -> bool {
    HEALTH_APP_STATE.with_borrow(|weak| {
        let Some(rc) = weak.as_ref().and_then(std::rc::Weak::upgrade) else {
            return true;
        };
        let s = rc.borrow();
        s.versions.iter().any(|v| v.name == version)
    })
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = false;
    for ch in raw.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else if ch == ' ' {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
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

fn display_path(path: &Path) -> String {
    sanitize_text(&path.to_string_lossy(), 512)
}

fn scrub_for_log(text: &str) -> String {
    sanitize_text(&crate::logging::scrub(text), 600)
}

fn load_instance_override_strict(
    game_root: &Path,
    version: &str,
) -> (instance::InstanceSettings, Option<HealthIssue>) {
    let rel = format!("versions/{version}/glaze/config.json");
    match backend::read_instance_override(game_root, version) {
        Ok(Some(ins)) => (ins, None),
        Ok(None) => (instance::InstanceSettings::default(), None),
        Err(err) => {
            let err_clean = sanitize_text(&crate::logging::scrub(&err), 240);
            let issue = HealthIssue {
                key: format!("ui:instance-config-invalid:{version}"),
                group: HealthGroup::Java,
                level: HealthLevel::Unknown,
                kind: HealthKind::MetadataUnknown,
                title: "实例覆盖配置不可信或损坏".to_string(),
                files: vec![rel],
                evidence: format!(
                    "安全读取实例级覆盖配置失败（{err_clean}），已拒绝读取或应用不可信配置；为避免按默认值误判安全，已保守禁止定向修复。"
                ),
                advice: "请先检查并修复该实例的 glaze/config.json（确保为普通文件、无符号链接/重解析点且未超限），再重新检查。"
                    .to_string(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            };
            (instance::InstanceSettings::default(), Some(issue))
        }
    }
}

fn repair_blocked_by_config(extra_issues: &[HealthIssue]) -> Option<&'static str> {
    if extra_issues.is_empty() {
        None
    } else {
        Some("实例覆盖或全局配置文件存在异常，已保守禁止定向修复；请先修复配置文件后再重新检查。")
    }
}

/// 从当前全局设置与实例覆盖提取 G11 必需字段（不含账号、令牌或无关配置）。
fn build_target(game_root: &Path, version: &str) -> (HealthTarget, Vec<HealthIssue>) {
    let cfg = settings::Settings::load();
    let mut extra_issues = Vec::new();
    if let Some(err) = cfg.load_error.as_deref() {
        let err_clean = sanitize_text(&crate::logging::scrub(err), 240);
        extra_issues.push(HealthIssue {
            key: "ui:global-config-corrupt".to_string(),
            group: HealthGroup::Java,
            level: HealthLevel::Unknown,
            kind: HealthKind::MetadataUnknown,
            title: "启动器全局配置读取异常".to_string(),
            files: vec!["config.json".to_string()],
            evidence: format!(
                "读取启动器全局配置时发生异常（{err_clean}），已拒绝按默认设置放行自动修改并保守禁止定向修复。"
            ),
            advice: "请先检查并修复启动器根目录下的 config.json 后重新检查。".to_string(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
    }
    let (ins, ins_issue) = load_instance_override_strict(game_root, version);
    if let Some(issue) = ins_issue {
        extra_issues.push(issue);
    }
    let eff = instance::merge(&cfg, &ins);
    let target = HealthTarget {
        game_root: game_root.to_path_buf(),
        version: version.to_string(),
        isolated: eff.version_isolation,
        java_path: eff.java_path,
        window_mode: eff.window_mode,
        width: eff.width,
        height: eff.height,
    };
    (target, extra_issues)
}

fn build_repair_options(cfg: &settings::Settings) -> RepairOptions {
    RepairOptions {
        mirror: cfg.mirror.clone(),
        custom_mirror: cfg.custom_mirror.clone(),
        download_engine: cfg.download_engine.clone(),
        download_threads: (cfg.download_threads as usize).clamp(1, 64),
    }
}

fn targets_equal(a: &HealthTarget, b: &HealthTarget) -> bool {
    path_eq(&a.game_root, &b.game_root)
        && a.version == b.version
        && a.isolated == b.isolated
        && a.java_path == b.java_path
        && a.window_mode == b.window_mode
        && a.width == b.width
        && a.height == b.height
}

fn target_matches_current(
    u: &AppWindow,
    expected: &HealthTarget,
    expected_extra: &[HealthIssue],
) -> bool {
    let cur_root = paths::game_dir();
    if !path_eq(&cur_root, &expected.game_root) {
        return false;
    }
    if selected_version_from_tls().as_deref() != Some(expected.version.as_str()) {
        return false;
    }
    if u.get_sel_name().as_str() != expected.version.as_str() {
        return false;
    }
    if !version_exists_in_state(&expected.version) {
        return false;
    }
    let (cur_target, cur_extra) = build_target(&cur_root, &expected.version);
    targets_equal(&cur_target, expected) && cur_extra == expected_extra
}

fn group_str(g: HealthGroup) -> &'static str {
    match g {
        HealthGroup::Java => "java",
        HealthGroup::GameFiles => "files",
        HealthGroup::DuplicateMods => "duplicates",
        HealthGroup::Dependencies => "dependencies",
        HealthGroup::Conflicts => "conflicts",
    }
}

fn level_str(l: HealthLevel) -> &'static str {
    match l {
        HealthLevel::Error => "error",
        HealthLevel::Warning => "warning",
        HealthLevel::Unknown => "unknown",
        HealthLevel::Info => "info",
    }
}

fn is_repairable(issue: &HealthIssue) -> bool {
    issue.action == HealthAction::DownloadMissing
}

fn issue_to_slint(
    issue: &HealthIssue,
    selected: &BTreeSet<String>,
    repair_allowed: bool,
) -> HealthIssueItem {
    let repairable = repair_allowed && is_repairable(issue);
    let files: Vec<SharedString> = issue
        .files
        .iter()
        .map(|f| SharedString::from(sanitize_text(f, 512)))
        .collect();
    let size_text = if repairable {
        issue.bytes.map(human_size).unwrap_or_default()
    } else {
        String::new()
    };
    HealthIssueItem {
        key: SharedString::from(issue.key.as_str()),
        group: SharedString::from(group_str(issue.group)),
        level: SharedString::from(level_str(issue.level)),
        title: SharedString::from(sanitize_text(&issue.title, 160)),
        files: ModelRc::new(VecModel::from(files)),
        evidence: SharedString::from(sanitize_text(&issue.evidence, 600)),
        advice: SharedString::from(sanitize_text(&issue.advice, 400)),
        repairable,
        selected: repairable && selected.contains(&issue.key),
        size_text: SharedString::from(size_text),
        shared: issue.shared,
    }
}

fn format_loader_summary(report: &HealthReport) -> String {
    match report
        .summary
        .loader
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => "未知".to_string(),
        Some(raw) => {
            let label = loader_label(&raw.to_ascii_lowercase());
            let name = if label.is_empty() { raw } else { label };
            match report
                .summary
                .loader_version
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(ver) => format!("{} {}", sanitize_text(name, 48), sanitize_text(ver, 64)),
                None => sanitize_text(name, 48),
            }
        }
    }
}

fn format_java_summary(report: &HealthReport) -> String {
    match report.summary.java_required {
        Some(major) if report.summary.java_requirement_explicit => {
            format!("Java {major}（显式声明）")
        }
        Some(major) => format!("Java {major}（推算建议）"),
        None => "未知".to_string(),
    }
}

fn format_report_summary(report: &HealthReport, incomplete: bool) -> String {
    let s = &report.summary;
    let mut text = format!(
        "已检查 {} 个游戏文件、{} 个启用 Mod",
        s.files_checked, s.mods_checked
    );
    if s.mods_unknown > 0 {
        text.push_str(&format!("（{} 个元数据未知）", s.mods_unknown));
    }
    if incomplete {
        text.push_str(" · 存在未完全检查范围");
    }
    text
}

fn format_confirm_risk(preview: &RepairPreview, isolated: bool) -> String {
    if preview.shared_count > 0 && !isolated {
        format!(
            "本次修复包含 {} 个共享目录文件，且当前处于共享目录模式；同一游戏根目录下的其他实例也可能使用这些文件。",
            preview.shared_count
        )
    } else if preview.shared_count > 0 {
        format!(
            "本次修复包含 {} 个共享资源文件（如 libraries / assets），同一游戏根目录下的其他实例也会共用这些文件。",
            preview.shared_count
        )
    } else if !isolated {
        "当前处于共享目录模式，请确认下列待补全路径属于当前游戏根目录。".to_string()
    } else {
        String::new()
    }
}

fn format_repair_result_text(
    outcome: &RepairOutcome,
    recheck_remaining: Option<usize>,
    recheck_note: Option<&str>,
) -> String {
    let repaired = outcome.repaired.len();
    let failed = outcome.failed.len();
    let skipped = outcome.skipped.len();

    let mut text = if outcome.cancelled {
        if repaired > 0 {
            format!("已取消修复：取消前已补全 {repaired} 个文件")
        } else {
            "已取消修复，未修改正式游戏文件".to_string()
        }
    } else if repaired > 0 {
        format!("已补全 {repaired} 个文件")
    } else {
        "本次未补全任何文件".to_string()
    };

    if failed > 0 {
        text.push_str(&format!("，{failed} 项失败"));
        let sample: Vec<String> = outcome
            .failed
            .iter()
            .take(2)
            .map(|(k, reason)| {
                format!(
                    "{}（{}）",
                    sanitize_text(k, 80),
                    sanitize_text(&crate::logging::scrub(reason), 120)
                )
            })
            .collect();
        if !sample.is_empty() {
            text.push_str(&format!("：{}", sample.join("；")));
            if failed > 2 {
                text.push_str(" 等");
            }
        }
    }
    if skipped > 0 {
        text.push_str(&format!("，跳过 {skipped} 项"));
    }
    if let Some(rem) = recheck_remaining {
        if rem > 0 {
            text.push_str(&format!("；复查后仍有 {rem} 项需处理"));
        } else {
            text.push_str("；复查后未发现明确问题");
        }
    } else if let Some(note) = recheck_note {
        text.push_str(&format!("；{note}"));
    }
    if let Some(residual) = outcome.residual.as_deref() {
        text.push_str(&format!(
            "。暂存清理未完全成功，保留残留位置：{}",
            sanitize_text(&crate::logging::scrub(residual), 240)
        ));
    } else {
        text.push('。');
    }
    text
}

fn format_health_error(err: &HealthError) -> (String, &'static str) {
    match err {
        HealthError::InvalidTarget(msg) => (
            format!(
                "当前实例目标无效：{}。请重新选择实例后检查。",
                sanitize_text(&crate::logging::scrub(msg), 260)
            ),
            "error",
        ),
        HealthError::InvalidSelection(msg) => (
            format!(
                "所选修复项无效：{}",
                sanitize_text(&crate::logging::scrub(msg), 260)
            ),
            "ready",
        ),
        HealthError::Changed(msg) => (
            format!(
                "实例或文件已变化，请重新检查（{}）。",
                sanitize_text(&crate::logging::scrub(msg), 260)
            ),
            "idle",
        ),
        HealthError::Busy(msg) => (
            format!(
                "当前有冲突任务正在执行：{}",
                sanitize_text(&crate::logging::scrub(msg), 260)
            ),
            "ready",
        ),
        HealthError::Unsafe(msg) => (
            format!(
                "检测到不安全路径或目录状态，已停止相关操作：{}",
                sanitize_text(&crate::logging::scrub(msg), 260)
            ),
            "error",
        ),
        HealthError::Cancelled => ("已取消当前操作。".to_string(), "idle"),
        HealthError::Failed(msg) => (
            format!(
                "操作失败：{}",
                sanitize_text(&crate::logging::scrub(msg), 300)
            ),
            "error",
        ),
    }
}

fn clear_confirm_fields(u: &AppWindow) {
    u.set_health_confirm_files(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_health_confirm_size(SharedString::default());
    u.set_health_confirm_risk(SharedString::default());
    u.set_health_can_confirm(false);
}

fn clear_report_fields(u: &AppWindow) {
    u.set_health_mc(SharedString::default());
    u.set_health_loader(SharedString::default());
    u.set_health_java(SharedString::default());
    u.set_health_items(ModelRc::new(VecModel::from(Vec::<HealthIssueItem>::new())));
    u.set_health_error_count(0);
    u.set_health_warning_count(0);
    u.set_health_unknown_count(0);
    u.set_health_repairable_count(0);
    u.set_health_selected_count(0);
    u.set_health_incomplete(false);
    u.set_health_summary(SharedString::default());
    u.set_health_progress(0.0);
    u.set_health_indeterminate(true);
    u.set_health_progress_text(SharedString::default());
}

fn reset_health_dialog_ui(u: &AppWindow) {
    clear_report_fields(u);
    clear_confirm_fields(u);
    u.set_health_busy(false);
    u.set_health_cancelling(false);
    u.set_health_phase(SharedString::from("idle"));
    u.set_health_instance(SharedString::default());
    u.set_health_root(SharedString::default());
    u.set_health_isolated(true);
    u.set_health_status(SharedString::default());
    u.set_health_error(SharedString::default());
    u.set_health_last_result(SharedString::default());
}

fn fill_report_ui(
    u: &AppWindow,
    report: &HealthReport,
    extra_issues: &[HealthIssue],
    selected: &BTreeSet<String>,
) {
    let mc = report
        .summary
        .mc
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| sanitize_text(s, 64))
        .unwrap_or_else(|| "未知".to_string());
    let loader = format_loader_summary(report);
    let java = format_java_summary(report);

    let repair_blocked = repair_blocked_by_config(extra_issues);
    let repair_allowed = repair_blocked.is_none();

    let mut error_count = 0i32;
    let mut warning_count = 0i32;
    let mut unknown_count = 0i32;
    let mut repairable_count = 0i32;
    let mut rows = Vec::with_capacity(report.issues.len() + extra_issues.len());

    for issue in report.issues.iter().chain(extra_issues.iter()) {
        match issue.level {
            HealthLevel::Error => error_count += 1,
            HealthLevel::Warning => warning_count += 1,
            HealthLevel::Unknown => unknown_count += 1,
            HealthLevel::Info => {}
        }
        if repair_allowed && is_repairable(issue) {
            repairable_count += 1;
        }
        rows.push(issue_to_slint(issue, selected, repair_allowed));
    }

    let incomplete = report.summary.incomplete || !extra_issues.is_empty();
    let total_issues = rows.len();

    u.set_health_mc(SharedString::from(mc));
    u.set_health_loader(SharedString::from(loader));
    u.set_health_java(SharedString::from(java));
    u.set_health_items(ModelRc::new(VecModel::from(rows)));
    u.set_health_error_count(error_count);
    u.set_health_warning_count(warning_count);
    u.set_health_unknown_count(unknown_count);
    u.set_health_repairable_count(repairable_count);
    u.set_health_selected_count(if repair_allowed {
        selected.len() as i32
    } else {
        0
    });
    u.set_health_incomplete(incomplete);
    u.set_health_can_confirm(false);
    u.set_health_summary(SharedString::from(format_report_summary(
        report, incomplete,
    )));
    u.set_health_progress(0.0);
    u.set_health_indeterminate(true);
    u.set_health_progress_text(SharedString::default());

    let status = if let Some(block_msg) = repair_blocked {
        block_msg
    } else if total_issues == 0 {
        if incomplete {
            "本次检查未发现明确问题，但部分范围未能完成检查。"
        } else {
            "本次检查未发现明确问题。"
        }
    } else if error_count == 0 && warning_count == 0 && unknown_count > 0 {
        "部分 Mod 元数据或依赖关系无法判定，请查看未知项详情。"
    } else if repairable_count > 0 {
        "可勾选下方缺失的游戏文件后点击「修复所选」；默认不勾选，仅建议项不会自动修改。"
    } else {
        "未发现可自动修复项；其余诊断请参考建议手动处理。"
    };
    u.set_health_status(SharedString::from(status));
}

fn collect_selected_in_order(report: &HealthReport, selected: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for issue in &report.issues {
        if is_repairable(issue) && selected.contains(&issue.key) {
            out.push(issue.key.clone());
        }
    }
    out
}

fn sync_install_task_if_owner(
    u: &AppWindow,
    expected_cancel: &Arc<AtomicBool>,
    snap: &net::ProgressPayload,
    cancelling: bool,
) {
    let owns = install_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, expected_cancel));
    if !owns {
        return;
    }
    let mut task = u.get_install_task();
    task.cancelling = cancelling;
    if cancelling {
        task.stage = SharedString::from("正在取消…");
        task.indeterminate = true;
        task.speed = SharedString::default();
    } else {
        if !snap.label.trim().is_empty() {
            task.stage = SharedString::from(snap.label.trim());
        }
        task.indeterminate = snap.percent.is_none();
        task.progress = snap
            .percent
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0);
        task.remaining = if snap.files_total > 0 {
            SharedString::from(format!(
                "{} / {} 个",
                snap.files_total.saturating_sub(snap.files_done),
                snap.files_total
            ))
        } else {
            SharedString::default()
        };
        task.volume = if snap.bytes_total > 0 {
            SharedString::from(format!(
                "{} / {}",
                human_size(snap.bytes_done.min(snap.bytes_total)),
                human_size(snap.bytes_total)
            ))
        } else if snap.bytes_done > 0 {
            SharedString::from(format!("{} / —", human_size(snap.bytes_done)))
        } else {
            SharedString::default()
        };
    }
    u.set_install_task(task);
}

fn mark_install_task_cancelling_if_owner(u: &AppWindow, expected_cancel: &Arc<AtomicBool>) {
    let owns = install_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, expected_cancel));
    if !owns {
        return;
    }
    let mut task = u.get_install_task();
    task.cancelling = true;
    task.stage = SharedString::from("正在取消…");
    task.speed = SharedString::default();
    u.set_install_task(task);
}

fn apply_progress_snapshot(
    u: &AppWindow,
    prog: &net::Progress,
    owned_slot: Option<&Arc<AtomicBool>>,
) {
    let cancelling = prog.cancelled();
    let snap = prog.snapshot(0);
    if cancelling && !u.get_health_cancelling() {
        u.set_health_cancelling(true);
        u.set_health_status(SharedString::from("已收到取消请求，等待后台任务安全收尾…"));
    }
    u.set_health_indeterminate(cancelling || snap.percent.is_none());
    u.set_health_progress(
        snap.percent
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0),
    );
    u.set_health_progress_text(SharedString::from(format_progress_text(&snap, cancelling)));
    if let Some(cancel_arc) = owned_slot {
        sync_install_task_if_owner(u, cancel_arc, &snap, cancelling);
    }
}

fn stop_poll_timer() {
    HEALTH_STATE.with_borrow_mut(|hs| {
        if let Some(t) = hs.poll_timer.take() {
            t.stop();
        }
    });
}

fn start_poll_timer(
    u: &AppWindow,
    op_gen: u64,
    prog: net::Progress,
    owned_slot: Option<Arc<AtomicBool>>,
) {
    stop_poll_timer();
    apply_progress_snapshot(u, &prog, owned_slot.as_ref());
    let weak = u.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(POLL_INTERVAL_MS),
        move || {
            let still_active = active_health().is_some_and(|op| op.op_gen == op_gen);
            if !still_active {
                stop_poll_timer();
                return;
            }
            if let Some(u) = weak.upgrade() {
                apply_progress_snapshot(&u, &prog, owned_slot.as_ref());
            } else {
                stop_poll_timer();
            }
        },
    );
    HEALTH_STATE.with_borrow_mut(|hs| {
        hs.poll_timer = Some(timer);
    });
}

/// 正向互斥检查：复用 G08 `reverse_conflict_base` 与 G08/G09/G10 现有忙碌检查，
/// 并补齐 G11 自身状态、G06 Mod 检查更新、导出整合包与保守游戏运行保护。
fn forward_conflict(u: &AppWindow, target: &HealthTarget, action: &str) -> Option<String> {
    if let Some(msg) = busy_message_if_busy(u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u)) {
        return Some(msg);
    }
    if let Some(msg) = super::cloning::busy_message_if_busy(u)
        .or_else(|| super::saves::busy_message_if_busy(u))
        .or_else(|| super::upgrade::busy_message_if_busy(u))
    {
        return Some(msg);
    }
    if u.get_mod_checking() {
        return Some(format!("正在检查 Mod 更新，请等待完成后再{action}"));
    }
    if u.get_exp_busy() {
        return Some(format!("正在导出整合包，请等待完成后再{action}"));
    }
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
    reverse_conflict_base(
        u,
        &target.game_root,
        &target.version,
        None,
        target.isolated,
        action,
    )
}

fn run_scan(target: HealthTarget, prog: &net::Progress) -> Result<HealthPlanHandle, HealthError> {
    #[cfg(test)]
    if let Some(hook) = get_test_health_hook() {
        return (hook.scan)(target, prog).map(|plan| HealthPlanHandle::Fake(Box::new(plan)));
    }
    backend::scan(target, prog).map(|plan| HealthPlanHandle::Real(Box::new(plan)))
}

fn run_preview_repair(
    plan: &HealthPlanHandle,
    selected: &[String],
) -> Result<RepairPreview, HealthError> {
    match plan {
        HealthPlanHandle::Real(real_plan) => backend::preview_repair(real_plan, selected),
        #[cfg(test)]
        HealthPlanHandle::Fake(fake_plan) => {
            if let Some(hook) = get_test_health_hook() {
                (hook.preview)(fake_plan, selected)
            } else {
                Err(HealthError::Failed("测试假核心未注册".to_string()))
            }
        }
    }
}

async fn run_repair_selected(
    plan: HealthPlanHandle,
    selected: Vec<String>,
    options: RepairOptions,
    prog: &net::Progress,
) -> Result<RepairOutcome, HealthError> {
    match plan {
        HealthPlanHandle::Real(real_plan) => {
            backend::repair_selected(*real_plan, selected, options, prog).await
        }
        #[cfg(test)]
        HealthPlanHandle::Fake(fake_plan) => {
            if let Some(hook) = get_test_health_hook() {
                (hook.repair)(*fake_plan, selected, options, prog)
            } else {
                Err(HealthError::Failed("测试假核心未注册".to_string()))
            }
        }
    }
}

fn build_repair_runtime() -> Result<tokio::runtime::Runtime, String> {
    #[cfg(test)]
    if get_test_health_hook().is_some_and(|h| h.fail_runtime_init) {
        return Err("模拟 Tokio 运行时初始化失败".to_string());
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

struct HealthWorkerGuard {
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    slot_cancel: Option<Arc<AtomicBool>>,
    disarmed: bool,
}

impl HealthWorkerGuard {
    fn new(
        weak: slint::Weak<AppWindow>,
        op_gen: u64,
        slot_cancel: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            weak,
            op_gen,
            slot_cancel,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for HealthWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        clear_active(self.op_gen);
        let weak = self.weak.clone();
        let op_gen = self.op_gen;
        let slot_cancel = self.slot_cancel.take();
        let _ = slint::invoke_from_event_loop(move || {
            HEALTH_STATE.with_borrow_mut(|hs| {
                if hs.active_op_gen == Some(op_gen) {
                    hs.active_op_gen = None;
                    if let Some(t) = hs.poll_timer.take() {
                        t.stop();
                    }
                }
            });
            let Some(u) = weak.upgrade() else { return };
            if let Some(cancel) = slot_cancel.as_ref() {
                DownloadSlot::Install.finish_if_owner(&u, cancel);
            }
            if !busy() {
                u.set_health_busy(false);
                u.set_health_cancelling(false);
                if matches!(
                    u.get_health_phase().as_str(),
                    "scanning" | "repairing" | "rechecking"
                ) {
                    u.set_health_phase(SharedString::from("error"));
                    if u.get_health_error().is_empty() {
                        u.set_health_error(SharedString::from(
                            "后台检查任务异常中止，请重新检查。",
                        ));
                    }
                }
            }
        });
    }
}

fn start_scan(u: &AppWindow, target: HealthTarget, extra_issues: Vec<HealthIssue>) {
    let op_gen = HEALTH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let prog = net::Progress::new("正在只读检查实例…");
    let active = ActiveHealthOp {
        op_gen,
        phase: ActivePhase::Scanning,
        target: target.clone(),
        progress: prog.clone(),
    };
    if let Err(msg) = try_begin_active(active) {
        toast(u, &msg);
        return;
    }

    let scan_plan_gen = HEALTH_STATE.with_borrow_mut(|hs| {
        hs.plan_gen = hs.plan_gen.wrapping_add(1);
        hs.plan = None;
        hs.extra_issues.clear();
        hs.selected.clear();
        hs.pending = None;
        hs.active_op_gen = Some(op_gen);
        hs.plan_gen
    });

    clear_report_fields(u);
    clear_confirm_fields(u);
    u.set_health_instance(SharedString::from(target.version.as_str()));
    u.set_health_root(SharedString::from(display_path(&target.game_root)));
    u.set_health_isolated(target.isolated);
    u.set_health_busy(true);
    u.set_health_cancelling(false);
    u.set_health_phase(SharedString::from("scanning"));
    u.set_health_error(SharedString::default());
    u.set_health_status(SharedString::from(
        "正在离线只读检查版本元数据、Java 配置、游戏文件与 Mod…",
    ));
    start_poll_timer(u, op_gen, prog.clone(), None);

    let weak = u.as_weak();
    let target_bg = target.clone();
    let extra_bg = extra_issues;
    let spawned = std::thread::Builder::new()
        .name("glaze-health-scan".into())
        .spawn(move || {
            let mut guard = HealthWorkerGuard::new(weak.clone(), op_gen, None);
            let res = run_scan(target_bg.clone(), &prog);
            let _ = slint::invoke_from_event_loop(move || {
                guard.disarm();
                clear_active(op_gen);
                let is_current_op = HEALTH_STATE.with_borrow_mut(|hs| {
                    if hs.active_op_gen == Some(op_gen) {
                        hs.active_op_gen = None;
                        if let Some(t) = hs.poll_timer.take() {
                            t.stop();
                        }
                        true
                    } else {
                        false
                    }
                });
                let Some(u) = weak.upgrade() else { return };
                if !is_current_op {
                    // 迟到旧操作：释放自身结果，绝不覆盖新任务状态或新报告
                    drop(res);
                    return;
                }

                let was_cancelled = prog.cancelled() || u.get_health_cancelling();
                u.set_health_busy(false);
                u.set_health_cancelling(false);
                u.set_health_progress(0.0);
                u.set_health_indeterminate(true);
                u.set_health_progress_text(SharedString::default());

                let same_gen = HEALTH_STATE.with_borrow(|hs| hs.plan_gen == scan_plan_gen);
                let same_context = same_gen
                    && u.get_show_health()
                    && target_matches_current(&u, &target_bg, &extra_bg);

                if was_cancelled {
                    if let Err(HealthError::Failed(msg)) = &res {
                        let safe = scrub_for_log(msg);
                        log_warn!("健康检查取消时后台返回错误（{}）：{safe}", target_bg.version);
                        push_log(&u, &format!("[Glaze] 健康检查已取消，但后台报错：{safe}"));
                        if u.get_show_health() {
                            u.set_health_error(SharedString::from(format!(
                                "已取消检查，但后台返回错误：{safe}"
                            )));
                        }
                    }
                    drop(res);
                    HEALTH_STATE.with_borrow_mut(|hs| {
                        hs.plan_gen = hs.plan_gen.wrapping_add(1);
                        hs.plan = None;
                        hs.extra_issues.clear();
                        hs.selected.clear();
                        hs.pending = None;
                    });
                    if u.get_show_health() {
                        clear_report_fields(&u);
                        clear_confirm_fields(&u);
                        u.set_health_phase(SharedString::from("idle"));
                        u.set_health_status(SharedString::from("已取消健康检查。"));
                    }
                    toast(&u, "已取消健康检查");
                    return;
                }

                if !same_context {
                    drop(res);
                    if u.get_show_health() {
                        clear_report_fields(&u);
                        clear_confirm_fields(&u);
                        u.set_health_phase(SharedString::from("idle"));
                        u.set_health_error(SharedString::from(
                            "实例、游戏目录或配置已变化，旧检查结果已丢弃，请重新检查。",
                        ));
                        u.set_health_status(SharedString::from("实例或文件已变化，请重新检查。"));
                    }
                    return;
                }

                match res {
                    Ok(plan) => {
                        if !targets_equal(plan.target(), &target_bg) {
                            drop(plan);
                            clear_report_fields(&u);
                            u.set_health_phase(SharedString::from("error"));
                            u.set_health_error(SharedString::from(
                                "检查返回的目标与当前实例不一致，已拒绝展示，请重新检查。",
                            ));
                            return;
                        }
                        let empty_sel = BTreeSet::new();
                        fill_report_ui(&u, plan.report(), &extra_bg, &empty_sel);
                        u.set_health_error(SharedString::default());
                        u.set_health_phase(SharedString::from("ready"));
                        HEALTH_STATE.with_borrow_mut(|hs| {
                            if hs.plan_gen == scan_plan_gen {
                                hs.plan = Some(plan);
                                hs.extra_issues = extra_bg;
                                hs.selected.clear();
                                hs.pending = None;
                            }
                        });
                    }
                    Err(err) => {
                        let (msg, phase) = format_health_error(&err);
                        let safe = scrub_for_log(&msg);
                        log_warn!("健康检查未完成（{}）：{safe}", target_bg.version);
                        push_log(&u, &format!("[Glaze] 健康检查未完成（{}）：{safe}", target_bg.version));
                        clear_report_fields(&u);
                        clear_confirm_fields(&u);
                        u.set_health_phase(SharedString::from(if phase == "ready" {
                            "error"
                        } else {
                            phase
                        }));
                        u.set_health_error(SharedString::from(msg));
                        u.set_health_status(SharedString::from("健康检查未完成，请重新检查。"));
                    }
                }
            });
        });

    if let Err(e) = spawned {
        clear_active(op_gen);
        stop_poll_timer();
        HEALTH_STATE.with_borrow_mut(|hs| {
            if hs.active_op_gen == Some(op_gen) {
                hs.active_op_gen = None;
            }
        });
        u.set_health_busy(false);
        u.set_health_cancelling(false);
        clear_report_fields(u);
        clear_confirm_fields(u);
        u.set_health_phase(SharedString::from("error"));
        let msg = format!("无法启动健康检查线程：{}", scrub_for_log(&e.to_string()));
        u.set_health_error(SharedString::from(msg.as_str()));
        log_error!("{msg}");
        push_log(u, &format!("[Glaze] {msg}"));
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    HEALTH_APP_STATE.set(Some(Rc::downgrade(&state)));

    // 1. 打开健康检查弹窗并立即执行一次离线只读检查
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_health(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(version) = selected_version(&st) else {
                toast(&u, "请先在左侧选择一个版本");
                return;
            };
            let game_root = paths::game_dir();
            let (target, extra_issues) = build_target(&game_root, &version);
            if let Some(msg) = forward_conflict(&u, &target, "执行健康检查") {
                toast(&u, &msg);
                return;
            }

            HEALTH_STATE.with_borrow_mut(|hs| {
                hs.plan_gen = hs.plan_gen.wrapping_add(1);
                hs.plan = None;
                hs.extra_issues.clear();
                hs.selected.clear();
                hs.pending = None;
                if let Some(t) = hs.poll_timer.take() {
                    t.stop();
                }
            });
            reset_health_dialog_ui(&u);
            u.set_health_instance(SharedString::from(target.version.as_str()));
            u.set_health_root(SharedString::from(display_path(&target.game_root)));
            u.set_health_isolated(target.isolated);
            u.set_show_health(true);
            start_scan(&u, target, extra_issues);
        });
    }

    // 2. 重新检查：废弃旧计划与选择，执行全新只读扫描（冲突时保留原有效报告）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_health_rescan(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_health() {
                return;
            }
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(version) = selected_version(&st) else {
                HEALTH_STATE.with_borrow_mut(|hs| {
                    hs.plan_gen = hs.plan_gen.wrapping_add(1);
                    hs.plan = None;
                    hs.extra_issues.clear();
                    hs.selected.clear();
                    hs.pending = None;
                });
                clear_report_fields(&u);
                clear_confirm_fields(&u);
                u.set_health_phase(SharedString::from("error"));
                u.set_health_error(SharedString::from("当前未选中实例，请先选择版本。"));
                toast(&u, "请先选择一个版本");
                return;
            };
            let game_root = paths::game_dir();
            let (target, extra_issues) = build_target(&game_root, &version);
            if let Some(msg) = forward_conflict(&u, &target, "重新检查实例") {
                toast(&u, &msg);
                return;
            }
            u.set_health_last_result(SharedString::default());
            start_scan(&u, target, extra_issues);
        });
    }

    // 3. 按稳定 key 切换单个可修复项（严格拒绝未知 key、不可修复 key 及配置异常态）
    {
        let u = ui.as_weak();
        ui.on_health_toggle(move |key| {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_health()
                || health_is_busy(&u)
                || u.get_health_phase().as_str() != "ready"
            {
                return;
            }
            let key_str = key.to_string();
            enum ToggleRes {
                Blocked(&'static str),
                Updated(Vec<HealthIssueItem>, i32),
                Ignored,
            }
            let res = HEALTH_STATE.with_borrow_mut(|hs| {
                if let Some(msg) = repair_blocked_by_config(&hs.extra_issues) {
                    hs.selected.clear();
                    hs.pending = None;
                    return ToggleRes::Blocked(msg);
                }
                let Some(plan) = hs.plan.as_ref() else {
                    return ToggleRes::Ignored;
                };
                let report = plan.report();
                let Some(target_issue) = report.issues.iter().find(|it| it.key == key_str) else {
                    return ToggleRes::Ignored;
                };
                if !is_repairable(target_issue) {
                    return ToggleRes::Ignored;
                }
                if !hs.selected.remove(&key_str) {
                    hs.selected.insert(key_str);
                }
                hs.pending = None;
                let items: Vec<HealthIssueItem> = report
                    .issues
                    .iter()
                    .chain(hs.extra_issues.iter())
                    .map(|it| issue_to_slint(it, &hs.selected, true))
                    .collect();
                ToggleRes::Updated(items, hs.selected.len() as i32)
            });
            match res {
                ToggleRes::Blocked(msg) => {
                    u.set_health_selected_count(0);
                    u.set_health_can_confirm(false);
                    toast(&u, msg);
                }
                ToggleRes::Updated(items, sel_count) => {
                    u.set_health_items(ModelRc::new(VecModel::from(items)));
                    u.set_health_selected_count(sel_count);
                    u.set_health_can_confirm(false);
                }
                ToggleRes::Ignored => {}
            }
        });
    }

    // 4. 全选或清空当前报告中的全部可修复项（配置异常态保守禁止勾选）
    {
        let u = ui.as_weak();
        ui.on_health_select_all(move |select_all| {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_health()
                || health_is_busy(&u)
                || u.get_health_phase().as_str() != "ready"
            {
                return;
            }
            enum SelectAllRes {
                Blocked(&'static str),
                Updated(Vec<HealthIssueItem>, i32),
                Ignored,
            }
            let res = HEALTH_STATE.with_borrow_mut(|hs| {
                if let Some(msg) = repair_blocked_by_config(&hs.extra_issues) {
                    hs.selected.clear();
                    hs.pending = None;
                    return SelectAllRes::Blocked(msg);
                }
                let Some(plan) = hs.plan.as_ref() else {
                    return SelectAllRes::Ignored;
                };
                let report = plan.report();
                hs.selected.clear();
                if select_all {
                    for issue in &report.issues {
                        if is_repairable(issue) {
                            hs.selected.insert(issue.key.clone());
                        }
                    }
                }
                hs.pending = None;
                let items: Vec<HealthIssueItem> = report
                    .issues
                    .iter()
                    .chain(hs.extra_issues.iter())
                    .map(|it| issue_to_slint(it, &hs.selected, true))
                    .collect();
                SelectAllRes::Updated(items, hs.selected.len() as i32)
            });
            match res {
                SelectAllRes::Blocked(msg) => {
                    u.set_health_selected_count(0);
                    u.set_health_can_confirm(false);
                    toast(&u, msg);
                }
                SelectAllRes::Updated(items, sel_count) => {
                    u.set_health_items(ModelRc::new(VecModel::from(items)));
                    u.set_health_selected_count(sel_count);
                    u.set_health_can_confirm(false);
                }
                SelectAllRes::Ignored => {}
            }
        });
    }

    // 5. 生成冻结修复确认清单（纯内存验证，不执行下载；配置异常时保守拒绝）
    {
        let u = ui.as_weak();
        ui.on_health_preview(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_health()
                || health_is_busy(&u)
                || u.get_health_phase().as_str() != "ready"
            {
                return;
            }

            enum PreviewCheck {
                NoPlan,
                ConfigBlocked(&'static str),
                StaleContext,
                EmptySelection,
                Ready {
                    plan_gen: u64,
                    isolated: bool,
                    selected: Vec<String>,
                    preview: Result<RepairPreview, HealthError>,
                },
            }

            let check = HEALTH_STATE.with_borrow(|hs| {
                let Some(plan) = hs.plan.as_ref() else {
                    return PreviewCheck::NoPlan;
                };
                if let Some(msg) = repair_blocked_by_config(&hs.extra_issues) {
                    return PreviewCheck::ConfigBlocked(msg);
                }
                if !target_matches_current(&u, plan.target(), &hs.extra_issues) {
                    return PreviewCheck::StaleContext;
                }
                let selected = collect_selected_in_order(plan.report(), &hs.selected);
                if selected.is_empty() {
                    return PreviewCheck::EmptySelection;
                }
                let preview = run_preview_repair(plan, &selected);
                PreviewCheck::Ready {
                    plan_gen: hs.plan_gen,
                    isolated: plan.target().isolated,
                    selected,
                    preview,
                }
            });

            match check {
                PreviewCheck::NoPlan => {
                    clear_report_fields(&u);
                    clear_confirm_fields(&u);
                    u.set_health_phase(SharedString::from("idle"));
                    toast(&u, "当前无有效检查计划，请重新检查");
                }
                PreviewCheck::ConfigBlocked(msg) => {
                    clear_confirm_fields(&u);
                    u.set_health_error(SharedString::from(msg));
                    toast(&u, msg);
                }
                PreviewCheck::StaleContext => {
                    HEALTH_STATE.with_borrow_mut(|hs| {
                        hs.plan_gen = hs.plan_gen.wrapping_add(1);
                        hs.plan = None;
                        hs.extra_issues.clear();
                        hs.selected.clear();
                        hs.pending = None;
                    });
                    clear_report_fields(&u);
                    clear_confirm_fields(&u);
                    u.set_health_phase(SharedString::from("idle"));
                    u.set_health_error(SharedString::from(
                        "实例、游戏目录或配置已变化，请重新检查。",
                    ));
                    toast(&u, "实例或配置已变化，请重新检查");
                }
                PreviewCheck::EmptySelection => {
                    toast(&u, "请先勾选至少一项可修复的缺失文件");
                }
                PreviewCheck::Ready {
                    plan_gen,
                    isolated,
                    selected,
                    preview,
                } => match preview {
                    Ok(pv) => {
                        if pv.keys != selected || pv.files.is_empty() {
                            clear_confirm_fields(&u);
                            u.set_health_error(SharedString::from(
                                "预览清单与当前选择不一致，已拒绝进入确认，请重新检查。",
                            ));
                            toast(&u, "修复清单校验失败，请重新检查");
                            return;
                        }
                        let options = build_repair_options(&settings::Settings::load());
                        let confirm_files: Vec<SharedString> = pv
                            .files
                            .iter()
                            .map(|f| SharedString::from(sanitize_text(f, 512)))
                            .collect();
                        let confirm_size =
                            format!("{} 个文件 · 预计 {}", pv.files.len(), human_size(pv.total_bytes));
                        let confirm_risk = format_confirm_risk(&pv, isolated);

                        HEALTH_STATE.with_borrow_mut(|hs| {
                            if hs.plan_gen == plan_gen {
                                hs.pending = Some(PendingRepair {
                                    plan_gen,
                                    selected,
                                    preview: pv,
                                    options,
                                });
                            }
                        });

                        u.set_health_confirm_files(ModelRc::new(VecModel::from(confirm_files)));
                        u.set_health_confirm_size(SharedString::from(confirm_size));
                        u.set_health_confirm_risk(SharedString::from(confirm_risk));
                        u.set_health_can_confirm(true);
                        u.set_health_error(SharedString::default());
                        u.set_health_phase(SharedString::from("confirm"));
                    }
                    Err(err) => {
                        let (msg, target_phase) = format_health_error(&err);
                        clear_confirm_fields(&u);
                        u.set_health_error(SharedString::from(msg.as_str()));
                        if matches!(
                            err,
                            HealthError::Changed(_) | HealthError::InvalidTarget(_)
                        ) {
                            HEALTH_STATE.with_borrow_mut(|hs| {
                                hs.plan_gen = hs.plan_gen.wrapping_add(1);
                                hs.plan = None;
                                hs.extra_issues.clear();
                                hs.selected.clear();
                                hs.pending = None;
                            });
                            clear_report_fields(&u);
                            u.set_health_phase(SharedString::from(target_phase));
                        }
                        toast(&u, &msg);
                    }
                },
            }
        });
    }

    // 6. 从确认页返回报告页：保留勾选集合，废弃冻结确认快照
    {
        let u = ui.as_weak();
        ui.on_health_back(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_health()
                || health_is_busy(&u)
                || u.get_health_phase().as_str() != "confirm"
            {
                return;
            }
            let has_plan = HEALTH_STATE.with_borrow_mut(|hs| {
                hs.pending = None;
                hs.plan.is_some()
            });
            clear_confirm_fields(&u);
            u.set_health_error(SharedString::default());
            if has_plan {
                u.set_health_phase(SharedString::from("ready"));
            } else {
                clear_report_fields(&u);
                u.set_health_phase(SharedString::from("idle"));
            }
        });
    }

    // 7. 确认执行定向补全：复核上下文/策略/互斥 → 消费计划 → 占安装槽 → 后台修复 → 真实复查
    {
        let u = ui.as_weak();
        ui.on_health_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            if !u.get_show_health()
                || u.get_health_phase().as_str() != "confirm"
                || !u.get_health_can_confirm()
            {
                toast(&u, "请先选择修复项并进入确认清单");
                return;
            }

            // 第一步：只读核验目标、冲突、世代与下载策略（Busy 冲突保留原计划，不销毁报告）
            enum ConfirmPrecheck {
                MissingPlan,
                StaleContext(String),
                Conflict(String),
                Ok,
            }

            let precheck = HEALTH_STATE.with_borrow(|hs| {
                let (Some(plan), Some(pending)) = (hs.plan.as_ref(), hs.pending.as_ref()) else {
                    return ConfirmPrecheck::MissingPlan;
                };
                if pending.plan_gen != hs.plan_gen
                    || pending.selected.is_empty()
                    || pending.preview.keys != pending.selected
                {
                    return ConfirmPrecheck::StaleContext(
                        "当前修复计划已过期，请重新检查。".to_string(),
                    );
                }
                if let Some(msg) = repair_blocked_by_config(&hs.extra_issues) {
                    return ConfirmPrecheck::StaleContext(msg.to_string());
                }
                let cur_root = paths::game_dir();
                if !path_eq(&cur_root, &plan.target().game_root)
                    || selected_version_from_tls().as_deref() != Some(plan.target().version.as_str())
                    || u.get_sel_name().as_str() != plan.target().version.as_str()
                    || !version_exists_in_state(&plan.target().version)
                {
                    return ConfirmPrecheck::StaleContext(
                        "实例或游戏目录已变化，旧确认清单已失效，请重新检查。".to_string(),
                    );
                }
                let (cur_target, cur_extra) = build_target(&cur_root, &plan.target().version);
                if let Some(msg) = repair_blocked_by_config(&cur_extra) {
                    return ConfirmPrecheck::StaleContext(msg.to_string());
                }
                if !targets_equal(&cur_target, plan.target()) {
                    return ConfirmPrecheck::StaleContext(
                        "实例、游戏目录或相关配置已变化，旧确认清单已失效，请重新检查。"
                            .to_string(),
                    );
                }
                let cur_options = build_repair_options(&settings::Settings::load());
                if cur_options != pending.options {
                    return ConfirmPrecheck::StaleContext(
                        "下载源或下载策略已变更，旧确认清单已失效，请重新检查并确认。".to_string(),
                    );
                }
                if let Some(msg) = forward_conflict(&u, plan.target(), "修复实例文件") {
                    return ConfirmPrecheck::Conflict(msg);
                }
                if install_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
                    || u.get_install_busy()
                {
                    return ConfirmPrecheck::Conflict(
                        "当前安装或下载任务位已被占用，请等待完成后再修复".to_string(),
                    );
                }
                ConfirmPrecheck::Ok
            });

            match precheck {
                ConfirmPrecheck::MissingPlan => {
                    clear_confirm_fields(&u);
                    clear_report_fields(&u);
                    u.set_health_phase(SharedString::from("idle"));
                    toast(&u, "修复计划已失效，请重新检查");
                    return;
                }
                ConfirmPrecheck::StaleContext(msg) => {
                    HEALTH_STATE.with_borrow_mut(|hs| {
                        hs.plan_gen = hs.plan_gen.wrapping_add(1);
                        hs.plan = None;
                        hs.extra_issues.clear();
                        hs.selected.clear();
                        hs.pending = None;
                    });
                    clear_confirm_fields(&u);
                    clear_report_fields(&u);
                    u.set_health_phase(SharedString::from("idle"));
                    u.set_health_error(SharedString::from(msg.as_str()));
                    toast(&u, &msg);
                    return;
                }
                ConfirmPrecheck::Conflict(msg) => {
                    toast(&u, &msg);
                    return;
                }
                ConfirmPrecheck::Ok => {}
            }

            // 第二步：按值消费计划，保证同一计划最多被执行一次
            let taken = HEALTH_STATE.with_borrow_mut(|hs| {
                let plan = hs.plan.take()?;
                let pending = hs.pending.take()?;
                let extra = std::mem::take(&mut hs.extra_issues);
                hs.selected.clear();
                hs.plan_gen = hs.plan_gen.wrapping_add(1);
                Some((plan, pending, extra, hs.plan_gen))
            });
            let Some((plan, pending, extra_issues, repair_plan_gen)) = taken else {
                clear_confirm_fields(&u);
                clear_report_fields(&u);
                u.set_health_phase(SharedString::from("idle"));
                toast(&u, "修复计划已被消费或失效，请重新检查");
                return;
            };

            let target = plan.target().clone();
            let selected_count = pending.selected.len();
            let op_gen = HEALTH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;

            // 复用安装槽，使下载管理页的取消按钮与健康检查弹窗共享同一个 Progress
            let (prog, _slot_emitter) = DownloadSlot::Install.start(
                &u,
                &target.version,
                "健康检查修复",
                "核对修复计划",
            );
            let slot_cancel = Arc::clone(&prog.cancel);

            let active = ActiveHealthOp {
                op_gen,
                phase: ActivePhase::Repairing,
                target: target.clone(),
                progress: prog.clone(),
            };
            if let Err(msg) = try_begin_active(active) {
                DownloadSlot::Install.finish_if_owner(&u, &slot_cancel);
                drop(plan);
                clear_confirm_fields(&u);
                clear_report_fields(&u);
                u.set_health_phase(SharedString::from("idle"));
                toast(&u, &msg);
                return;
            }

            HEALTH_STATE.with_borrow_mut(|hs| {
                hs.active_op_gen = Some(op_gen);
            });

            clear_confirm_fields(&u);
            u.set_health_busy(true);
            u.set_health_cancelling(false);
            u.set_health_phase(SharedString::from("repairing"));
            u.set_health_error(SharedString::default());
            u.set_health_status(SharedString::from(format!(
                "正在核对并补全所选 {selected_count} 个缺失游戏文件…"
            )));
            start_poll_timer(&u, op_gen, prog.clone(), Some(Arc::clone(&slot_cancel)));
            log_info!(
                "开始健康检查定向修复：实例={}，选中={} 项",
                target.version,
                selected_count
            );
            push_log(
                &u,
                &format!(
                    "[Glaze] 开始健康检查定向修复「{}」（{} 项）",
                    target.version, selected_count
                ),
            );

            let weak = u.as_weak();
            let target_bg = target.clone();
            let selected_bg = pending.selected;
            let options_bg = pending.options;
            let slot_cancel_bg = Arc::clone(&slot_cancel);
            let extra_bg = extra_issues;

            let spawned = std::thread::Builder::new()
                .name("glaze-health-repair".into())
                .spawn(move || {
                    let mut guard = HealthWorkerGuard::new(
                        weak.clone(),
                        op_gen,
                        Some(Arc::clone(&slot_cancel_bg)),
                    );

                    let repair_res = match build_repair_runtime() {
                        Ok(rt) => rt.block_on(run_repair_selected(
                            plan,
                            selected_bg,
                            options_bg,
                            &prog,
                        )),
                        Err(e) => {
                            drop(plan);
                            Err(HealthError::Failed(format!("无法创建运行时：{e}")))
                        }
                    };

                    // 决定是否进入修复后的真实只读复查：
                    // 仅当修复返回 Ok(outcome) 且未被取消时才进入复查；
                    // 外部取消（弹窗/下载管理/上下文变更）绝不自动重启检查循环。
                    let outcome = match repair_res {
                        Ok(outcome) if !outcome.cancelled && !prog.cancelled() => outcome,
                        other => {
                            let _ = slint::invoke_from_event_loop(move || {
                                guard.disarm();
                                clear_active(op_gen);
                                let is_current_op = HEALTH_STATE.with_borrow_mut(|hs| {
                                    if hs.active_op_gen == Some(op_gen) {
                                        hs.active_op_gen = None;
                                        if let Some(t) = hs.poll_timer.take() {
                                            t.stop();
                                        }
                                        true
                                    } else {
                                        false
                                    }
                                });
                                let Some(u) = weak.upgrade() else { return };
                                DownloadSlot::Install.finish_if_owner(&u, &slot_cancel_bg);
                                if !is_current_op {
                                    return;
                                }

                                u.set_health_busy(false);
                                u.set_health_cancelling(false);
                                u.set_health_progress(0.0);
                                u.set_health_indeterminate(true);
                                u.set_health_progress_text(SharedString::default());
                                clear_report_fields(&u);
                                clear_confirm_fields(&u);

                                match other {
                                    Ok(outcome) => {
                                        let note = "已取消，未自动复查，请手动点击「重新检查」确认最新状态";
                                        let text = format_repair_result_text(&outcome, None, Some(note));
                                        let safe = scrub_for_log(&text);
                                        log_info!("健康检查定向修复已取消（{}）：{safe}", target_bg.version);
                                        push_log(&u, &format!("[Glaze] {safe}"));
                                        if u.get_show_health() {
                                            u.set_health_phase(SharedString::from("idle"));
                                            u.set_health_last_result(SharedString::from(text));
                                            u.set_health_status(SharedString::from(
                                                "修复已取消，请手动点击「重新检查」。",
                                            ));
                                        }
                                        toast(&u, "已取消定向修复");
                                    }
                                    Err(HealthError::Cancelled) => {
                                        log_info!("健康检查定向修复已取消（{}）", target_bg.version);
                                        push_log(
                                            &u,
                                            &format!("[Glaze] 已取消「{}」的定向修复", target_bg.version),
                                        );
                                        if u.get_show_health() {
                                            u.set_health_phase(SharedString::from("idle"));
                                            u.set_health_last_result(SharedString::from(
                                                "已取消修复，未对正式游戏文件产生变更。可手动点击「重新检查」。",
                                            ));
                                            u.set_health_status(SharedString::from("已取消定向修复。"));
                                        }
                                        toast(&u, "已取消定向修复");
                                    }
                                    Err(err) => {
                                        let (msg, phase) = format_health_error(&err);
                                        let safe = scrub_for_log(&msg);
                                        log_error!(
                                            "健康检查定向修复失败（{}）：{safe}",
                                            target_bg.version
                                        );
                                        push_log(
                                            &u,
                                            &format!(
                                                "[Glaze] 定向修复未完成（{}）：{safe}",
                                                target_bg.version
                                            ),
                                        );
                                        if u.get_show_health() {
                                            u.set_health_phase(SharedString::from(if phase == "ready" {
                                                "error"
                                            } else {
                                                phase
                                            }));
                                            u.set_health_error(SharedString::from(msg.as_str()));
                                            u.set_health_status(SharedString::from(
                                                "定向修复未完成，请查看说明后重新检查。",
                                            ));
                                        }
                                        toast(&u, &msg);
                                    }
                                }
                            });
                            return;
                        }
                    };

                    // 修复阶段已完成且暂存已收尾：创建全新的复查 Progress（禁止继承已取消标志），
                    // 在同一 op_gen 下无缝切入 ActivePhase::Rechecking，保持全局生命周期保护。
                    let recheck_prog = net::Progress::new("正在重新只读检查实例…");
                    if !transition_active_to_rechecking(op_gen, recheck_prog.clone()) {
                        let _ = slint::invoke_from_event_loop(move || {
                            guard.disarm();
                            clear_active(op_gen);
                            let is_current_op = HEALTH_STATE.with_borrow_mut(|hs| {
                                if hs.active_op_gen == Some(op_gen) {
                                    hs.active_op_gen = None;
                                    if let Some(t) = hs.poll_timer.take() {
                                        t.stop();
                                    }
                                    true
                                } else {
                                    false
                                }
                            });
                            let Some(u) = weak.upgrade() else { return };
                            DownloadSlot::Install.finish_if_owner(&u, &slot_cancel_bg);
                            if !is_current_op {
                                return;
                            }
                            u.set_health_busy(false);
                            u.set_health_cancelling(false);
                            clear_report_fields(&u);
                            clear_confirm_fields(&u);
                            let text = format_repair_result_text(
                                &outcome,
                                None,
                                Some("已取消，未自动复查，请手动点击「重新检查」"),
                            );
                            if u.get_show_health() {
                                u.set_health_phase(SharedString::from("idle"));
                                u.set_health_last_result(SharedString::from(text));
                                u.set_health_status(SharedString::from(
                                    "修复已结束但未自动复查，请手动重新检查。",
                                ));
                            }
                        });
                        return;
                    }

                    // 通知 UI 释放安装槽（修复已完成）并切到 rechecking 进度轮询
                    {
                        let weak_mid = weak.clone();
                        let slot_mid = Arc::clone(&slot_cancel_bg);
                        let prog_mid = recheck_prog.clone();
                        let mid_text = format_repair_result_text(
                            &outcome,
                            None,
                            Some("正在执行修复后只读复查…"),
                        );
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(u) = weak_mid.upgrade() else { return };
                            DownloadSlot::Install.finish_if_owner(&u, &slot_mid);
                            let still_ours = active_health().is_some_and(|op| {
                                op.op_gen == op_gen && op.phase == ActivePhase::Rechecking
                            });
                            if !still_ours {
                                return;
                            }
                            if u.get_show_health() {
                                u.set_health_phase(SharedString::from("rechecking"));
                                u.set_health_cancelling(false);
                                u.set_health_last_result(SharedString::from(mid_text));
                                u.set_health_status(SharedString::from(
                                    "文件补全阶段已结束，正在重新只读检查实例…",
                                ));
                            }
                            start_poll_timer(&u, op_gen, prog_mid, None);
                        });
                    }

                    // 执行真实的修复后只读扫描（全新 HealthPlan）
                    let recheck_res = run_scan(target_bg.clone(), &recheck_prog);

                    let _ = slint::invoke_from_event_loop(move || {
                        guard.disarm();
                        clear_active(op_gen);
                        let is_current_op = HEALTH_STATE.with_borrow_mut(|hs| {
                            if hs.active_op_gen == Some(op_gen) {
                                hs.active_op_gen = None;
                                if let Some(t) = hs.poll_timer.take() {
                                    t.stop();
                                }
                                true
                            } else {
                                false
                            }
                        });
                        let Some(u) = weak.upgrade() else { return };
                        // 幂等兜底：若中间态回调尚未执行，在此安全释放安装槽
                        DownloadSlot::Install.finish_if_owner(&u, &slot_cancel_bg);
                        if !is_current_op {
                            drop(recheck_res);
                            return;
                        }

                        let recheck_cancelled =
                            recheck_prog.cancelled() || u.get_health_cancelling();
                        u.set_health_busy(false);
                        u.set_health_cancelling(false);
                        u.set_health_progress(0.0);
                        u.set_health_indeterminate(true);
                        u.set_health_progress_text(SharedString::default());

                        let same_gen = HEALTH_STATE.with_borrow(|hs| hs.plan_gen == repair_plan_gen);
                        let same_context = same_gen
                            && u.get_show_health()
                            && target_matches_current(&u, &target_bg, &extra_bg);

                        if recheck_cancelled {
                            drop(recheck_res);
                            let text = format_repair_result_text(
                                &outcome,
                                None,
                                Some("修复后复查已取消，请手动点击「重新检查」确认最新状态"),
                            );
                            let safe = scrub_for_log(&text);
                            log_info!("健康检查复查已取消（{}）：{safe}", target_bg.version);
                            push_log(&u, &format!("[Glaze] {safe}"));
                            if u.get_show_health() {
                                clear_report_fields(&u);
                                clear_confirm_fields(&u);
                                u.set_health_phase(SharedString::from("idle"));
                                u.set_health_last_result(SharedString::from(text));
                                u.set_health_status(SharedString::from(
                                    "复查已取消，请手动点击「重新检查」。",
                                ));
                            }
                            toast(&u, "已取消复查");
                            return;
                        }

                        if !same_context {
                            drop(recheck_res);
                            let text = format_repair_result_text(
                                &outcome,
                                None,
                                Some("复查期间上下文已变化，请重新检查"),
                            );
                            let safe = scrub_for_log(&text);
                            log_info!("健康检查修复完成但上下文已变更（{}）：{safe}", target_bg.version);
                            push_log(&u, &format!("[Glaze] {safe}"));
                            if u.get_show_health() {
                                clear_report_fields(&u);
                                clear_confirm_fields(&u);
                                u.set_health_phase(SharedString::from("idle"));
                                u.set_health_last_result(SharedString::from(text));
                                u.set_health_error(SharedString::from(
                                    "实例、游戏目录或配置已变化，旧复查结果已丢弃，请重新检查。",
                                ));
                            }
                            return;
                        }

                        match recheck_res {
                            Ok(new_plan) => {
                                if !targets_equal(new_plan.target(), &target_bg) {
                                    drop(new_plan);
                                    clear_report_fields(&u);
                                    u.set_health_phase(SharedString::from("error"));
                                    u.set_health_error(SharedString::from(
                                        "复查返回的目标与当前实例不一致，请重新检查。",
                                    ));
                                    return;
                                }
                                let remaining = new_plan.report().issues.len() + extra_bg.len();
                                let summary_text = format_repair_result_text(
                                    &outcome,
                                    Some(remaining),
                                    None,
                                );
                                let safe = scrub_for_log(&summary_text);
                                log_info!("健康检查修复并复查完成（{}）：{safe}", target_bg.version);
                                push_log(&u, &format!("[Glaze] {safe}"));

                                // 复查使用全新空选择集合，新问题绝不继承旧选择
                                let empty_sel = BTreeSet::new();
                                fill_report_ui(&u, new_plan.report(), &extra_bg, &empty_sel);
                                u.set_health_last_result(SharedString::from(summary_text));
                                u.set_health_error(SharedString::default());
                                u.set_health_phase(SharedString::from("ready"));
                                HEALTH_STATE.with_borrow_mut(|hs| {
                                    if hs.plan_gen == repair_plan_gen {
                                        hs.plan = Some(new_plan);
                                        hs.extra_issues = extra_bg;
                                        hs.selected.clear();
                                        hs.pending = None;
                                    }
                                });
                            }
                            Err(err) => {
                                let (err_msg, _) = format_health_error(&err);
                                let summary_text = format_repair_result_text(
                                    &outcome,
                                    None,
                                    Some("修复后自动复查失败，请手动重新检查"),
                                );
                                let safe_err = scrub_for_log(&err_msg);
                                log_warn!(
                                    "健康检查修复后复查失败（{}）：{safe_err}",
                                    target_bg.version
                                );
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] 修复后复查失败（{}）：{safe_err}",
                                        target_bg.version
                                    ),
                                );
                                clear_report_fields(&u);
                                clear_confirm_fields(&u);
                                u.set_health_last_result(SharedString::from(summary_text));
                                u.set_health_error(SharedString::from(err_msg));
                                u.set_health_phase(SharedString::from("error"));
                                u.set_health_status(SharedString::from(
                                    "修复后复查未能完成，请手动点击「重新检查」。",
                                ));
                            }
                        }
                    });
                });

            if let Err(e) = spawned {
                clear_active(op_gen);
                stop_poll_timer();
                DownloadSlot::Install.finish_if_owner(&u, &slot_cancel);
                HEALTH_STATE.with_borrow_mut(|hs| {
                    if hs.active_op_gen == Some(op_gen) {
                        hs.active_op_gen = None;
                    }
                });
                u.set_health_busy(false);
                u.set_health_cancelling(false);
                clear_report_fields(&u);
                clear_confirm_fields(&u);
                u.set_health_phase(SharedString::from("error"));
                let msg = format!("无法启动修复工作线程：{}", scrub_for_log(&e.to_string()));
                u.set_health_error(SharedString::from(msg.as_str()));
                log_error!("{msg}");
                push_log(&u, &format!("[Glaze] {msg}"));
            }
        });
    }

    // 8. 取消活动工作：仅请求取消并等待工作线程安全退出，禁止重复取消或提前解锁
    {
        let u = ui.as_weak();
        ui.on_health_cancel(move || {
            let Some(u) = u.upgrade() else { return };
            let Some(op) = active_health() else {
                return;
            };
            if u.get_health_cancelling() {
                return;
            }
            op.progress.cancel.store(true, Ordering::Relaxed);
            op.progress.set_label("正在取消…");
            if op.phase == ActivePhase::Repairing {
                mark_install_task_cancelling_if_owner(&u, &op.progress.cancel);
            }
            u.set_health_cancelling(true);
            u.set_health_indeterminate(true);
            u.set_health_progress_text(SharedString::from("正在取消…"));
            u.set_health_status(SharedString::from("正在取消，等待后台任务安全收尾…"));
            toast(&u, "正在取消…");
        });
    }

    // 9. 关闭弹窗：仅在非忙态关闭并销毁计划，下次打开无旧报告残影
    {
        let u = ui.as_weak();
        ui.on_health_close(move || {
            let Some(u) = u.upgrade() else { return };
            if health_is_busy(&u) || u.get_health_cancelling() {
                if let Some(msg) = busy_message_if_busy(&u) {
                    toast(&u, &msg);
                }
                return;
            }
            HEALTH_STATE.with_borrow_mut(|hs| {
                hs.plan_gen = hs.plan_gen.wrapping_add(1);
                hs.plan = None;
                hs.extra_issues.clear();
                hs.selected.clear();
                hs.pending = None;
                if let Some(t) = hs.poll_timer.take() {
                    t.stop();
                }
            });
            reset_health_dialog_ui(&u);
            u.set_show_health(false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::install::health::HealthSummary;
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

    fn create_synthetic_instance(game_root: &Path, id: &str) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(vdir.join("mods")).unwrap();
        std::fs::write(
            vdir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","type":"release","clientVersion":"1.21.1","mainClass":"net.minecraft.client.main.Main","libraries":[]}}"#
            ),
        )
        .unwrap();
    }

    fn write_synthetic_mod_jar(path: &Path, id: &str, name: &str, version: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("fabric.mod.json", opt).unwrap();
        let body = format!(
            r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}","description":"Synthetic test mod"}}"#
        );
        zw.write_all(body.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    fn assert_health_blocked_toast(ui: &AppWindow, ctx: &str) {
        let text = ui.get_toast_text().to_string();
        assert!(
            ui.get_show_toast()
                && (text.contains("健康检查")
                    || text.contains("定向补全")
                    || text.contains("复查")
                    || text.contains("检查或修复")),
            "{ctx} 应被 G11 忙态阻断并提示，实际 show_toast={} toast={text:?}",
            ui.get_show_toast()
        );
    }

    fn assert_reverse_mutex_blocked(
        ui: &AppWindow,
        root_a: &Path,
        inst_a_jar: &Path,
        dummy_pack: &Path,
        phase_label: &str,
        check_install_not_busy: bool,
    ) {
        // 1. 启动游戏
        clear_toast(ui);
        ui.invoke_launch();
        assert!(!ui.get_launching(), "{phase_label}：必须阻断启动游戏");
        assert_health_blocked_toast(ui, &format!("{phase_label} launch"));

        // 2. 自绘退出按钮（被阻断时仅提示，不隐藏窗口也不退出事件循环）
        clear_toast(ui);
        ui.invoke_quit();
        assert_health_blocked_toast(ui, &format!("{phase_label} quit"));

        // 3. Alt+F4 关闭请求
        clear_toast(ui);
        assert_eq!(
            crate::window_state::handle_close_request(ui),
            slint::CloseRequestResponse::KeepWindowShown,
            "{phase_label}：必须阻断 Alt+F4 关闭"
        );
        assert_health_blocked_toast(ui, &format!("{phase_label} Alt+F4"));

        // 4. 启动器自更新安装
        clear_toast(ui);
        ui.invoke_install_update();
        assert!(!ui.get_update_busy(), "{phase_label}：必须阻断自更新安装");
        assert_health_blocked_toast(ui, &format!("{phase_label} install_update"));

        // 5. 游戏安装、全量修复、加载器、导入整合包、实例覆盖保存
        clear_toast(ui);
        ui.invoke_open_install("1.21.1".into());
        assert!(!ui.get_show_install(), "{phase_label}：必须阻断打开安装弹窗");
        assert_health_blocked_toast(ui, &format!("{phase_label} open_install"));

        clear_toast(ui);
        ui.invoke_repair_version();
        if check_install_not_busy {
            assert!(!ui.get_install_busy(), "{phase_label}：必须阻断全量修复");
        }
        assert_health_blocked_toast(ui, &format!("{phase_label} repair_version"));

        clear_toast(ui);
        ui.invoke_open_loader();
        assert!(!ui.get_show_loader(), "{phase_label}：必须阻断打开加载器安装");
        assert_health_blocked_toast(ui, &format!("{phase_label} open_loader"));

        clear_toast(ui);
        crate::ui::pack::start(ui, dummy_pack.to_path_buf());
        if check_install_not_busy {
            assert!(!ui.get_install_busy(), "{phase_label}：必须阻断整合包导入");
        }
        assert_health_blocked_toast(ui, &format!("{phase_label} pack::start"));

        ui.set_ins_name("InstA".into());
        clear_toast(ui);
        ui.invoke_save_ins();
        assert_health_blocked_toast(ui, &format!("{phase_label} save_ins"));

        // 6. 切换游戏根与版本隔离设置
        clear_toast(ui);
        ui.invoke_switch_root("r_b".into());
        assert_eq!(
            settings::Settings::load().active_root,
            "r_a",
            "{phase_label}：必须阻断切换游戏根"
        );
        assert_health_blocked_toast(ui, &format!("{phase_label} switch_root"));

        clear_toast(ui);
        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        assert!(ui.get_cfg_isolation(), "{phase_label}：必须阻断切换版本隔离");
        assert!(settings::Settings::load().version_isolation);
        assert_health_blocked_toast(ui, &format!("{phase_label} cfg_isolation"));

        // 7. 资源下载（无网络前提下入口首行即被 busy 拦截）
        clear_toast(ui);
        ui.invoke_res_dl_ver(0);
        assert!(!ui.get_res_dl_busy(), "{phase_label}：必须阻断资源下载");
        assert_health_blocked_toast(ui, &format!("{phase_label} res_dl_ver"));

        // 8. Mod 管理（启禁用 / 锁定 / 检查更新 / 批量更新）
        clear_toast(ui);
        ui.invoke_mod_toggle(0);
        assert!(inst_a_jar.is_file(), "{phase_label}：不得修改磁盘 Mod 文件");
        assert_health_blocked_toast(ui, &format!("{phase_label} mod_toggle"));

        clear_toast(ui);
        ui.invoke_mod_toggle_lock(0);
        assert_health_blocked_toast(ui, &format!("{phase_label} mod_toggle_lock"));

        clear_toast(ui);
        ui.invoke_mod_check_updates();
        assert!(!ui.get_mod_checking(), "{phase_label}：必须阻断 Mod 检查更新");
        assert_health_blocked_toast(ui, &format!("{phase_label} mod_check_updates"));

        clear_toast(ui);
        ui.invoke_mod_batch_update();
        assert!(!ui.get_mod_batch_busy(), "{phase_label}：必须阻断 Mod 批量更新");
        assert_health_blocked_toast(ui, &format!("{phase_label} mod_batch_update"));
        clear_toast(ui);
        ui.invoke_mod_batch_confirm();
        assert!(!ui.get_mod_batch_busy());
        assert_health_blocked_toast(ui, &format!("{phase_label} mod_batch_confirm"));

        clear_toast(ui);
        ui.invoke_mod_batch_undo();
        assert!(!ui.get_mod_batch_busy());
        assert_health_blocked_toast(ui, &format!("{phase_label} mod_batch_undo"));

        // 9. G03 缺件检测与重试
        super::super::missing::open_target(
            ui,
            crate::mc::modpack::missing::Target {
                game_root: root_a.to_path_buf(),
                name: "InstA".into(),
                isolated: true,
            },
        );
        clear_toast(ui);
        ui.invoke_recheck_pack_missing();
        assert_health_blocked_toast(ui, &format!("{phase_label} G03 recheck"));
        clear_toast(ui);
        ui.invoke_retry_pack_missing();
        if check_install_not_busy {
            assert!(!ui.get_install_busy(), "{phase_label}：必须阻断 G03 重试");
        }
        assert_health_blocked_toast(ui, &format!("{phase_label} G03 retry"));
        ui.set_show_pack_missing(false);

        // 10. G04 删除 / G08 克隆 / G09 存档 / G10 升级
        clear_toast(ui);
        ui.invoke_prepare_delete();
        assert!(!ui.get_show_del(), "{phase_label}：必须阻断 G04 删除");
        assert_health_blocked_toast(ui, &format!("{phase_label} G04 prepare_delete"));

        clear_toast(ui);
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "{phase_label}：必须阻断 G08 克隆");
        assert_health_blocked_toast(ui, &format!("{phase_label} G08 open_clone"));

        clear_toast(ui);
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves(), "{phase_label}：必须阻断 G09 存档管理");
        assert_health_blocked_toast(ui, &format!("{phase_label} G09 open_saves"));

        clear_toast(ui);
        ui.invoke_open_upgrade();
        assert!(!ui.get_show_upgrade(), "{phase_label}：必须阻断 G10 整合包升级");
        assert_health_blocked_toast(ui, &format!("{phase_label} G10 open_upgrade"));
    }

    #[allow(clippy::too_many_arguments)]
    fn make_issue(
        key: &str,
        group: HealthGroup,
        level: HealthLevel,
        kind: HealthKind,
        action: HealthAction,
        files: &[&str],
        bytes: Option<u64>,
        shared: bool,
    ) -> HealthIssue {
        HealthIssue {
            key: key.to_string(),
            group,
            level,
            kind,
            title: format!("问题 {key}"),
            files: files.iter().map(|s| s.to_string()).collect(),
            evidence: format!("依据：{key}"),
            advice: format!("建议：{key}"),
            action,
            bytes,
            shared,
        }
    }

    fn sample_report(issues: Vec<HealthIssue>, incomplete: bool) -> HealthReport {
        HealthReport {
            summary: HealthSummary {
                mc: Some("1.21.1".to_string()),
                loader: Some("fabric".to_string()),
                loader_version: Some("0.16.14".to_string()),
                java_required: Some(21),
                java_requirement_explicit: true,
                files_checked: 64,
                mods_checked: 12,
                mods_unknown: if incomplete { 1 } else { 0 },
                incomplete,
            },
            issues,
        }
    }

    fn default_preview_hook(
        plan: &FakeHealthPlan,
        selected: &[String],
    ) -> Result<RepairPreview, HealthError> {
        if selected.is_empty() {
            return Err(HealthError::InvalidSelection("未选择任何修复项".into()));
        }
        let mut seen = BTreeSet::new();
        let mut files = Vec::new();
        let mut total_bytes = 0u64;
        let mut shared_count = 0usize;
        for key in selected {
            if !seen.insert(key.clone()) {
                return Err(HealthError::InvalidSelection(format!("重复的修复项：{key}")));
            }
            let Some(issue) = plan.report.issues.iter().find(|i| i.key == *key) else {
                return Err(HealthError::InvalidSelection(format!("未知修复项：{key}")));
            };
            if issue.action != HealthAction::DownloadMissing {
                return Err(HealthError::InvalidSelection(format!("不可修复项：{key}")));
            }
            files.extend(issue.files.iter().cloned());
            total_bytes = total_bytes.saturating_add(issue.bytes.unwrap_or(0));
            if issue.shared {
                shared_count += 1;
            }
        }
        Ok(RepairPreview {
            keys: selected.to_vec(),
            files,
            total_bytes,
            shared_count,
        })
    }

    fn set_hooks(hooks: Option<TestHealthHooks>) {
        *TEST_HEALTH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hooks;
    }

    fn health_items_vec(ui: &AppWindow) -> Vec<HealthIssueItem> {
        let model = ui.get_health_items();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn string_list(model: ModelRc<SharedString>) -> Vec<String> {
        (0..model.row_count())
            .filter_map(|i| model.row_data(i).map(|s| s.to_string()))
            .collect()
    }

    #[test]
    fn sanitize_text_strips_control_chars_and_bounds_length() {
        let raw = "line1\r\n\t\x07line2   \x1b[31mred";
        let out = sanitize_text(raw, 64);
        assert!(!out.chars().any(|c| c.is_control()), "{out}");
        assert!(out.contains("line1 line2"));

        let long = "甲".repeat(30);
        let bounded = sanitize_text(&long, 10);
        assert_eq!(bounded.chars().count(), 11);
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn format_repair_result_never_hides_failures_cancellation_or_residual() {
        let partial = RepairOutcome {
            repaired: vec!["lib:a".into(), "lib:b".into()],
            failed: vec![("lib:c".into(), "校验失败".into())],
            skipped: vec!["asset:d".into()],
            cancelled: false,
            residual: Some(r"C:\Users\alice\temp\.stage-1".into()),
        };
        let msg = format_repair_result_text(&partial, Some(3), None);
        assert!(msg.contains("已补全 2 个文件"), "{msg}");
        assert!(msg.contains("1 项失败"), "{msg}");
        assert!(msg.contains("跳过 1 项"), "{msg}");
        assert!(msg.contains("复查后仍有 3 项需处理"), "{msg}");
        assert!(msg.contains("残留位置"), "{msg}");
        assert!(!msg.contains("alice"), "残留路径进入展示/日志前应脱敏：{msg}");

        let cancelled = RepairOutcome {
            repaired: vec!["lib:a".into()],
            failed: Vec::new(),
            skipped: Vec::new(),
            cancelled: true,
            residual: None,
        };
        let cancel_msg = format_repair_result_text(
            &cancelled,
            None,
            Some("已取消，未自动复查，请手动点击「重新检查」"),
        );
        assert!(cancel_msg.contains("已取消修复"), "{cancel_msg}");
        assert!(cancel_msg.contains("已补全 1 个文件"), "{cancel_msg}");
        assert!(cancel_msg.contains("重新检查"), "{cancel_msg}");
    }

    #[test]
    fn collect_selected_in_order_only_emits_repairable_keys() {
        let report = sample_report(
            vec![
                make_issue(
                    "adv:1",
                    HealthGroup::DuplicateMods,
                    HealthLevel::Warning,
                    HealthKind::DuplicateModId,
                    HealthAction::None,
                    &["mods/a.jar", "mods/b.jar"],
                    None,
                    false,
                ),
                make_issue(
                    "fix:1",
                    HealthGroup::GameFiles,
                    HealthLevel::Error,
                    HealthKind::FileMissing,
                    HealthAction::DownloadMissing,
                    &["libraries/a.jar"],
                    Some(2048),
                    true,
                ),
                make_issue(
                    "fix:2",
                    HealthGroup::GameFiles,
                    HealthLevel::Error,
                    HealthKind::FileMissing,
                    HealthAction::DownloadMissing,
                    &["assets/objects/ab/ab01"],
                    Some(1024),
                    true,
                ),
            ],
            false,
        );
        let mut sel = BTreeSet::new();
        sel.insert("adv:1".to_string());
        sel.insert("fix:2".to_string());
        sel.insert("fake:999".to_string());
        sel.insert("fix:1".to_string());
        assert_eq!(
            collect_selected_in_order(&report, &sel),
            vec!["fix:1".to_string(), "fix:2".to_string()]
        );
    }

    #[test]
    fn config_error_conservatively_blocks_repair_and_selection() {
        let extra = vec![make_issue(
            "ui:instance-config-invalid:InstA",
            HealthGroup::Java,
            HealthLevel::Unknown,
            HealthKind::MetadataUnknown,
            HealthAction::None,
            &["versions/InstA/glaze/config.json"],
            None,
            false,
        )];
        assert!(repair_blocked_by_config(&[]).is_none());
        assert!(repair_blocked_by_config(&extra).is_some());

        let missing_lib = make_issue(
            "fix:1",
            HealthGroup::GameFiles,
            HealthLevel::Error,
            HealthKind::FileMissing,
            HealthAction::DownloadMissing,
            &["libraries/a.jar"],
            Some(2048),
            true,
        );
        let mut sel = BTreeSet::new();
        sel.insert("fix:1".to_string());
        let blocked_row = issue_to_slint(&missing_lib, &sel, false);
        assert!(!blocked_row.repairable, "配置异常时不得暴露可修复勾选");
        assert!(!blocked_row.selected, "配置异常时不得处于选中状态");
        assert!(blocked_row.size_text.is_empty());

        let allowed_row = issue_to_slint(&missing_lib, &sel, true);
        assert!(allowed_row.repairable);
        assert!(allowed_row.selected);
    }

    #[test]
    #[ignore = "G11 isolated Slint callback integration"]
    fn health_callbacks() {
        reset_test_state();
        super::super::cloning::reset_test_state();
        super::super::saves::reset_test_state();
        super::super::upgrade::reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent().expect("project directory")
            .join("Temp")
            .join(format!("g11-{}", uuid::Uuid::new_v4()));
        let launcher_dir = root.join("launcher");
        let root_a = root.join("root-a");
        let root_b = root.join("root-b");
        std::fs::create_dir_all(&launcher_dir).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &launcher_dir);
        let _ = paths::init();
        configure_two_roots(&root_a, &root_b, true);

        create_synthetic_instance(&root_a, "InstA");
        create_synthetic_instance(&root_a, "InstB");
        create_synthetic_instance(&root_b, "InstA");
        let inst_a_jar = root_a
            .join("versions")
            .join("InstA")
            .join("mods")
            .join("sample_mod.jar");
        write_synthetic_mod_jar(&inst_a_jar, "samplemod", "SampleMod", "1.0.0");
        let dummy_pack = root.join("dummy.mrpack");
        std::fs::write(&dummy_pack, b"placeholder-not-imported").unwrap();

        let ui = AppWindow::new().unwrap();
        ui.set_cfg_isolation(true);
        let state = Rc::new(RefCell::new(AppState {
            root: launcher_dir.clone(),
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

        crate::ui::home::bind(&ui, state.clone());
        crate::ui::settings::bind(&ui, state.clone());
        crate::ui::update::bind(&ui);
        crate::ui::resource::bind(&ui, state.clone());
        crate::ui::version::bind(&ui, state.clone());
        crate::ui::mods::bind(&ui);
        crate::ui::downloads::bind(&ui);
        crate::ui::shell::bind(&ui, state.clone());
        crate::ui::install::bind(&ui, state.clone());

        {
            let mut s = state.borrow_mut();
            rescan_into(&ui, &mut s);
            refresh_dl(&ui, &s);
        }

        // ===== 1. 无选择打开：拒绝并提示 =====
        state.borrow_mut().sel = None;
        ui.set_sel_name(SharedString::default());
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health(), "未选中实例不得打开健康检查弹窗");
        assert!(ui.get_show_toast());

        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstA");
        let _mods_recover_init = crate::ui::mods::set_test_recover_hook(|_| Ok(()));
        crate::ui::mods::enter(&ui);
        wait_until(
            &ui,
            |_| !crate::ui::mods::test_is_scanning(),
            Duration::from_secs(10),
            "G07 合成 Mod 初始扫描超时",
        );

        // ===== 2. 打开自动只读检查：默认零选择、单选/多选/全选/清空、不可修 key 注入被拒绝 =====
        let scan_calls = Arc::new(AtomicUsize::new(0));
        let repair_selected_seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let repaired_keys = Arc::new(Mutex::new(BTreeSet::<String>::new()));

        {
            let scan_calls = Arc::clone(&scan_calls);
            let repaired_keys_for_scan = Arc::clone(&repaired_keys);
            let repaired_keys = Arc::clone(&repaired_keys);
            let repair_selected_seen = Arc::clone(&repair_selected_seen);
            set_hooks(Some(TestHealthHooks {
                scan: Arc::new(move |target, _prog| {
                    let n = scan_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let done = repaired_keys_for_scan.lock().unwrap().clone();
                    let mut issues = Vec::new();
                    if !done.contains("file:lib-a") {
                        issues.push(make_issue(
                            "file:lib-a",
                            HealthGroup::GameFiles,
                            HealthLevel::Error,
                            HealthKind::FileMissing,
                            HealthAction::DownloadMissing,
                            &["libraries/com/example/a/1.0/a-1.0.jar"],
                            Some(4096),
                            true,
                        ));
                    }
                    if !done.contains("file:lib-b") {
                        issues.push(make_issue(
                            "file:lib-b",
                            HealthGroup::GameFiles,
                            HealthLevel::Error,
                            HealthKind::FileMissing,
                            HealthAction::DownloadMissing,
                            &["libraries/com/example/b/1.0/b-1.0.jar"],
                            Some(2048),
                            true,
                        ));
                    }
                    issues.push(make_issue(
                        "dup:foo",
                        HealthGroup::DuplicateMods,
                        HealthLevel::Warning,
                        HealthKind::DuplicateModId,
                        HealthAction::None,
                        &["mods/foo-1.jar", "mods/foo-2.jar"],
                        None,
                        false,
                    ));
                    if n >= 2 {
                        // 复查后新发现的缺失文件：绝不能继承旧选择
                        issues.push(make_issue(
                            "file:new-after-recheck",
                            HealthGroup::GameFiles,
                            HealthLevel::Error,
                            HealthKind::FileMissing,
                            HealthAction::DownloadMissing,
                            &["assets/objects/aa/aa0000"],
                            Some(1024),
                            true,
                        ));
                    }
                    Ok(FakeHealthPlan {
                        target,
                        report: sample_report(issues, false),
                    })
                }),
                preview: Arc::new(default_preview_hook),
                repair: Arc::new(move |_plan, selected, _opts, _prog| {
                    repair_selected_seen.lock().unwrap().push(selected.clone());
                    let mut done = repaired_keys.lock().unwrap();
                    for k in &selected {
                        done.insert(k.clone());
                    }
                    Ok(RepairOutcome {
                        repaired: selected,
                        failed: Vec::new(),
                        skipped: Vec::new(),
                        cancelled: false,
                        residual: None,
                    })
                }),
                fail_runtime_init: false,
            }));
        }

        ui.invoke_open_health();
        assert!(ui.get_show_health());
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "首次自动健康检查超时",
        );
        assert_eq!(scan_calls.load(Ordering::SeqCst), 1);
        assert!(!busy(), "报告就绪后不应占锁");
        assert_eq!(ui.get_health_repairable_count(), 2);
        assert_eq!(ui.get_health_selected_count(), 0, "可修复项默认不得勾选");
        assert!(health_items_vec(&ui).iter().all(|i| !i.selected));

        // 注入不可修复 key 与伪造 key：必须忽略
        ui.invoke_health_toggle("dup:foo".into());
        ui.invoke_health_toggle("nonexistent:key".into());
        assert_eq!(ui.get_health_selected_count(), 0);

        // 单选、全选、清空、再单选
        ui.invoke_health_toggle("file:lib-a".into());
        assert_eq!(ui.get_health_selected_count(), 1);
        ui.invoke_health_select_all(true);
        assert_eq!(ui.get_health_selected_count(), 2);
        ui.invoke_health_select_all(false);
        assert_eq!(ui.get_health_selected_count(), 0);
        ui.invoke_health_toggle("file:lib-a".into());
        assert_eq!(ui.get_health_selected_count(), 1);

        // ===== 3. 确认页返回保留选择并废弃确认快照；确认页不可改选 =====
        ui.invoke_health_preview();
        assert_eq!(ui.get_health_phase().as_str(), "confirm");
        assert!(ui.get_health_can_confirm());
        assert_eq!(
            string_list(ui.get_health_confirm_files()),
            vec!["libraries/com/example/a/1.0/a-1.0.jar".to_string()]
        );
        assert!(
            ui.get_health_confirm_risk().as_str().contains("共享"),
            "涉及共享资源文件时确认页应展示共享风险提示"
        );
        // 确认页直接调用 toggle 必须无效
        ui.invoke_health_toggle("file:lib-b".into());
        assert_eq!(ui.get_health_selected_count(), 1);

        ui.invoke_health_back();
        assert_eq!(ui.get_health_phase().as_str(), "ready");
        assert!(!ui.get_health_can_confirm());
        assert_eq!(ui.get_health_selected_count(), 1, "返回报告页应保留已选集合");
        assert!(HEALTH_STATE.with_borrow(|hs| hs.pending.is_none()));

        // ===== 4. 确认执行定向补全（含双击拒绝） + 真实复查清除已解决项、新项不继承旧选 =====
        ui.invoke_health_preview();
        assert_eq!(ui.get_health_phase().as_str(), "confirm");
        ui.invoke_health_confirm();
        // 立刻双击确认：必须被忙态拒绝，不能重复消费计划
        ui.invoke_health_confirm();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "定向修复及自动复查超时",
        );
        assert!(!busy());
        assert!(!ui.get_install_busy(), "修复结束后必须释放安装槽");
        assert_eq!(
            repair_selected_seen.lock().unwrap().as_slice(),
            &[vec!["file:lib-a".to_string()]],
            "只允许修复严格选定的单个 key，且不可重复提交"
        );
        assert_eq!(scan_calls.load(Ordering::SeqCst), 2, "必须执行真实复查 scan");
        let after_items = health_items_vec(&ui);
        assert!(
            !after_items.iter().any(|i| i.key.as_str() == "file:lib-a"),
            "真实复查后已解决项应消失"
        );
        assert!(
            after_items.iter().any(|i| i.key.as_str() == "file:lib-b" && !i.selected),
            "未修项仍保留且不选中"
        );
        assert!(
            after_items
                .iter()
                .any(|i| i.key.as_str() == "file:new-after-recheck" && !i.selected),
            "复查新发现项绝不能继承旧选择"
        );
        assert_eq!(ui.get_health_selected_count(), 0);
        assert!(ui.get_health_last_result().as_str().contains("已补全 1 个文件"));

        // ===== 5. 扫描取消：等待工作线程真正退出，期间禁止关闭与重复取消 =====
        let (scan_entered_tx, scan_entered_rx) = mpsc::channel::<()>();
        let (scan_release_tx, scan_release_rx) = mpsc::channel::<()>();
        let scan_entered_tx = Mutex::new(Some(scan_entered_tx));
        let scan_release_rx = Mutex::new(scan_release_rx);
        set_hooks(Some(TestHealthHooks {
            scan: Arc::new(move |target, prog| {
                if let Some(tx) = scan_entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = scan_release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                if prog.cancelled() {
                    return Err(HealthError::Cancelled);
                }
                Ok(FakeHealthPlan {
                    target,
                    report: sample_report(Vec::new(), false),
                })
            }),
            preview: Arc::new(default_preview_hook),
            repair: Arc::new(|_, _, _, _| Err(HealthError::Cancelled)),
            fail_runtime_init: false,
        }));

        ui.invoke_health_rescan();
        scan_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("扫描线程未启动");
        assert!(ui.get_health_busy());
        // 真实扫描忙态期间反向互斥断言
        assert_reverse_mutex_blocked(&ui, &root_a, &inst_a_jar, &dummy_pack, "Scanning", true);

        ui.invoke_health_cancel();
        assert!(ui.get_health_cancelling());
        assert!(ui.get_health_busy(), "工作线程未退出前禁止提前解锁");
        // 取消尚未收尾期间必须继续保持反向互斥
        assert_reverse_mutex_blocked(
            &ui,
            &root_a,
            &inst_a_jar,
            &dummy_pack,
            "Cancelling(Scanning)",
            true,
        );
        ui.invoke_health_close();
        assert!(ui.get_show_health(), "取消收尾期间禁止关闭弹窗");
        let _ = scan_release_tx.send(());
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "idle",
            Duration::from_secs(10),
            "取消扫描收尾超时",
        );
        assert!(!busy());
        assert!(!ui.get_health_cancelling());

        // ===== 6. 下载管理页取消共享同一 Progress，取消后不自动复查 =====
        let (rep_entered_tx, rep_entered_rx) = mpsc::channel::<()>();
        let (rep_release_tx, rep_release_rx) = mpsc::channel::<()>();
        let rep_entered_tx = Mutex::new(Some(rep_entered_tx));
        let rep_release_rx = Mutex::new(rep_release_rx);
        let recheck_after_cancel_calls = Arc::new(AtomicUsize::new(0));
        {
            let recheck_after_cancel_calls = Arc::clone(&recheck_after_cancel_calls);
            set_hooks(Some(TestHealthHooks {
                scan: Arc::new(move |target, _prog| {
                    recheck_after_cancel_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(FakeHealthPlan {
                        target,
                        report: sample_report(
                            vec![make_issue(
                                "file:cancel-dl",
                                HealthGroup::GameFiles,
                                HealthLevel::Error,
                                HealthKind::FileMissing,
                                HealthAction::DownloadMissing,
                                &["libraries/cancel.jar"],
                                Some(512),
                                true,
                            )],
                            false,
                        ),
                    })
                }),
                preview: Arc::new(default_preview_hook),
                repair: Arc::new(move |_plan, _sel, _opts, prog| {
                    if let Some(tx) = rep_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = rep_release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    Ok(RepairOutcome {
                        repaired: Vec::new(),
                        failed: Vec::new(),
                        skipped: vec!["file:cancel-dl".into()],
                        cancelled: prog.cancelled(),
                        residual: None,
                    })
                }),
                fail_runtime_init: false,
            }));
        }

        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "准备下载管理取消场景失败",
        );
        let calls_before_repair = recheck_after_cancel_calls.load(Ordering::SeqCst);
        ui.invoke_health_toggle("file:cancel-dl".into());
        ui.invoke_health_preview();
        ui.invoke_health_confirm();
        rep_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("修复线程未进入");
        assert!(ui.get_install_busy(), "修复期间应占用安装槽");
        // 真实修复忙态期间反向互斥断言
        assert_reverse_mutex_blocked(&ui, &root_a, &inst_a_jar, &dummy_pack, "Repairing", false);
        // 通过下载管理页取消按钮取消：共享同一 Progress
        ui.invoke_cancel_install();
        let _ = rep_release_tx.send(());
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "idle",
            Duration::from_secs(10),
            "下载管理取消修复收尾超时",
        );
        assert!(!ui.get_install_busy());
        assert_eq!(
            recheck_after_cancel_calls.load(Ordering::SeqCst),
            calls_before_repair,
            "外部取消修复后不得自动重启复查循环"
        );
        assert!(ui.get_health_last_result().as_str().contains("已取消修复"));

        // ===== 7. 上下文变更与 ABA（A -> B -> A）、下载策略变更使旧确认计划失效 =====
        set_hooks(Some(TestHealthHooks {
            scan: Arc::new(move |target, _prog| {
                Ok(FakeHealthPlan {
                    target,
                    report: sample_report(
                        vec![make_issue(
                            "file:aba",
                            HealthGroup::GameFiles,
                            HealthLevel::Error,
                            HealthKind::FileMissing,
                            HealthAction::DownloadMissing,
                            &["libraries/aba.jar"],
                            Some(1024),
                            false,
                        )],
                        false,
                    ),
                })
            }),
            preview: Arc::new(default_preview_hook),
            repair: Arc::new(|_, _, _, _| {
                panic!("失效或 ABA 计划绝不允许进入 repair_selected");
            }),
            fail_runtime_init: false,
        }));

        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "ABA 场景扫描超时",
        );
        ui.invoke_health_toggle("file:aba".into());
        ui.invoke_health_preview();
        assert_eq!(ui.get_health_phase().as_str(), "confirm");
        // 模拟切实例 A -> B -> A 并调用上下文变更通知
        ui.invoke_select_version("InstB".into());
        on_context_changed(&ui);
        ui.invoke_select_version("InstA".into());
        on_context_changed(&ui);
        assert_eq!(ui.get_health_phase().as_str(), "idle");
        assert!(!ui.get_health_can_confirm());
        ui.invoke_health_confirm();
        assert!(!ui.get_health_busy());

        // 下载源变更使确认计划失效
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "下载策略变更场景扫描超时",
        );
        ui.invoke_health_toggle("file:aba".into());
        ui.invoke_health_preview();
        let mut cfg = settings::Settings::load();
        cfg.mirror = "bmclapi".into();
        cfg.save().unwrap();
        clear_toast(&ui);
        ui.invoke_health_confirm();
        assert!(!ui.get_health_busy());
        assert_eq!(ui.get_health_phase().as_str(), "idle");
        assert!(ui.get_health_error().as_str().contains("下载源或下载策略"));
        cfg.mirror = "official".into();
        cfg.save().unwrap();

        // 切换游戏根、隔离设置与 Java 路径均使旧计划失效
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "切根/隔离/Java 场景扫描超时",
        );
        ui.invoke_health_toggle("file:aba".into());
        ui.invoke_health_preview();
        let mut cfg_java = settings::Settings::load();
        cfg_java.java_path = root.join("fake-java").to_string_lossy().into_owned();
        cfg_java.save().unwrap();
        clear_toast(&ui);
        ui.invoke_health_confirm();
        assert!(!ui.get_health_busy());
        assert_eq!(ui.get_health_phase().as_str(), "idle");
        cfg_java.java_path.clear();
        cfg_java.save().unwrap();

        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "隔离变更场景扫描超时",
        );
        ui.invoke_health_toggle("file:aba".into());
        ui.invoke_health_preview();
        let mut cfg_iso = settings::Settings::load();
        cfg_iso.version_isolation = false;
        cfg_iso.save().unwrap();
        on_context_changed(&ui);
        assert_eq!(ui.get_health_phase().as_str(), "idle");
        assert!(!ui.get_health_can_confirm());
        cfg_iso.version_isolation = true;
        cfg_iso.save().unwrap();

        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "切根变更场景扫描超时",
        );
        ui.invoke_health_toggle("file:aba".into());
        ui.invoke_health_preview();
        paths::set_game_root(&root_b.to_string_lossy());
        on_context_changed(&ui);
        assert_eq!(ui.get_health_phase().as_str(), "idle");
        paths::set_game_root(&root_a.to_string_lossy());

        // ===== 7a. P1-4：实例覆盖配置损坏时通过安全接口报未知并保守禁止定向修复 =====
        let corrupt_cfg_path = root_a
            .join("versions")
            .join("InstA")
            .join("glaze")
            .join("config.json");
        std::fs::create_dir_all(corrupt_cfg_path.parent().unwrap()).unwrap();
        std::fs::write(&corrupt_cfg_path, b"{not-valid-json").unwrap();
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "实例覆盖损坏场景扫描超时",
        );
        assert!(ui.get_health_incomplete(), "实例覆盖损坏时应标记未完整");
        assert!(ui.get_health_unknown_count() >= 1, "实例覆盖损坏应明确报告未知项");
        assert_eq!(
            ui.get_health_repairable_count(),
            0,
            "实例覆盖损坏时必须保守禁止定向修复"
        );
        clear_toast(&ui);
        ui.invoke_health_toggle("file:aba".into());
        assert_eq!(ui.get_health_selected_count(), 0);
        assert!(ui.get_show_toast());
        clear_toast(&ui);
        ui.invoke_health_select_all(true);
        assert_eq!(ui.get_health_selected_count(), 0);
        assert!(ui.get_show_toast());
        clear_toast(&ui);
        ui.invoke_health_preview();
        assert_eq!(ui.get_health_phase().as_str(), "ready");
        assert!(ui.get_show_toast());
        let _ = std::fs::remove_file(&corrupt_cfg_path);

        // 预览后、确认前实例覆盖突然损坏：确认时重核安全接口必须拒绝并废弃旧计划
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "确认前破坏配置场景扫描超时",
        );
        assert_eq!(ui.get_health_repairable_count(), 1);
        ui.invoke_health_toggle("file:aba".into());
        ui.invoke_health_preview();
        assert_eq!(ui.get_health_phase().as_str(), "confirm");
        std::fs::write(&corrupt_cfg_path, b"{corrupted-before-confirm").unwrap();
        clear_toast(&ui);
        ui.invoke_health_confirm();
        assert!(!ui.get_health_busy(), "确认前配置损坏绝不得进入修复执行");
        assert_eq!(ui.get_health_phase().as_str(), "idle");
        assert!(ui.get_health_error().as_str().contains("保守禁止定向修复"));
        let _ = std::fs::remove_file(&corrupt_cfg_path);

        // ===== 7b. 部分成功 + 失败 + 残留目录：真实复查并如实展示 =====
        let partial_recheck_calls = Arc::new(AtomicUsize::new(0));
        {
            let partial_recheck_calls = Arc::clone(&partial_recheck_calls);
            set_hooks(Some(TestHealthHooks {
                scan: Arc::new(move |target, _prog| {
                    let n = partial_recheck_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut issues = Vec::new();
                    if n == 1 {
                        issues.push(make_issue(
                            "file:p-ok",
                            HealthGroup::GameFiles,
                            HealthLevel::Error,
                            HealthKind::FileMissing,
                            HealthAction::DownloadMissing,
                            &["libraries/p-ok.jar"],
                            Some(1024),
                            true,
                        ));
                    }
                    issues.push(make_issue(
                        "file:p-fail",
                        HealthGroup::GameFiles,
                        HealthLevel::Error,
                        HealthKind::FileMissing,
                        HealthAction::DownloadMissing,
                        &["libraries/p-fail.jar"],
                        Some(2048),
                        true,
                    ));
                    Ok(FakeHealthPlan {
                        target,
                        report: sample_report(issues, false),
                    })
                }),
                preview: Arc::new(default_preview_hook),
                repair: Arc::new(|_plan, _sel, _opts, _prog| {
                    Ok(RepairOutcome {
                        repaired: vec!["file:p-ok".into()],
                        failed: vec![("file:p-fail".into(), "SHA1 校验不匹配".into())],
                        skipped: Vec::new(),
                        cancelled: false,
                        residual: Some("Temp/.health-stage-leftover".into()),
                    })
                }),
                fail_runtime_init: false,
            }));
        }
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "部分成功场景初检超时",
        );
        ui.invoke_health_select_all(true);
        ui.invoke_health_preview();
        ui.invoke_health_confirm();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "部分成功场景复查超时",
        );
        assert_eq!(partial_recheck_calls.load(Ordering::SeqCst), 2);
        let lr = ui.get_health_last_result().to_string();
        assert!(lr.contains("已补全 1 个文件"), "{lr}");
        assert!(lr.contains("1 项失败"), "{lr}");
        assert!(lr.contains("复查后仍有 1 项需处理"), "{lr}");
        assert!(lr.contains(".health-stage-leftover"), "{lr}");
        assert_eq!(ui.get_health_selected_count(), 0);

        // ===== 7c. 旧世代迟到扫描结果不得覆盖新报告 =====
        let (old_entered_tx, old_entered_rx) = mpsc::channel::<()>();
        let (old_release_tx, old_release_rx) = mpsc::channel::<()>();
        let old_entered_tx = Mutex::new(Some(old_entered_tx));
        let old_release_rx = Mutex::new(old_release_rx);
        let late_call_idx = Arc::new(AtomicUsize::new(0));
        {
            let late_call_idx = Arc::clone(&late_call_idx);
            set_hooks(Some(TestHealthHooks {
                scan: Arc::new(move |target, _prog| {
                    let n = late_call_idx.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        if let Some(tx) = old_entered_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        let _ = old_release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5));
                        return Ok(FakeHealthPlan {
                            target,
                            report: sample_report(
                                vec![make_issue(
                                    "file:stale-late",
                                    HealthGroup::GameFiles,
                                    HealthLevel::Error,
                                    HealthKind::FileMissing,
                                    HealthAction::DownloadMissing,
                                    &["libraries/stale.jar"],
                                    Some(128),
                                    false,
                                )],
                                false,
                            ),
                        });
                    }
                    Ok(FakeHealthPlan {
                        target,
                        report: sample_report(
                            vec![make_issue(
                                "file:fresh-new",
                                HealthGroup::GameFiles,
                                HealthLevel::Warning,
                                HealthKind::FileUnknown,
                                HealthAction::None,
                                &["libraries/fresh.jar"],
                                None,
                                false,
                            )],
                            false,
                        ),
                    })
                }),
                preview: Arc::new(default_preview_hook),
                repair: Arc::new(|_, _, _, _| Err(HealthError::Cancelled)),
                fail_runtime_init: false,
            }));
        }
        ui.invoke_health_rescan();
        old_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("旧扫描未进入");
        // 上下文变更触发取消并递增世代；释放旧线程后它绝不能把 file:stale-late 回填到 UI
        on_context_changed(&ui);
        let _ = old_release_tx.send(());
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "idle",
            Duration::from_secs(10),
            "旧扫描受上下文变更中止收尾超时",
        );
        assert!(health_items_vec(&ui).is_empty(), "被取消的旧扫描结果不得回填");
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "新世代扫描超时",
        );
        let fresh = health_items_vec(&ui);
        assert!(fresh.iter().any(|i| i.key.as_str() == "file:fresh-new"));
        assert!(!fresh.iter().any(|i| i.key.as_str() == "file:stale-late"));

        // ===== 8. Tokio 运行时初始化失败：守卫释放锁与安装槽 =====
        set_hooks(Some(TestHealthHooks {
            scan: Arc::new(move |target, _prog| {
                Ok(FakeHealthPlan {
                    target,
                    report: sample_report(
                        vec![make_issue(
                            "file:rt-fail",
                            HealthGroup::GameFiles,
                            HealthLevel::Error,
                            HealthKind::FileMissing,
                            HealthAction::DownloadMissing,
                            &["libraries/rt.jar"],
                            Some(256),
                            false,
                        )],
                        false,
                    ),
                })
            }),
            preview: Arc::new(default_preview_hook),
            repair: Arc::new(|_, _, _, _| Ok(RepairOutcome {
                repaired: Vec::new(),
                failed: Vec::new(),
                skipped: Vec::new(),
                cancelled: false,
                residual: None,
            })),
            fail_runtime_init: true,
        }));
        ui.invoke_health_rescan();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "Tokio 失败场景扫描超时",
        );
        ui.invoke_health_toggle("file:rt-fail".into());
        ui.invoke_health_preview();
        ui.invoke_health_confirm();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "error",
            Duration::from_secs(10),
            "Tokio 初始化失败应迅速清理并转 error",
        );
        assert!(!busy());
        assert!(!ui.get_install_busy());
        assert!(ui.get_health_error().as_str().contains("运行时"));

        // ===== 9. 旧任务句柄不得清掉新安装槽（DownloadSlot::finish_if_owner） =====
        let old_prog = net::Progress::new("旧健康修复");
        let (new_prog, _) = DownloadSlot::Install.start(&ui, "OtherInstall", "安装", "准备中");
        assert!(
            !DownloadSlot::Install.finish_if_owner(&ui, &old_prog.cancel),
            "旧任务不得清掉新安装槽"
        );
        assert!(ui.get_install_busy());
        assert!(DownloadSlot::Install.finish_if_owner(&ui, &new_prog.cancel));
        assert!(!ui.get_install_busy());

        // ===== 10. 正向互斥检查（G03/G04/G06/G07/G08/G09/G10/导出/自更新/游戏运行/安装槽/资源槽） =====
        ui.invoke_health_close();
        assert!(!ui.get_show_health());

        // G03 缺件检测/补全中
        let mis_gen = super::super::missing::try_begin_recheck_for_test(&root_a, "InstA");
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("缺失文件"));
        super::super::missing::end_test_op(&root_a, "InstA", mis_gen);

        // G04 del_busy
        ui.set_del_busy(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_del_busy(false);

        // G06 mod_checking
        ui.set_mod_checking(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_mod_checking(false);

        // G07 批量更新 / 撤销 / 恢复（含真实活跃批处理与 UI 标志）
        let inst_a_mods = root_a.join("versions").join("InstA").join("mods");
        for phase in [0u8, 1u8, 2u8] {
            let batch_gen =
                crate::ui::mods::begin_batch_for_test(&root_a, "InstA", &inst_a_mods, phase);
            clear_toast(&ui);
            ui.invoke_open_health();
            assert!(!ui.get_show_health());
            assert!(ui.get_show_toast());
            crate::ui::mods::end_batch_for_test(batch_gen);
        }
        ui.set_mod_batch_busy(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_mod_batch_busy(false);

        // 自更新下载/安装中（需同时置位 update_busy 与 update_status，结束后恢复）
        ui.set_update_busy(true);
        ui.set_update_status("downloading".into());
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_update_busy(false);
        ui.set_update_status(SharedString::default());

        // G08 clone_busy
        ui.set_clone_busy(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_clone_busy(false);

        // G09 saves_busy
        ui.set_saves_busy(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_saves_busy(false);

        // G10 upgrade_busy
        ui.set_upgrade_busy(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_upgrade_busy(false);

        // 导出整合包 exp_busy
        ui.set_exp_busy(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_exp_busy(false);

        // 游戏启动中 / 运行中（保守策略：不按实例名放行）
        ui.set_launching(true);
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_launching(false);

        ui.set_game_running(true);
        ui.set_game_ver("InstB".into());
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        ui.set_game_running(false);
        ui.set_game_ver(SharedString::default());

        // 安装槽 / 资源槽
        let (slot_p, _) = DownloadSlot::Install.start(&ui, "InstB", "安装", "下载");
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        DownloadSlot::Install.finish_if_owner(&ui, &slot_p.cancel);

        let (res_p, _) = DownloadSlot::Resource.start(&ui, "ModX", "资源", "下载");
        clear_toast(&ui);
        ui.invoke_open_health();
        assert!(!ui.get_show_health());
        assert!(ui.get_show_toast());
        DownloadSlot::Resource.finish_if_owner(&ui, &res_p.cancel);

        // ===== 11. 关闭重开无旧报告残影 =====
        set_hooks(Some(TestHealthHooks {
            scan: Arc::new(move |target, _prog| {
                Ok(FakeHealthPlan {
                    target,
                    report: sample_report(Vec::new(), false),
                })
            }),
            preview: Arc::new(default_preview_hook),
            repair: Arc::new(|_, _, _, _| Err(HealthError::Cancelled)),
            fail_runtime_init: false,
        }));
        ui.invoke_open_health();
        wait_until(
            &ui,
            |u| !u.get_health_busy() && u.get_health_phase().as_str() == "ready",
            Duration::from_secs(10),
            "重开后新检查超时",
        );
        assert!(ui.get_health_last_result().is_empty(), "关闭重开不得残留旧修复结果");
        assert!(ui.get_health_error().is_empty(), "关闭重开不得残留旧错误");
        assert_eq!(ui.get_health_error_count(), 0);
        assert_eq!(ui.get_health_selected_count(), 0);
        assert!(health_items_vec(&ui).is_empty());

        ui.invoke_health_close();
        assert!(!ui.get_show_health());

        // ===== 12. 真实核心离线只读扫描端到端接线（清除测试假钩子，直连 backend::scan） =====
        set_hooks(None);
        ui.invoke_open_health();
        assert!(ui.get_show_health());
        wait_until(
            &ui,
            |u| {
                !u.get_health_busy()
                    && matches!(u.get_health_phase().as_str(), "ready" | "error")
            },
            Duration::from_secs(15),
            "真实核心离线扫描超时",
        );
        assert_eq!(
            ui.get_health_phase().as_str(),
            "ready",
            "合成原版实例应可正常完成真实离线只读扫描，error={}",
            ui.get_health_error()
        );
        assert!(!busy());
        assert_eq!(ui.get_health_selected_count(), 0);

        ui.invoke_health_close();
        assert!(!ui.get_show_health());
        drop(_mods_recover_init);
        reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();
        let _ = std::fs::remove_dir_all(&root);
    }
}
