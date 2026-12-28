//! 版本设置页 - 整合包升级（G10）
//!
//! 预览与发布均在后台调用冻结后端接口 `crate::mc::install::upgrade`，
//! 不构造后端计划、不写旧实例或共享游戏根、不占用全局安装/资源下载槽。
//! - 关闭版本隔离（共享目录模式）时明确阻断并解释原因，绝不擅改全局设置；
//! - 预览就绪等待用户确认期间不长期占锁，确认时重核上下文、缺件状态与反向互斥；
//! - 仅在后台发布成功且当前上下文仍一致时刷新并按实例名切换，失败或取消绝不改变旧选择。

use crate::mc::install::upgrade::{self as backend, UpgradeError, UpgradePlan, UpgradePreview};
use crate::prelude::*;
use super::cloning::{format_progress_text, name_eq, path_eq, reverse_conflict_base};

const SHARED_MODE_BLOCKED_MSG: &str = "当前已关闭版本隔离（共享游戏目录模式）。整合包升级需要独立实例目录，避免污染共享 mods、config 与存档；请先在「启动器设置」中开启版本隔离后再升级。";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePhase {
    Preparing,
    Applying,
}

#[derive(Clone)]
struct ActiveUpgradeOp {
    op_gen: u64,
    phase: ActivePhase,
    source: String,
    target: String,
    package: PathBuf,
    prog: net::Progress,
}

impl ActiveUpgradeOp {
    fn busy_text(&self) -> String {
        match self.phase {
            ActivePhase::Preparing => format!(
                "正在分析并暂存「{}」的整合包升级预览，请等待完成或取消后再操作",
                self.source
            ),
            ActivePhase::Applying => format!(
                "正在升级整合包「{}」→「{}」，请等待完成或取消后再操作",
                self.source, self.target
            ),
        }
    }
}

struct PendingUpgrade {
    plan_gen: u64,
    game_root: PathBuf,
    source: String,
    target: String,
    package: PathBuf,
    isolated: bool,
    plan: UpgradePlan,
    keep_old_configs: Vec<String>,
}

struct UpgradeUiState {
    plan_gen: u64,
    pick_gen: u64,
    pending: Option<PendingUpgrade>,
    active_op_gen: Option<u64>,
    poll_timer: Option<slint::Timer>,
    suppress_target_edit: bool,
    suppress_package_edit: bool,
}

impl UpgradeUiState {
    const fn new() -> Self {
        Self {
            plan_gen: 0,
            pick_gen: 0,
            pending: None,
            active_op_gen: None,
            poll_timer: None,
            suppress_target_edit: false,
            suppress_package_edit: false,
        }
    }
}

static ACTIVE_UPGRADE: Mutex<Option<ActiveUpgradeOp>> = Mutex::new(None);
static UPGRADE_OP_GEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static UPGRADE_STATE: RefCell<UpgradeUiState> = const { RefCell::new(UpgradeUiState::new()) };
    static UPGRADE_APP_STATE: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

fn active_upgrade() -> Option<ActiveUpgradeOp> {
    ACTIVE_UPGRADE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn try_begin_active(op: ActiveUpgradeOp) -> Result<(), String> {
    let mut guard = ACTIVE_UPGRADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Err(existing.busy_text());
    }
    *guard = Some(op);
    Ok(())
}

fn clear_active(op_gen: u64) {
    let mut guard = ACTIVE_UPGRADE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = None;
    }
}

/// 当前是否有整合包升级预览或发布工作线程在运行（等待用户确认期间不占锁）。
pub(crate) fn busy() -> bool {
    ACTIVE_UPGRADE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// 若当前正在执行整合包升级后台任务，返回面向用户的中文提示。
pub(crate) fn busy_message_if_busy(u: &AppWindow) -> Option<String> {
    if let Some(op) = active_upgrade() {
        return Some(op.busy_text());
    }
    if u.get_upgrade_busy() {
        return Some("正在升级整合包，请等待完成或取消后再操作".to_string());
    }
    None
}

/// 切根、切版本选择或改变版本隔离设置时，递增代次并丢弃旧预览与待处理选包请求；
/// 若工作线程仍在运行，则保留忙态直至工作线程收尾。
pub(crate) fn on_context_changed(u: &AppWindow) {
    let busy_now = upgrade_is_busy(u);
    let had_pending = UPGRADE_STATE.with_borrow_mut(|us| {
        us.plan_gen = us.plan_gen.wrapping_add(1);
        us.pick_gen = us.pick_gen.wrapping_add(1);
        us.pending.take().is_some()
    });
    if u.get_show_upgrade() {
        let isolated = settings::Settings::load().version_isolation;
        let was_ready = u.get_upgrade_phase().as_str() == "ready";
        u.set_upgrade_isolated(isolated);
        if !busy_now {
            clear_preview_fields(u);
            u.set_upgrade_can_confirm(false);
            u.set_upgrade_phase(SharedString::from("idle"));
            if !isolated {
                u.set_upgrade_error(SharedString::from(SHARED_MODE_BLOCKED_MSG));
            } else if had_pending || was_ready {
                u.set_upgrade_error(SharedString::from(
                    "当前实例、游戏目录或隔离设置已变更，旧预览已失效，请重新预览",
                ));
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    *ACTIVE_UPGRADE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    UPGRADE_STATE.with_borrow_mut(|us| {
        us.plan_gen = 0;
        us.pick_gen = 0;
        us.pending = None;
        us.active_op_gen = None;
        if let Some(t) = us.poll_timer.take() {
            t.stop();
        }
        us.suppress_target_edit = false;
        us.suppress_package_edit = false;
    });
}

fn upgrade_is_busy(u: &AppWindow) -> bool {
    busy() || u.get_upgrade_busy() || UPGRADE_STATE.with_borrow(|us| us.active_op_gen.is_some())
}

fn selected_version(st: &Rc<RefCell<AppState>>) -> Option<String> {
    let s = st.borrow();
    s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
}

fn selected_version_from_tls() -> Option<String> {
    UPGRADE_APP_STATE.with_borrow(|weak| {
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
    UPGRADE_STATE.with_borrow_mut(|us| us.suppress_target_edit = true);
    u.set_upgrade_target(SharedString::from(val));
    UPGRADE_STATE.with_borrow_mut(|us| us.suppress_target_edit = false);
}

fn set_package_silently(u: &AppWindow, val: &str) {
    UPGRADE_STATE.with_borrow_mut(|us| us.suppress_package_edit = true);
    u.set_upgrade_package(SharedString::from(val));
    UPGRADE_STATE.with_borrow_mut(|us| us.suppress_package_edit = false);
}

fn stop_poll_timer() {
    UPGRADE_STATE.with_borrow_mut(|us| {
        if let Some(t) = us.poll_timer.take() {
            t.stop();
        }
    });
}

fn clear_preview_fields(u: &AppWindow) {
    u.set_upgrade_new_pack(SharedString::default());
    u.set_upgrade_new_version(SharedString::default());
    u.set_upgrade_origin(SharedString::default());
    u.set_upgrade_mc(SharedString::default());
    u.set_upgrade_loader(SharedString::default());
    u.set_upgrade_required_size(SharedString::default());
    u.set_upgrade_worlds(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_upgrade_config_conflicts(ModelRc::new(VecModel::from(Vec::<UpgradeConfigItem>::new())));
    u.set_upgrade_old_only_configs(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_upgrade_changes(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_upgrade_missing(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_upgrade_warnings(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_upgrade_can_confirm(false);
    u.set_upgrade_status(SharedString::default());
    u.set_upgrade_progress(0.0);
    u.set_upgrade_indeterminate(true);
    u.set_upgrade_progress_text(SharedString::default());
}

fn reset_upgrade_dialog_ui(u: &AppWindow) {
    clear_preview_fields(u);
    u.set_upgrade_source(SharedString::default());
    set_target_silently(u, "");
    set_package_silently(u, "");
    u.set_upgrade_old_pack(SharedString::default());
    u.set_upgrade_old_version(SharedString::default());
    u.set_upgrade_old_origin(SharedString::default());
    u.set_upgrade_old_mc(SharedString::default());
    u.set_upgrade_old_loader(SharedString::default());
    u.set_upgrade_phase(SharedString::default());
    u.set_upgrade_busy(false);
    u.set_upgrade_cancelling(false);
    u.set_upgrade_error(SharedString::default());
}

fn describe_source_origin(manifest: Option<&mc::manifest::InstallManifest>) -> String {
    match manifest {
        None => "未知（无安装清单）".to_string(),
        Some(m) => match m.source.trim() {
            "modpack" => "整合包（未知来源）".to_string(),
            "vanilla" => "原版实例".to_string(),
            "loader" => "加载器实例".to_string(),
            "" | "unknown" => "未知".to_string(),
            other => other.to_string(),
        },
    }
}

fn fill_source_summary(u: &AppWindow, st: &Rc<RefCell<AppState>>, source: &str) {
    let manifest = mc::manifest::load(source);
    let raw = {
        let s = st.borrow();
        s.versions
            .iter()
            .find(|v| v.name == source)
            .map(|v| (v.mc.clone(), v.loader_kind.clone(), v.loader_ver.clone()))
    };
    let old_pack = manifest
        .as_ref()
        .map(|m| m.pack_name.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未知".to_string());
    let old_ver = manifest
        .as_ref()
        .map(|m| m.pack_version.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未知".to_string());
    let origin = describe_source_origin(manifest.as_ref());
    let mc_ver = manifest
        .as_ref()
        .map(|m| m.mc_version.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| raw.as_ref().map(|(mc, _, _)| mc.clone()))
        .unwrap_or_default();
    let loader_text = manifest
        .as_ref()
        .and_then(|m| m.loader.as_ref())
        .map(|l| {
            let label = loader_label(&l.kind);
            if l.version.trim().is_empty() {
                label.to_string()
            } else {
                format!("{label} {}", l.version.trim())
            }
        })
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            raw.as_ref().and_then(|(_, k, v)| {
                let label = loader_label(k);
                if label.is_empty() {
                    None
                } else if v.trim().is_empty() {
                    Some(label.to_string())
                } else {
                    Some(format!("{label} {}", v.trim()))
                }
            })
        })
        .unwrap_or_else(|| "原版".to_string());

    u.set_upgrade_old_pack(SharedString::from(old_pack));
    u.set_upgrade_old_version(SharedString::from(old_ver));
    u.set_upgrade_old_origin(SharedString::from(origin));
    u.set_upgrade_old_mc(SharedString::from(mc_ver));
    u.set_upgrade_old_loader(SharedString::from(loader_text));
}

fn sanitize_keep_old_configs(conflicts: &[String], keep_old: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for path in conflicts {
        if keep_old.iter().any(|k| k == path) && !out.iter().any(|k| k == path) {
            out.push(path.clone());
        }
    }
    out
}

fn build_config_items(conflicts: &[String], keep_old: &[String]) -> Vec<UpgradeConfigItem> {
    conflicts
        .iter()
        .map(|path| UpgradeConfigItem {
            path: SharedString::from(path.as_str()),
            keep_old: keep_old.iter().any(|k| k == path),
        })
        .collect()
}

fn to_shared_vec(items: &[String]) -> ModelRc<SharedString> {
    let vec: Vec<SharedString> = items
        .iter()
        .map(|s| SharedString::from(s.as_str()))
        .collect();
    ModelRc::new(VecModel::from(vec))
}

fn validate_upgrade_inputs(source: &str, target: &str, package_raw: &str) -> Result<PathBuf, String> {
    if target.trim().is_empty() {
        return Err("请输入独立新实例名称".to_string());
    }
    if target != target.trim() {
        return Err("新实例名称不能以空格开头或结尾".to_string());
    }
    mc::install::validate_name(target)?;
    if name_eq(target, source) {
        return Err("新实例名称不能与原实例相同，升级会创建独立新实例并保留原实例".to_string());
    }
    let pkg_trimmed = package_raw.trim();
    if pkg_trimmed.is_empty() {
        return Err("请先选择本地整合包文件（.mrpack / .zip）".to_string());
    }
    Ok(PathBuf::from(pkg_trimmed))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiscardReason {
    Cancelled,
    StaleContext,
}

fn handle_discarded_preview_result(
    u: &AppWindow,
    reason: DiscardReason,
    source: &str,
    target: &str,
    res: Result<UpgradePlan, UpgradeError>,
    cur_isolated: bool,
) {
    let reason_label = match reason {
        DiscardReason::Cancelled => "已取消",
        DiscardReason::StaleContext => "上下文已变更",
    };
    let (err_msg, is_failed) = match &res {
        Ok(_) | Err(UpgradeError::Cancelled) => (None, false),
        Err(UpgradeError::Changed(msg)) => {
            log_warn!("整合包升级预览（{reason_label}，{source} -> {target}）中止：{msg}");
            push_log(
                u,
                &format!("[Glaze] 整合包升级预览（{reason_label}，{source} -> {target}）中止：{msg}"),
            );
            (Some(msg.clone()), false)
        }
        Err(UpgradeError::Failed(msg)) => {
            log_error!("整合包升级预览（{reason_label}，{source} -> {target}）失败：{msg}");
            push_log(
                u,
                &format!("[Glaze] 整合包升级预览（{reason_label}，{source} -> {target}）失败：{msg}"),
            );
            (Some(msg.clone()), true)
        }
    };
    drop(res);

    if reason == DiscardReason::Cancelled {
        UPGRADE_STATE.with_borrow_mut(|us| {
            us.plan_gen = us.plan_gen.wrapping_add(1);
            us.pending = None;
        });
    }

    let in_preparing_dialog =
        u.get_show_upgrade() && u.get_upgrade_phase().as_str() == "preparing";
    if in_preparing_dialog {
        clear_preview_fields(u);
        u.set_upgrade_isolated(cur_isolated);
        u.set_upgrade_phase(SharedString::from("idle"));
        match (reason, err_msg.as_deref()) {
            (DiscardReason::Cancelled, Some(msg)) => {
                let err_text = if cur_isolated {
                    format!("已取消整合包升级预览，但后台返回错误：{msg}")
                } else {
                    format!("{SHARED_MODE_BLOCKED_MSG}\n已取消整合包升级预览，但后台返回错误：{msg}")
                };
                u.set_upgrade_error(SharedString::from(err_text));
                u.set_upgrade_status(SharedString::from(
                    "已取消整合包升级预览（请查看下方错误详情）",
                ));
                toast(u, "已取消预览，但后台出现错误，请查看详情");
            }
            (DiscardReason::Cancelled, None) => {
                u.set_upgrade_error(if cur_isolated {
                    SharedString::default()
                } else {
                    SharedString::from(SHARED_MODE_BLOCKED_MSG)
                });
                u.set_upgrade_status(SharedString::from("已取消整合包升级预览"));
                toast(u, "已取消整合包升级预览");
            }
            (DiscardReason::StaleContext, Some(msg)) => {
                let base = if !cur_isolated {
                    SHARED_MODE_BLOCKED_MSG
                } else {
                    "原实例、目标名称、整合包、游戏目录或隔离设置已变更，旧预览已废弃，请重新预览"
                };
                u.set_upgrade_error(SharedString::from(format!("{base}\n后台返回错误：{msg}")));
            }
            (DiscardReason::StaleContext, None) => {
                u.set_upgrade_error(SharedString::from(if !cur_isolated {
                    SHARED_MODE_BLOCKED_MSG
                } else {
                    "原实例、目标名称、整合包、游戏目录或隔离设置已变更，旧预览已废弃，请重新预览"
                }));
            }
        }
    } else {
        match (reason, err_msg.as_deref(), is_failed) {
            (DiscardReason::Cancelled, Some(msg), _) => {
                show_error_brief(u, format!("取消整合包升级预览时后台报错：{msg}"));
            }
            (DiscardReason::Cancelled, None, _) => {
                toast(u, "已取消整合包升级预览");
            }
            (DiscardReason::StaleContext, Some(msg), true) => {
                show_error_brief(u, format!("旧整合包升级预览失败：{msg}"));
            }
            (DiscardReason::StaleContext, _, _) => {}
        }
    }
}

fn fill_preview_ui(u: &AppWindow, preview: &UpgradePreview, keep_old: &[String]) {
    if !preview.old_pack.trim().is_empty() {
        u.set_upgrade_old_pack(SharedString::from(preview.old_pack.as_str()));
    } else if u.get_upgrade_old_pack().is_empty() {
        u.set_upgrade_old_pack(SharedString::from("未知"));
    }
    if !preview.old_version.trim().is_empty() {
        u.set_upgrade_old_version(SharedString::from(preview.old_version.as_str()));
    } else if u.get_upgrade_old_version().is_empty() {
        u.set_upgrade_old_version(SharedString::from("未知"));
    }
    u.set_upgrade_new_pack(SharedString::from(if preview.new_pack.trim().is_empty() {
        "未知"
    } else {
        preview.new_pack.as_str()
    }));
    u.set_upgrade_new_version(SharedString::from(if preview.new_version.trim().is_empty() {
        "未知"
    } else {
        preview.new_version.as_str()
    }));
    u.set_upgrade_origin(SharedString::from(if preview.origin.trim().is_empty() {
        "未知"
    } else {
        preview.origin.as_str()
    }));
    u.set_upgrade_mc(SharedString::from(preview.mc.as_str()));
    u.set_upgrade_loader(SharedString::from(preview.loader.as_str()));
    u.set_upgrade_required_size(SharedString::from(human_size(preview.required_bytes)));
    u.set_upgrade_worlds(to_shared_vec(&preview.worlds));
    u.set_upgrade_config_conflicts(ModelRc::new(VecModel::from(build_config_items(
        &preview.config_conflicts,
        keep_old,
    ))));
    u.set_upgrade_old_only_configs(to_shared_vec(&preview.old_only_configs));
    u.set_upgrade_changes(to_shared_vec(&preview.changes));
    u.set_upgrade_missing(to_shared_vec(&preview.missing));
    u.set_upgrade_warnings(to_shared_vec(&preview.warnings));
    let can_confirm = preview.missing.is_empty();
    u.set_upgrade_can_confirm(can_confirm);
    u.set_upgrade_progress(0.0);
    u.set_upgrade_indeterminate(true);
    u.set_upgrade_progress_text(SharedString::default());
    if can_confirm {
        u.set_upgrade_error(SharedString::default());
        u.set_upgrade_status(SharedString::from(format!(
            "预览就绪：将保留「{}」，新建独立实例「{}」并自动切换。",
            preview.source, preview.target
        )));
    } else {
        u.set_upgrade_error(SharedString::from(format!(
            "检测到 {} 个缺失文件，当前禁止确认升级；请解决缺件后重新预览",
            preview.missing.len()
        )));
        u.set_upgrade_status(SharedString::from("存在缺失文件，当前不可提交升级。"));
    }
}

fn apply_progress_snapshot(u: &AppWindow, prog: &net::Progress, speed: u64) {
    let cancelling = prog.cancelled();
    let snap = prog.snapshot(speed);
    u.set_upgrade_indeterminate(cancelling || snap.percent.is_none());
    u.set_upgrade_progress(
        snap.percent
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0),
    );
    let mut text = format_progress_text(&snap, cancelling);
    if !cancelling && speed > 0 {
        text.push_str(&format!(" · {}", human_speed(speed)));
    }
    u.set_upgrade_progress_text(SharedString::from(text));
}

fn start_poll_timer(u: &AppWindow, op_gen: u64, prog: net::Progress) {
    stop_poll_timer();
    apply_progress_snapshot(u, &prog, 0);
    let weak = u.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(50),
        move || {
            let still_active = active_upgrade().is_some_and(|op| op.op_gen == op_gen);
            if !still_active {
                stop_poll_timer();
                return;
            }
            if let Some(u) = weak.upgrade() {
                apply_progress_snapshot(&u, &prog, 0);
            } else {
                stop_poll_timer();
            }
        },
    );
    UPGRADE_STATE.with_borrow_mut(|us| {
        us.poll_timer = Some(timer);
    });
}

fn make_upgrade_emitter(
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    prog: net::Progress,
) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        if event != "install-progress" {
            return;
        }
        let label = v
            .get("label")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let speed = v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0);
        let weak = weak.clone();
        let prog = prog.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if !active_upgrade().is_some_and(|op| op.op_gen == op_gen) {
                return;
            }
            let Some(u) = weak.upgrade() else { return };
            if prog.cancelled() {
                return;
            }
            if !label.is_empty() {
                u.set_upgrade_status(SharedString::from(label.as_str()));
            }
            apply_progress_snapshot(&u, &prog, speed);
        });
    })
}

/// 反向冲突检查：复用 G08 `reverse_conflict_base` 与 G08/G09 现有忙碌检查。
fn reverse_conflict(
    u: &AppWindow,
    game_root: &Path,
    source: &str,
    target: Option<&str>,
    isolated: bool,
) -> Option<String> {
    super::cloning::busy_message_if_busy(u)
        .or_else(|| super::saves::busy_message_if_busy(u))
        .or_else(|| super::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
        .or_else(|| reverse_conflict_base(u, game_root, source, target, isolated, "升级整合包"))
}

struct UpgradeWorkerGuard {
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    disarmed: bool,
}

impl UpgradeWorkerGuard {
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

impl Drop for UpgradeWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        clear_active(self.op_gen);
        let weak = self.weak.clone();
        let op_gen = self.op_gen;
        let _ = slint::invoke_from_event_loop(move || {
            UPGRADE_STATE.with_borrow_mut(|us| {
                if us.active_op_gen == Some(op_gen) {
                    us.active_op_gen = None;
                    if let Some(t) = us.poll_timer.take() {
                        t.stop();
                    }
                }
            });
            let Some(u) = weak.upgrade() else { return };
            if !busy() {
                u.set_upgrade_busy(false);
                u.set_upgrade_cancelling(false);
                if matches!(u.get_upgrade_phase().as_str(), "preparing" | "applying") {
                    clear_preview_fields(&u);
                    u.set_upgrade_phase(SharedString::from("idle"));
                }
            }
        });
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    UPGRADE_APP_STATE.set(Some(Rc::downgrade(&state)));

    // 1. 打开升级整合包弹窗
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_upgrade(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = super::health::busy_message_if_busy(&u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u)) {
                toast(&u, &msg);
                return;
            }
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
            if let Some(msg) = isolated
                .then(|| reverse_conflict(&u, &game_root, &source, None, isolated))
                .flatten()
            {
                toast(&u, &msg);
                return;
            }

            UPGRADE_STATE.with_borrow_mut(|us| {
                us.plan_gen = us.plan_gen.wrapping_add(1);
                us.pick_gen = us.pick_gen.wrapping_add(1);
                us.pending = None;
                if let Some(t) = us.poll_timer.take() {
                    t.stop();
                }
            });
            reset_upgrade_dialog_ui(&u);
            u.set_upgrade_source(SharedString::from(source.as_str()));
            u.set_upgrade_isolated(isolated);
            fill_source_summary(&u, &st, &source);
            u.set_upgrade_phase(SharedString::from("idle"));
            if !isolated {
                u.set_upgrade_error(SharedString::from(SHARED_MODE_BLOCKED_MSG));
                toast(&u, "共享模式下暂不支持升级整合包，请先开启版本隔离");
            }
            u.set_show_upgrade(true);
        });
    }

    // 2. 选择本地新版整合包（复用 ui::pack 文件选择并固定请求代次防迟到回调）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_upgrade_pick_package(move || {
            let Some(u) = u.upgrade() else { return };
            if upgrade_is_busy(&u) || !u.get_show_upgrade() {
                return;
            }
            let isolated = settings::Settings::load().version_isolation;
            if !isolated {
                u.set_upgrade_isolated(false);
                u.set_upgrade_error(SharedString::from(SHARED_MODE_BLOCKED_MSG));
                toast(&u, "共享模式下暂不支持升级整合包，请先开启版本隔离");
                return;
            }
            let Some(source) = selected_version(&st) else {
                u.set_upgrade_error(SharedString::from("当前未选中原实例，请先选择版本"));
                return;
            };
            if u.get_upgrade_source().as_str() != source.as_str() {
                u.set_upgrade_error(SharedString::from(
                    "当前选中的版本已变更，请关闭弹窗后重新打开",
                ));
                return;
            }
            let game_root = paths::game_dir();
            let pick_gen = UPGRADE_STATE.with_borrow_mut(|us| {
                us.pick_gen = us.pick_gen.wrapping_add(1);
                us.pick_gen
            });
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let Some(path) = crate::ui::pack::pick_pack_file("选择新版整合包") else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    let cur_isolated = settings::Settings::load().version_isolation;
                    let valid = UPGRADE_STATE.with_borrow(|us| us.pick_gen == pick_gen)
                        && !upgrade_is_busy(&u)
                        && u.get_show_upgrade()
                        && cur_isolated == isolated
                        && path_eq(&paths::game_dir(), &game_root)
                        && selected_version_from_tls().as_deref() == Some(source.as_str())
                        && u.get_upgrade_source().as_str() == source.as_str();
                    if !valid {
                        return;
                    }
                    let text = path.to_string_lossy().to_string();
                    set_package_silently(&u, &text);
                    let had_pending = UPGRADE_STATE.with_borrow_mut(|us| {
                        let had = us.pending.take().is_some();
                        if had {
                            us.plan_gen = us.plan_gen.wrapping_add(1);
                        }
                        had
                    });
                    if had_pending || u.get_upgrade_phase().as_str() == "ready" {
                        clear_preview_fields(&u);
                        u.set_upgrade_phase(SharedString::from("idle"));
                    }
                    u.set_upgrade_error(SharedString::default());
                });
            });
        });
    }

    // 3. 目标新实例名变化：立即废弃旧预览；忙态禁止改名
    {
        let u = ui.as_weak();
        ui.on_upgrade_target_edited(move |val| {
            let Some(u) = u.upgrade() else { return };
            if UPGRADE_STATE.with_borrow(|us| us.suppress_target_edit) {
                return;
            }
            if upgrade_is_busy(&u) {
                if let Some(op) = active_upgrade()
                    .filter(|op| u.get_upgrade_target().as_str() != op.target.as_str())
                {
                    set_target_silently(&u, &op.target);
                }
                return;
            }
            if u.get_upgrade_target() != val {
                set_target_silently(&u, val.as_str());
            }
            let invalidated = UPGRADE_STATE.with_borrow_mut(|us| {
                let had = us.pending.take().is_some();
                if had {
                    us.plan_gen = us.plan_gen.wrapping_add(1);
                }
                had
            });
            let isolated = settings::Settings::load().version_isolation;
            if invalidated || u.get_upgrade_phase().as_str() == "ready" {
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                u.set_upgrade_error(if isolated {
                    SharedString::default()
                } else {
                    SharedString::from(SHARED_MODE_BLOCKED_MSG)
                });
            } else if isolated && !u.get_upgrade_error().is_empty() {
                u.set_upgrade_error(SharedString::default());
            }
        });
    }

    // 4. 安装包路径变化：立即废弃旧预览；忙态禁止修改
    {
        let u = ui.as_weak();
        ui.on_upgrade_package_edited(move |val| {
            let Some(u) = u.upgrade() else { return };
            if UPGRADE_STATE.with_borrow(|us| us.suppress_package_edit) {
                return;
            }
            if upgrade_is_busy(&u) {
                if let Some(op) = active_upgrade().filter(|op| {
                    u.get_upgrade_package().as_str() != op.package.to_string_lossy().as_ref()
                }) {
                    set_package_silently(&u, &op.package.to_string_lossy());
                }
                return;
            }
            if u.get_upgrade_package() != val {
                set_package_silently(&u, val.as_str());
            }
            let invalidated = UPGRADE_STATE.with_borrow_mut(|us| {
                us.pick_gen = us.pick_gen.wrapping_add(1);
                let had = us.pending.take().is_some();
                if had {
                    us.plan_gen = us.plan_gen.wrapping_add(1);
                }
                had
            });
            let isolated = settings::Settings::load().version_isolation;
            if invalidated || u.get_upgrade_phase().as_str() == "ready" {
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                u.set_upgrade_error(if isolated {
                    SharedString::default()
                } else {
                    SharedString::from(SHARED_MODE_BLOCKED_MSG)
                });
            } else if isolated && !u.get_upgrade_error().is_empty() {
                u.set_upgrade_error(SharedString::default());
            }
        });
    }

    // 5. 后台独立暂存导入与差异预览（不占全局安装槽）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_upgrade_preview(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            if !u.get_show_upgrade() {
                return;
            }
            let isolated = settings::Settings::load().version_isolation;
            if !isolated {
                u.set_upgrade_isolated(false);
                u.set_upgrade_error(SharedString::from(SHARED_MODE_BLOCKED_MSG));
                toast(&u, "共享模式下暂不支持升级整合包，请先开启版本隔离");
                return;
            }
            let Some(source) = selected_version(&st) else {
                u.set_upgrade_error(SharedString::from("当前未选中原实例，请先选择版本"));
                return;
            };
            if u.get_upgrade_source().as_str() != source.as_str() {
                u.set_upgrade_error(SharedString::from(
                    "当前选中的版本已变更，请关闭弹窗后重新打开",
                ));
                return;
            }
            let target = u.get_upgrade_target().to_string();
            let package_raw = u.get_upgrade_package().to_string();
            let package = match validate_upgrade_inputs(&source, &target, &package_raw) {
                Ok(p) => p,
                Err(msg) => {
                    u.set_upgrade_error(SharedString::from(msg));
                    return;
                }
            };
            let game_root = paths::game_dir();
            if let Some(msg) = reverse_conflict(&u, &game_root, &source, Some(&target), isolated) {
                u.set_upgrade_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }

            let op_gen = UPGRADE_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let prog = net::Progress::new("正在暂存并分析新版整合包…");
            let active = ActiveUpgradeOp {
                op_gen,
                phase: ActivePhase::Preparing,
                source: source.clone(),
                target: target.clone(),
                package: package.clone(),
                prog: prog.clone(),
            };
            if let Err(msg) = try_begin_active(active) {
                toast(&u, &msg);
                return;
            }

            let plan_gen = UPGRADE_STATE.with_borrow_mut(|us| {
                us.plan_gen = us.plan_gen.wrapping_add(1);
                us.pick_gen = us.pick_gen.wrapping_add(1);
                us.pending = None;
                us.active_op_gen = Some(op_gen);
                us.plan_gen
            });

            clear_preview_fields(&u);
            u.set_upgrade_isolated(isolated);
            u.set_upgrade_busy(true);
            u.set_upgrade_cancelling(false);
            u.set_upgrade_phase(SharedString::from("preparing"));
            u.set_upgrade_error(SharedString::default());
            u.set_upgrade_status(SharedString::from(format!(
                "正在独立暂存并比对「{source}」→「{target}」的差异…"
            )));
            start_poll_timer(&u, op_gen, prog.clone());

            let weak = u.as_weak();
            let emitter = make_upgrade_emitter(weak.clone(), op_gen, prog.clone());
            let game_root_bg = game_root.clone();
            let source_bg = source.clone();
            let target_bg = target.clone();
            let package_bg = package.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = UpgradeWorkerGuard::new(weak.clone(), op_gen);
                let cfg = settings::Settings::load();
                let res = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(backend::prepare_upgrade(
                        &emitter,
                        &cfg,
                        &game_root_bg,
                        &source_bg,
                        &target_bg,
                        &package_bg,
                        &prog,
                    )),
                    Err(e) => Err(UpgradeError::Failed(format!("无法创建运行时：{e}"))),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    clear_active(op_gen);
                    stop_poll_timer();
                    UPGRADE_STATE.with_borrow_mut(|us| {
                        if us.active_op_gen == Some(op_gen) {
                            us.active_op_gen = None;
                        }
                    });
                    let Some(u) = weak.upgrade() else { return };
                    let was_cancelled = prog.cancelled() || u.get_upgrade_cancelling();
                    u.set_upgrade_busy(false);
                    u.set_upgrade_cancelling(false);

                    let cur_isolated = settings::Settings::load().version_isolation;
                    let cur_pkg = PathBuf::from(u.get_upgrade_package().as_str().trim());
                    let same_context = UPGRADE_STATE.with_borrow(|us| us.plan_gen == plan_gen)
                        && u.get_show_upgrade()
                        && cur_isolated == isolated
                        && cur_isolated
                        && path_eq(&paths::game_dir(), &game_root_bg)
                        && selected_version_from_tls().as_deref() == Some(source_bg.as_str())
                        && u.get_upgrade_source().as_str() == source_bg.as_str()
                        && u.get_upgrade_target().as_str() == target_bg.as_str()
                        && path_eq(&cur_pkg, &package_bg);

                    if was_cancelled {
                        handle_discarded_preview_result(
                            &u,
                            DiscardReason::Cancelled,
                            &source_bg,
                            &target_bg,
                            res,
                            cur_isolated,
                        );
                        return;
                    }

                    if !same_context {
                        handle_discarded_preview_result(
                            &u,
                            DiscardReason::StaleContext,
                            &source_bg,
                            &target_bg,
                            res,
                            cur_isolated,
                        );
                        return;
                    }

                    match res {
                        Ok(plan) => {
                            if plan.preview().source != source_bg
                                || plan.preview().target != target_bg
                            {
                                drop(plan);
                                clear_preview_fields(&u);
                                u.set_upgrade_phase(SharedString::from("idle"));
                                u.set_upgrade_error(SharedString::from(
                                    "预览返回的实例名称与指定名称不一致，已拒绝静默换名，请重试",
                                ));
                                return;
                            }
                            let keep_old = Vec::new();
                            fill_preview_ui(&u, plan.preview(), &keep_old);
                            u.set_upgrade_phase(SharedString::from("ready"));
                            UPGRADE_STATE.with_borrow_mut(|us| {
                                if us.plan_gen == plan_gen {
                                    us.pending = Some(PendingUpgrade {
                                        plan_gen,
                                        game_root: game_root_bg,
                                        source: source_bg,
                                        target: target_bg,
                                        package: package_bg,
                                        isolated,
                                        plan,
                                        keep_old_configs: keep_old,
                                    });
                                }
                            });
                        }
                        Err(UpgradeError::Cancelled) => {
                            clear_preview_fields(&u);
                            u.set_upgrade_phase(SharedString::from("idle"));
                            u.set_upgrade_error(SharedString::default());
                            u.set_upgrade_status(SharedString::from("已取消整合包升级预览"));
                            toast(&u, "已取消整合包升级预览");
                        }
                        Err(UpgradeError::Changed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_upgrade_phase(SharedString::from("idle"));
                            u.set_upgrade_error(SharedString::from(format!(
                                "实例内容或环境已变化（{msg}），请重新预览"
                            )));
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] 整合包升级预览中止（源变更 {source_bg} -> {target_bg}）：{msg}"
                                ),
                            );
                        }
                        Err(UpgradeError::Failed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_upgrade_phase(SharedString::from("idle"));
                            u.set_upgrade_error(SharedString::from(msg.as_str()));
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] 整合包升级预览失败（{source_bg} -> {target_bg}）：{msg}"
                                ),
                            );
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                clear_active(op_gen);
                stop_poll_timer();
                UPGRADE_STATE.with_borrow_mut(|us| {
                    if us.active_op_gen == Some(op_gen) {
                        us.active_op_gen = None;
                    }
                });
                u.set_upgrade_busy(false);
                u.set_upgrade_cancelling(false);
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                let msg = format!("无法启动整合包升级预览：{e}");
                u.set_upgrade_error(SharedString::from(msg.as_str()));
                push_log(&u, &format!("[Glaze] {msg}"));
            }
        });
    }

    // 6. 逐项切换配置冲突策略（仅允许预览列出的精确冲突相对路径，默认采用新版）
    {
        let u = ui.as_weak();
        ui.on_upgrade_toggle_config(move |path| {
            let Some(u) = u.upgrade() else { return };
            if upgrade_is_busy(&u) || u.get_upgrade_phase().as_str() != "ready" {
                return;
            }
            let path_str = path.to_string();
            let updated = UPGRADE_STATE.with_borrow_mut(|us| {
                let pending = us.pending.as_mut()?;
                let conflicts = &pending.plan.preview().config_conflicts;
                if !conflicts.iter().any(|c| c == &path_str) {
                    return None;
                }
                if let Some(pos) = pending.keep_old_configs.iter().position(|k| k == &path_str) {
                    pending.keep_old_configs.remove(pos);
                } else {
                    pending.keep_old_configs.push(path_str);
                }
                pending.keep_old_configs =
                    sanitize_keep_old_configs(conflicts, &pending.keep_old_configs);
                Some(build_config_items(conflicts, &pending.keep_old_configs))
            });
            if let Some(items) = updated {
                u.set_upgrade_config_conflicts(ModelRc::new(VecModel::from(items)));
            }
        });
    }

    // 7. 确认升级并切换：重验上下文、缺件、隔离与反向互斥，后台无覆盖发布，成功后按名称切换
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_upgrade_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            if !u.get_show_upgrade() || u.get_upgrade_phase().as_str() != "ready" {
                toast(&u, "请先生成整合包升级预览");
                return;
            }
            // 有缺件时保留预览可见，禁止提交且不吞掉预览
            let missing_count = UPGRADE_STATE.with_borrow(|us| {
                us.pending
                    .as_ref()
                    .map(|p| p.plan.preview().missing.len())
                    .unwrap_or(0)
            });
            if missing_count > 0 {
                let msg = format!("预览存在 {missing_count} 个缺失文件，禁止确认升级");
                u.set_upgrade_can_confirm(false);
                u.set_upgrade_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }

            let (current_plan_gen, pending) =
                UPGRADE_STATE.with_borrow_mut(|us| (us.plan_gen, us.pending.take()));
            let Some(pending) = pending else {
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                toast(&u, "升级预览已失效，请重新预览");
                return;
            };

            let cur_root = paths::game_dir();
            let cur_sel = selected_version(&st);
            let cur_target = u.get_upgrade_target().to_string();
            let cur_pkg = PathBuf::from(u.get_upgrade_package().as_str().trim());
            let cur_isolated = settings::Settings::load().version_isolation;

            if !cur_isolated {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_upgrade_isolated(false);
                u.set_upgrade_phase(SharedString::from("idle"));
                u.set_upgrade_error(SharedString::from(SHARED_MODE_BLOCKED_MSG));
                toast(&u, "共享模式下暂不支持升级整合包，请先开启版本隔离");
                return;
            }

            let context_ok = pending.plan_gen == current_plan_gen
                && path_eq(&pending.game_root, &cur_root)
                && cur_sel.as_deref() == Some(pending.source.as_str())
                && u.get_upgrade_source().as_str() == pending.source.as_str()
                && cur_target.as_str() == pending.target.as_str()
                && path_eq(&cur_pkg, &pending.package)
                && cur_isolated == pending.isolated
                && pending.plan.preview().source == pending.source
                && pending.plan.preview().target == pending.target;

            if !context_ok {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_upgrade_isolated(cur_isolated);
                u.set_upgrade_phase(SharedString::from("idle"));
                u.set_upgrade_error(SharedString::from(
                    "原实例、目标名称、整合包、游戏目录或隔离设置已变更，旧预览已失效，请重新预览",
                ));
                toast(&u, "预览上下文已变更，请重新预览");
                return;
            }

            let source = pending.source;
            let target = pending.target;
            let package = pending.package;
            let isolated = pending.isolated;

            if let Some(msg) = reverse_conflict(&u, &cur_root, &source, Some(&target), isolated) {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                u.set_upgrade_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }

            let keep_old = sanitize_keep_old_configs(
                &pending.plan.preview().config_conflicts,
                &pending.keep_old_configs,
            );
            let op_gen = UPGRADE_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let prog = net::Progress::new("正在发布独立新实例…");
            let active = ActiveUpgradeOp {
                op_gen,
                phase: ActivePhase::Applying,
                source: source.clone(),
                target: target.clone(),
                package,
                prog: prog.clone(),
            };
            if let Err(msg) = try_begin_active(active) {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                toast(&u, &msg);
                return;
            }

            let apply_gen = UPGRADE_STATE.with_borrow_mut(|us| {
                us.plan_gen = us.plan_gen.wrapping_add(1);
                us.pick_gen = us.pick_gen.wrapping_add(1);
                us.active_op_gen = Some(op_gen);
                us.plan_gen
            });

            u.set_upgrade_busy(true);
            u.set_upgrade_cancelling(false);
            u.set_upgrade_can_confirm(false);
            u.set_upgrade_phase(SharedString::from("applying"));
            u.set_upgrade_error(SharedString::default());
            u.set_upgrade_status(SharedString::from(format!(
                "正在发布「{target}」（原实例「{source}」保持只读并保留），请勿关闭启动器…"
            )));
            start_poll_timer(&u, op_gen, prog.clone());
            push_log(&u, &format!("[Glaze] 开始发布整合包升级：{source} -> {target}"));

            let weak = u.as_weak();
            let game_root_bg = cur_root.clone();
            let source_bg = source.clone();
            let target_bg = target.clone();
            let plan = pending.plan;
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = UpgradeWorkerGuard::new(weak.clone(), op_gen);
                let res = backend::apply_upgrade(plan, &keep_old, &prog);
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    clear_active(op_gen);
                    stop_poll_timer();
                    UPGRADE_STATE.with_borrow_mut(|us| {
                        if us.active_op_gen == Some(op_gen) {
                            us.active_op_gen = None;
                        }
                    });
                    let Some(u) = weak.upgrade() else { return };
                    u.set_upgrade_busy(false);
                    u.set_upgrade_cancelling(false);

                    let same_gen = UPGRADE_STATE.with_borrow(|us| us.plan_gen == apply_gen);
                    let same_root = path_eq(&paths::game_dir(), &game_root_bg);
                    let cur_sel = selected_version_from_tls();
                    let cur_isolated = settings::Settings::load().version_isolation;
                    let same_context = same_gen
                        && u.get_show_upgrade()
                        && u.get_upgrade_source().as_str() == source_bg.as_str()
                        && same_root
                        && cur_sel.as_deref() == Some(source_bg.as_str())
                        && cur_isolated == isolated;

                    match res {
                        Ok(()) => {
                            reset_upgrade_dialog_ui(&u);
                            u.set_show_upgrade(false);
                            push_log(
                                &u,
                                &format!("[Glaze] 整合包升级完成：{source_bg} -> {target_bg}"),
                            );
                            if same_root {
                                let mut target_present = false;
                                UPGRADE_APP_STATE.with_borrow(|weak_st| {
                                    if let Some(rc) =
                                        weak_st.as_ref().and_then(std::rc::Weak::upgrade)
                                    {
                                        let mut s = rc.borrow_mut();
                                        rescan_into(&u, &mut s);
                                        refresh_dl(&u, &s);
                                        target_present =
                                            s.versions.iter().any(|v| v.name == target_bg);
                                    }
                                });
                                if same_context && target_present {
                                    u.invoke_select_version(SharedString::from(
                                        target_bg.as_str(),
                                    ));
                                    toast(
                                        &u,
                                        &format!(
                                            "已升级并切换到「{target_bg}」（原实例「{source_bg}」已保留）"
                                        ),
                                    );
                                } else {
                                    if let Some(prev) = cur_sel.as_deref() {
                                        u.invoke_select_version(SharedString::from(prev));
                                    }
                                    if !same_context {
                                        toast(
                                            &u,
                                            &format!(
                                                "整合包升级已完成，已创建「{target_bg}」（上下文已变更，未自动切换）"
                                            ),
                                        );
                                    } else {
                                        toast(
                                            &u,
                                            &format!(
                                                "「{target_bg}」发布完成但未在版本列表中找到，已保留原选择，请刷新检查"
                                            ),
                                        );
                                    }
                                }
                            } else {
                                toast(
                                    &u,
                                    &format!(
                                        "整合包升级已完成，已在原游戏目录创建「{target_bg}」（当前目录已切换）"
                                    ),
                                );
                            }
                        }
                        Err(UpgradeError::Cancelled) => {
                            reset_upgrade_dialog_ui(&u);
                            u.set_show_upgrade(false);
                            push_log(
                                &u,
                                &format!("[Glaze] 已取消整合包升级：{source_bg} -> {target_bg}"),
                            );
                            toast(&u, "已取消整合包升级");
                        }
                        Err(UpgradeError::Changed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_upgrade_phase(SharedString::from("idle"));
                            u.set_upgrade_error(SharedString::from(format!(
                                "实例或暂存内容已变化（{msg}），旧计划已废弃，请重新预览"
                            )));
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] 整合包升级中止（内容变更 {source_bg} -> {target_bg}）：{msg}"
                                ),
                            );
                            toast(&u, "内容已变化，请重新预览");
                        }
                        Err(UpgradeError::Failed(msg)) => {
                            clear_preview_fields(&u);
                            u.set_upgrade_phase(SharedString::from("idle"));
                            u.set_upgrade_error(SharedString::from(msg.as_str()));
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] 整合包升级失败（{source_bg} -> {target_bg}）：{msg}"
                                ),
                            );
                            show_error_brief(&u, format!("整合包升级失败：{msg}"));
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                clear_active(op_gen);
                stop_poll_timer();
                UPGRADE_STATE.with_borrow_mut(|us| {
                    if us.active_op_gen == Some(op_gen) {
                        us.active_op_gen = None;
                    }
                });
                u.set_upgrade_busy(false);
                u.set_upgrade_cancelling(false);
                clear_preview_fields(&u);
                u.set_upgrade_phase(SharedString::from("idle"));
                let msg = format!("启动整合包升级发布失败：{e}");
                u.set_upgrade_error(SharedString::from(msg.as_str()));
                show_error_brief(&u, msg);
            }
        });
    }

    // 8. 取消：忙态向工作线程发 cancel 并等待收尾；空闲/就绪释放暂存计划并关窗
    {
        let u = ui.as_weak();
        ui.on_upgrade_cancel(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(op) = active_upgrade() {
                if u.get_upgrade_cancelling() {
                    return;
                }
                op.prog.cancel.store(true, Ordering::Relaxed);
                op.prog.set_label("正在取消…");
                u.set_upgrade_cancelling(true);
                u.set_upgrade_indeterminate(true);
                u.set_upgrade_progress_text(SharedString::from("正在取消…"));
                u.set_upgrade_status(SharedString::from("正在取消，等待后台收尾并清理暂存…"));
                toast(&u, "正在取消整合包升级…");
                return;
            }
            if u.get_upgrade_busy() {
                return;
            }
            UPGRADE_STATE.with_borrow_mut(|us| {
                us.plan_gen = us.plan_gen.wrapping_add(1);
                us.pick_gen = us.pick_gen.wrapping_add(1);
                us.pending = None;
                if let Some(t) = us.poll_timer.take() {
                    t.stop();
                }
            });
            reset_upgrade_dialog_ui(&u);
            u.set_show_upgrade(false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::modpack::missing::Target as MissingTarget;
    use slint::Model;
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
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

    fn snapshot_tree(base: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap())
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let meta = std::fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.insert(rel, None);
                    walk(base, &path, out);
                } else {
                    out.insert(rel, Some(std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(base, base, &mut out);
        out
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

    fn create_pack_instance(game_root: &Path, id: &str, with_manifest: bool) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(vdir.join("mods")).unwrap();
        std::fs::create_dir_all(vdir.join("config")).unwrap();
        std::fs::create_dir_all(vdir.join("saves").join("MyWorld")).unwrap();
        std::fs::write(
            vdir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","type":"release","clientVersion":"1.21.1","mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient","libraries":[{{"name":"net.fabricmc:fabric-loader:0.16.14"}}]}}"#
            ),
        )
        .unwrap();
        std::fs::write(vdir.join(format!("{id}.jar")), b"PKclient-jar-bytes").unwrap();
        write_test_jar(&vdir.join("mods").join("old_mod.jar"), "oldmod", "OldMod", "1.0.0");
        std::fs::write(
            vdir.join("saves").join("MyWorld").join("level.dat"),
            b"world-data-bytes-v1",
        )
        .unwrap();
        std::fs::write(
            vdir.join("config").join("conflict_keep.toml"),
            b"value = \"old-keep\"\n",
        )
        .unwrap();
        std::fs::write(
            vdir.join("config").join("conflict_new.toml"),
            b"value = \"old-drop\"\n",
        )
        .unwrap();
        std::fs::write(
            vdir.join("config").join("old_only.toml"),
            b"only_old = true\n",
        )
        .unwrap();
        std::fs::write(vdir.join("options.txt"), b"lang:zh_cn\n").unwrap();

        if with_manifest {
            let man = mc::manifest::InstallManifest {
                schema: 1,
                source: "modpack".into(),
                loader: Some(mc::manifest::LoaderInfo {
                    kind: "fabric".into(),
                    version: "0.16.14".into(),
                }),
                base_id: id.into(),
                mc_version: "1.21.1".into(),
                installed_at: "2026-01-01T00:00:00Z".into(),
                asset_index: "17".into(),
                asset_count: 0,
                pack_name: "TestPack".into(),
                pack_version: "1.0.0".into(),
                files: Vec::new(),
            };
            std::fs::create_dir_all(vdir.join("glaze")).unwrap();
            std::fs::write(
                vdir.join("glaze").join("install.json"),
                serde_json::to_string_pretty(&man).unwrap(),
            )
            .unwrap();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_test_mrpack_with_files(
        path: &Path,
        pack_name: &str,
        pack_ver: &str,
        mc_ver: &str,
        loader_dep_key: &str,
        loader_ver: &str,
        files: serde_json::Value,
        overrides: &[(&str, &[u8])],
    ) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("modrinth.index.json", opt).unwrap();
        let index = serde_json::json!({
            "formatVersion": 1,
            "game": "minecraft",
            "versionId": pack_ver,
            "name": pack_name,
            "summary": "G10 upgrade test pack",
            "files": files,
            "dependencies": {
                "minecraft": mc_ver,
                loader_dep_key: loader_ver
            }
        });
        zw.write_all(serde_json::to_string_pretty(&index).unwrap().as_bytes())
            .unwrap();
        for (rel, bytes) in overrides {
            zw.start_file(format!("overrides/{rel}"), opt).unwrap();
            zw.write_all(bytes).unwrap();
        }
        zw.finish().unwrap();
    }

    fn write_test_mrpack(
        path: &Path,
        pack_name: &str,
        pack_ver: &str,
        mc_ver: &str,
        loader_dep_key: &str,
        loader_ver: &str,
        overrides: &[(&str, &[u8])],
    ) {
        write_test_mrpack_with_files(
            path,
            pack_name,
            pack_ver,
            mc_ver,
            loader_dep_key,
            loader_ver,
            serde_json::json!([]),
            overrides,
        );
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

    fn config_conflict_list(ui: &AppWindow) -> Vec<UpgradeConfigItem> {
        let model = ui.get_upgrade_config_conflicts();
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
    fn sanitize_keep_old_configs_filters_dedups_and_preserves_order() {
        let conflicts = vec![
            "config/a.toml".to_string(),
            "config/b.toml".to_string(),
            "options.txt".to_string(),
        ];
        assert!(sanitize_keep_old_configs(&conflicts, &[]).is_empty());
        assert_eq!(
            sanitize_keep_old_configs(
                &conflicts,
                &[
                    "options.txt".into(),
                    "config/unknown.toml".into(),
                    "config/a.toml".into(),
                    "options.txt".into(),
                ]
            ),
            vec!["config/a.toml".to_string(), "options.txt".to_string()]
        );
    }

    #[test]
    fn validate_upgrade_inputs_enforces_exact_binding_and_non_empty_package() {
        assert!(validate_upgrade_inputs("PackOld", "", "a.mrpack").is_err());
        assert!(validate_upgrade_inputs("PackOld", " PackNew ", "a.mrpack").is_err());
        assert!(validate_upgrade_inputs("PackOld", "PackOld", "a.mrpack").is_err());
        assert!(validate_upgrade_inputs("PackOld", "PackNew", "   ").is_err());
        assert_eq!(
            validate_upgrade_inputs("PackOld", "PackNew", "new.mrpack").unwrap(),
            PathBuf::from("new.mrpack")
        );
    }

    #[test]
    fn describe_source_origin_handles_missing_and_unknown_manifest() {
        assert!(describe_source_origin(None).contains("未知"));
        let modpack = mc::manifest::InstallManifest {
            source: "modpack".into(),
            ..Default::default()
        };
        assert!(describe_source_origin(Some(&modpack)).contains("未知"));
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证 G10 整合包升级全流程、异常边界与双向互斥"]
    fn pack_upgrade_callbacks() {
        reset_test_state();
        super::super::cloning::reset_test_state();
        super::super::saves::reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-pack-upgrade-callbacks-{}", uuid::Uuid::new_v4()));
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        let packs_dir = root.join("packs");
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::fs::create_dir_all(&packs_dir).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        configure_two_roots(&game_root_a, &game_root_b, true);

        // 在字母序靠后的位置创建旧实例，再新建字母序靠前的新实例（AA_PackNew），
        // 专门验证发布后按名称切换，不依赖旧行号。
        create_pack_instance(&game_root_a, "PackOld", true);
        create_pack_instance(&game_root_a, "PackLegacy", false);
        create_pack_instance(&game_root_b, "PackOld", true);

        let pack_v2 = packs_dir.join("TestPack-2.0.0.mrpack");
        write_test_mrpack(
            &pack_v2,
            "TestPack",
            "2.0.0",
            "1.21.1",
            "fabric-loader",
            "0.16.14",
            &[
                ("config/conflict_keep.toml", b"value = \"new-ignored\"\n"),
                ("config/conflict_new.toml", b"value = \"new-adopted\"\n"),
                ("config/new_only.toml", b"only_new = true\n"),
                ("kubejs/startup.js", b"console.info('v2');\n"),
            ],
        );

        let pack_corrupt = packs_dir.join("corrupt.mrpack");
        std::fs::write(&pack_corrupt, b"not-a-valid-zip-archive").unwrap();

        let pack_mismatch = packs_dir.join("mismatch.mrpack");
        write_test_mrpack(
            &pack_mismatch,
            "OtherBase",
            "3.0.0",
            "1.20.4",
            "neoforge",
            "20.4.237",
            &[("config/other.toml", b"x = 1\n")],
        );

        let pack_missing = packs_dir.join("missing.mrpack");
        write_test_mrpack_with_files(
            &pack_missing,
            "MissingPack",
            "2.1.0",
            "1.21.1",
            "fabric-loader",
            "0.16.14",
            serde_json::json!([{
                "path": "mods/missing_offline.jar",
                "hashes": { "sha1": "0000000000000000000000000000000000000000" },
                "downloads": [],
                "fileSize": 128
            }]),
            &[("config/missing_case.toml", b"m = 1\n")],
        );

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
        crate::ui::version::bind(&ui, state.clone());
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
        ui.invoke_select_version("PackOld".into());
        assert_eq!(ui.get_sel_name().as_str(), "PackOld");

        let old_dir = game_root_a.join("versions").join("PackOld");
        let old_snap_before = snapshot_tree(&old_dir);

        // ===== 1. 真实版本页回调：选包、独立暂存预览、逐项配置冲突选择、确认发布并按名切换 =====
        let rescan_before = rescan_calls.load(Ordering::SeqCst);
        ui.invoke_open_upgrade();
        assert!(ui.get_show_upgrade());
        assert_eq!(ui.get_upgrade_source().as_str(), "PackOld");
        assert!(ui.get_upgrade_isolated());
        let old_origin_before = ui.get_upgrade_old_origin().to_string();
        let old_mc_before = ui.get_upgrade_old_mc().to_string();
        let old_loader_before = ui.get_upgrade_old_loader().to_string();
        assert!(
            old_origin_before.contains("未知"),
            "旧实例不得猜测项目来源，实际={old_origin_before}"
        );
        assert_eq!(old_mc_before, "1.21.1");
        assert!(old_loader_before.contains("Fabric"));
        assert!(ui.get_upgrade_origin().is_empty());

        ui.set_upgrade_package(SharedString::from(pack_v2.to_string_lossy().as_ref()));
        ui.set_upgrade_target("AA_PackNew".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && u.get_upgrade_phase().as_str() == "ready",
            Duration::from_secs(20),
            "G10 真实预览超时",
        );
        assert!(!busy(), "等待用户确认期间不得长期占锁");
        assert!(ui.get_upgrade_can_confirm());
        assert!(string_list(ui.get_upgrade_missing()).is_empty());
        assert_eq!(ui.get_upgrade_new_pack().as_str(), "TestPack");
        assert_eq!(ui.get_upgrade_new_version().as_str(), "2.0.0");
        assert_eq!(
            ui.get_upgrade_old_origin().as_str(),
            old_origin_before,
            "新包预览不得覆盖原实例旧来源"
        );
        assert_eq!(
            ui.get_upgrade_old_mc().as_str(),
            old_mc_before,
            "新包预览不得覆盖原实例 MC 底座"
        );
        assert_eq!(
            ui.get_upgrade_old_loader().as_str(),
            old_loader_before,
            "新包预览不得覆盖原实例加载器底座"
        );
        assert!(!ui.get_upgrade_origin().is_empty());
        assert_ne!(
            ui.get_upgrade_origin().as_str(),
            old_origin_before,
            "新包来源应独立展示本地包格式/文件名，与旧来源分离"
        );
        assert_eq!(ui.get_upgrade_mc().as_str(), "1.21.1");
        assert!(!ui.get_upgrade_loader().is_empty());
        assert!(
            string_list(ui.get_upgrade_worlds())
                .iter()
                .any(|w| w.contains("MyWorld")),
            "预览应列出旧存档 MyWorld"
        );
        let conflicts = config_conflict_list(&ui);
        assert!(
            conflicts
                .iter()
                .any(|c| c.path.as_str() == "config/conflict_keep.toml" && !c.keep_old),
            "配置冲突默认应采用新版"
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.path.as_str() == "config/conflict_new.toml" && !c.keep_old),
            "配置冲突默认应采用新版"
        );

        // 逐项选择：保留 conflict_keep.toml 的旧版，conflict_new.toml 采用新版
        ui.invoke_upgrade_toggle_config("config/conflict_keep.toml".into());
        let conflicts_after = config_conflict_list(&ui);
        assert!(conflicts_after
            .iter()
            .any(|c| c.path.as_str() == "config/conflict_keep.toml" && c.keep_old));
        assert!(conflicts_after
            .iter()
            .any(|c| c.path.as_str() == "config/conflict_new.toml" && !c.keep_old));

        ui.invoke_upgrade_confirm();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && !u.get_show_upgrade(),
            Duration::from_secs(20),
            "G10 真实发布超时",
        );
        assert!(!busy());
        assert!(!ui.get_install_busy());
        assert!(!ui.get_res_dl_busy());
        assert_eq!(
            rescan_calls.load(Ordering::SeqCst),
            rescan_before,
            "升级成功应直接走 rescan_into/refresh_dl，不得触发 invoke_rescan 强制联网"
        );
        assert_eq!(
            ui.get_sel_name().as_str(),
            "AA_PackNew",
            "确认发布后必须按新实例名称切换选中"
        );

        // 校验旧实例只读且字节未变
        assert_eq!(snapshot_tree(&old_dir), old_snap_before);

        // 校验新实例独立产物、世界可读、配置与选择一致、普通包目录与新身份正确
        let new_dir = game_root_a.join("versions").join("AA_PackNew");
        assert!(new_dir.join("AA_PackNew.json").is_file());
        assert_eq!(
            std::fs::read(new_dir.join("saves").join("MyWorld").join("level.dat")).unwrap(),
            b"world-data-bytes-v1"
        );
        assert_eq!(
            std::fs::read(new_dir.join("config").join("conflict_keep.toml")).unwrap(),
            b"value = \"old-keep\"\n"
        );
        assert_eq!(
            std::fs::read(new_dir.join("config").join("conflict_new.toml")).unwrap(),
            b"value = \"new-adopted\"\n"
        );
        assert_eq!(
            std::fs::read(new_dir.join("config").join("old_only.toml")).unwrap(),
            b"only_old = true\n"
        );
        assert_eq!(
            std::fs::read(new_dir.join("config").join("new_only.toml")).unwrap(),
            b"only_new = true\n"
        );
        assert_eq!(
            std::fs::read(new_dir.join("kubejs").join("startup.js")).unwrap(),
            b"console.info('v2');\n"
        );
        let new_manifest: mc::manifest::InstallManifest = serde_json::from_str(
            &std::fs::read_to_string(new_dir.join("glaze").join("install.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(new_manifest.schema, 1);
        assert_eq!(new_manifest.pack_name, "TestPack");
        assert_eq!(new_manifest.pack_version, "2.0.0");

        // ===== 2. 无旧清单 / 未知来源实例仍可选包并生成预览 =====
        ui.invoke_select_version("PackLegacy".into());
        ui.invoke_open_upgrade();
        assert!(ui.get_upgrade_old_origin().as_str().contains("未知"));
        assert!(ui.get_upgrade_origin().is_empty());
        ui.set_upgrade_package(SharedString::from(pack_v2.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackLegacyV2".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && u.get_upgrade_phase().as_str() == "ready",
            Duration::from_secs(20),
            "无旧清单实例预览超时",
        );
        assert!(
            ui.get_upgrade_old_origin().as_str().contains("未知"),
            "预览后原实例未知来源仍应保留，不被新包来源覆盖"
        );
        assert!(!ui.get_upgrade_origin().is_empty());
        // 编辑目标名立即废弃预览（显式触发编辑回调，不依赖属性变更同步触发），取消不改变选择
        ui.invoke_upgrade_target_edited("PackLegacyV2_Edited".into());
        assert_eq!(ui.get_upgrade_phase().as_str(), "idle");
        assert!(!ui.get_upgrade_can_confirm());
        assert!(ui.get_upgrade_origin().is_empty());
        assert!(ui.get_upgrade_old_origin().as_str().contains("未知"));
        ui.invoke_upgrade_cancel();
        assert!(!ui.get_show_upgrade());
        assert_eq!(ui.get_sel_name().as_str(), "PackLegacy");

        // ===== 2a. 取消与过期分支遇到真实失败（含清理残留路径）时不可吞错，必须记日志并呈现 =====
        clear_toast(&ui);
        ui.set_show_upgrade(true);
        ui.set_upgrade_phase(SharedString::from("preparing"));
        handle_discarded_preview_result(
            &ui,
            DiscardReason::Cancelled,
            "PackOld",
            "PackCancelErr",
            Err(UpgradeError::Failed(
                "暂存清理失败，保留残留路径：C:\\stage\\cancel-leak".into(),
            )),
            true,
        );
        assert_eq!(ui.get_upgrade_phase().as_str(), "idle");
        assert!(!ui.get_upgrade_can_confirm());
        assert!(ui
            .get_upgrade_error()
            .as_str()
            .contains("C:\\stage\\cancel-leak"));
        assert!(ui
            .get_log_text()
            .as_str()
            .contains("C:\\stage\\cancel-leak"));
        assert_ne!(ui.get_toast_text().as_str(), "已取消整合包升级预览");

        clear_toast(&ui);
        ui.set_show_upgrade(true);
        ui.set_upgrade_phase(SharedString::from("preparing"));
        handle_discarded_preview_result(
            &ui,
            DiscardReason::StaleContext,
            "PackOld",
            "PackStaleErr",
            Err(UpgradeError::Failed(
                "暂存清理失败，保留残留路径：C:\\stage\\stale-leak".into(),
            )),
            true,
        );
        assert_eq!(ui.get_upgrade_phase().as_str(), "idle");
        assert!(ui
            .get_upgrade_error()
            .as_str()
            .contains("C:\\stage\\stale-leak"));
        assert!(ui
            .get_log_text()
            .as_str()
            .contains("C:\\stage\\stale-leak"));

        ui.set_show_upgrade(false);
        ui.set_show_error(false);
        handle_discarded_preview_result(
            &ui,
            DiscardReason::StaleContext,
            "PackOld",
            "PackClosedErr",
            Err(UpgradeError::Failed(
                "关闭后暂存清理失败，残留路径：C:\\stage\\closed-leak".into(),
            )),
            true,
        );
        assert!(ui.get_show_error());
        assert!(ui
            .get_error_brief()
            .as_str()
            .contains("C:\\stage\\closed-leak"));
        assert!(ui
            .get_log_text()
            .as_str()
            .contains("C:\\stage\\closed-leak"));
        ui.set_show_error(false);

        // ===== 2b. 缺件预览可见但强制确认必须被拒绝 =====
        ui.invoke_select_version("PackOld".into());
        ui.invoke_open_upgrade();
        ui.set_upgrade_package(SharedString::from(pack_missing.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackMissingOut".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && u.get_upgrade_phase().as_str() == "ready",
            Duration::from_secs(20),
            "缺件整合包预览超时",
        );
        assert!(
            !string_list(ui.get_upgrade_missing()).is_empty(),
            "预览应明确展示缺件条目"
        );
        assert!(!ui.get_upgrade_can_confirm(), "存在缺件时不得启用确认");
        clear_toast(&ui);
        ui.invoke_upgrade_confirm();
        assert!(!ui.get_upgrade_busy(), "缺件强制确认必须被拒绝");
        assert_eq!(
            ui.get_upgrade_phase().as_str(),
            "ready",
            "缺件被拒后应保持预览可见"
        );
        assert!(ui.get_toast_text().as_str().contains("缺失文件"));
        assert!(!game_root_a.join("versions").join("PackMissingOut").exists());
        assert_eq!(ui.get_sel_name().as_str(), "PackOld");
        ui.invoke_upgrade_cancel();

        // ===== 2c. 预览回调前取消（迟到取消）：丢弃成功计划，绝不进入就绪态或允许确认 =====
        ui.invoke_open_upgrade();
        ui.set_upgrade_package(SharedString::from(pack_v2.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackCancelRaceOut".into());
        ui.invoke_upgrade_preview();
        ui.invoke_upgrade_cancel();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy(),
            Duration::from_secs(20),
            "预览取消收尾超时",
        );
        assert_eq!(
            ui.get_upgrade_phase().as_str(),
            "idle",
            "取消后即使后台预览已完成也必须丢弃计划，禁止进入 ready"
        );
        assert!(!ui.get_upgrade_can_confirm());
        assert!(UPGRADE_STATE.with_borrow(|us| us.pending.is_none()));
        ui.invoke_upgrade_confirm();
        assert!(!ui.get_upgrade_busy());
        assert!(!game_root_a.join("versions").join("PackCancelRaceOut").exists());
        assert_eq!(ui.get_sel_name().as_str(), "PackOld");
        ui.invoke_upgrade_cancel();

        // ===== 2d. 发布期间 A→B→A（ABA 校验）：发布成功但禁止自动切换，且提示不谎称已切换 =====
        ui.invoke_open_upgrade();
        ui.set_upgrade_package(SharedString::from(pack_v2.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackAbaOut".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && u.get_upgrade_phase().as_str() == "ready",
            Duration::from_secs(20),
            "ABA 发布测试预览超时",
        );
        clear_toast(&ui);
        ui.invoke_upgrade_confirm();
        // 等待真实后台写入，但不泵送 Slint 主线程事件，保证处理发布结果前切换 A -> B -> A。
        // 避免让 Windows 扫描/打开实例路径与目录改名竞争，导致独立的临时共享冲突干扰 ABA 验收。
        let aba_out = game_root_a.join("versions/PackAbaOut/PackAbaOut.json");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !aba_out.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(aba_out.is_file(), "ABA 测试后台发布未成功");
        assert!(ui.get_upgrade_busy(), "发布回调不应在 ABA 前已被处理");
        ui.invoke_select_version("PackLegacy".into());
        ui.invoke_select_version("PackOld".into());
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && !u.get_show_upgrade(),
            Duration::from_secs(20),
            "ABA 发布收尾超时",
        );
        assert!(
            game_root_a
                .join("versions")
                .join("PackAbaOut")
                .join("PackAbaOut.json")
                .is_file(),
            "已提交的发布仍应按实际成功落盘"
        );
        assert_eq!(
            ui.get_sel_name().as_str(),
            "PackOld",
            "发布期间发生 A→B→A 必须禁止自动切换"
        );
        assert!(
            !ui.get_toast_text().as_str().contains("已升级并切换"),
            "未自动切换时不得显示“已升级并切换”，实际 toast={}",
            ui.get_toast_text()
        );

        // ===== 3. 损坏包与底座不匹配：失败不改选择，不产生可见半成品 =====
        ui.invoke_select_version("PackOld".into());
        ui.invoke_open_upgrade();
        ui.set_upgrade_package(SharedString::from(pack_corrupt.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackCorruptOut".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && !u.get_upgrade_error().is_empty(),
            Duration::from_secs(15),
            "损坏包应迅速失败并给出提示",
        );
        assert_eq!(ui.get_upgrade_phase().as_str(), "idle");
        assert!(!game_root_a.join("versions").join("PackCorruptOut").exists());
        assert_eq!(ui.get_sel_name().as_str(), "PackOld");

        ui.set_upgrade_package(SharedString::from(pack_mismatch.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackMismatchOut".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && (!u.get_upgrade_error().is_empty() || u.get_upgrade_phase().as_str() == "ready"),
            Duration::from_secs(20),
            "底座不匹配预览未结束",
        );
        if ui.get_upgrade_phase().as_str() == "idle" {
            assert!(!ui.get_upgrade_error().is_empty());
            assert!(!game_root_a.join("versions").join("PackMismatchOut").exists());
        }
        ui.invoke_upgrade_cancel();
        assert_eq!(ui.get_sel_name().as_str(), "PackOld");

        // ===== 4. 预览后等长篡改：确认发布安全拒绝，不改选择，不残留目标 =====
        ui.invoke_open_upgrade();
        ui.set_upgrade_package(SharedString::from(pack_v2.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackTamperOut".into());
        ui.invoke_upgrade_preview();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && u.get_upgrade_phase().as_str() == "ready",
            Duration::from_secs(20),
            "篡改测试预览超时",
        );
        let opt_path = old_dir.join("options.txt");
        let orig_opt = std::fs::read(&opt_path).unwrap();
        let mut tampered = orig_opt.clone();
        tampered[0] = b'X';
        assert_eq!(tampered.len(), orig_opt.len());
        std::fs::write(&opt_path, &tampered).unwrap();

        ui.invoke_upgrade_confirm();
        wait_until(
            &ui,
            |u| !u.get_upgrade_busy() && u.get_upgrade_phase().as_str() == "idle",
            Duration::from_secs(20),
            "等长篡改应在提交时安全中止",
        );
        assert!(!ui.get_upgrade_error().is_empty());
        assert!(!game_root_a.join("versions").join("PackTamperOut").exists());
        assert_eq!(ui.get_sel_name().as_str(), "PackOld");
        std::fs::write(&opt_path, &orig_opt).unwrap();
        ui.invoke_upgrade_cancel();

        // ===== 5. 共享模式（关闭版本隔离）：明确阻断，不改设置、不写共享树 =====
        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        assert!(!settings::Settings::load().version_isolation);
        assert!(!game_root_a.join("mods").exists());
        assert!(!game_root_a.join("config").exists());

        ui.invoke_open_upgrade();
        assert!(!ui.get_upgrade_isolated());
        assert!(ui.get_upgrade_error().as_str().contains("版本隔离"));
        ui.set_upgrade_package(SharedString::from(pack_v2.to_string_lossy().as_ref()));
        ui.set_upgrade_target("PackSharedBlocked".into());
        ui.invoke_upgrade_preview();
        assert!(!ui.get_upgrade_busy());
        assert_eq!(ui.get_upgrade_phase().as_str(), "idle");
        assert!(!settings::Settings::load().version_isolation);
        assert!(!game_root_a.join("mods").exists());
        assert!(!game_root_a.join("config").exists());
        assert!(!game_root_a.join("versions").join("PackSharedBlocked").exists());
        ui.invoke_upgrade_cancel();

        ui.set_cfg_isolation(true);
        ui.invoke_cfg_changed();

        // ===== 6. 忙态双向互斥：覆盖普通导包、启动、切根、切隔离、G03/G04/G07/G08/G09、退出与 Alt+F4 =====
        let _mods_recover_init = crate::ui::mods::set_test_recover_hook(|_| Ok(()));
        crate::ui::mods::enter(&ui);
        wait_until(
            &ui,
            |_| !crate::ui::mods::test_is_scanning(),
            Duration::from_secs(10),
            "G07 初始扫描超时",
        );

        let lock_gen = UPGRADE_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        try_begin_active(ActiveUpgradeOp {
            op_gen: lock_gen,
            phase: ActivePhase::Applying,
            source: "PackOld".into(),
            target: "PackBusyTarget".into(),
            package: pack_v2.clone(),
            prog: net::Progress::new("测试忙态"),
        })
        .unwrap();
        ui.set_upgrade_busy(true);

        clear_toast(&ui);
        crate::ui::pack::start(&ui, pack_v2.clone());
        assert!(!ui.get_install_busy(), "升级忙态必须阻断普通导包与拖放");
        assert!(ui.get_toast_text().as_str().contains("升级整合包"));

        clear_toast(&ui);
        ui.invoke_launch();
        assert!(!ui.get_launching(), "升级忙态必须阻断启动游戏");
        assert!(ui.get_toast_text().as_str().contains("升级整合包"));

        clear_toast(&ui);
        ui.invoke_switch_root("r_b".into());
        assert_eq!(settings::Settings::load().active_root, "r_a");
        assert!(ui.get_toast_text().as_str().contains("升级整合包"));

        clear_toast(&ui);
        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        assert!(ui.get_cfg_isolation(), "升级忙态必须阻断切换版本隔离");
        assert!(settings::Settings::load().version_isolation);

        clear_toast(&ui);
        ui.invoke_open_clone();
        assert!(!ui.get_show_clone(), "升级忙态必须阻断 G08 克隆");

        clear_toast(&ui);
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves(), "升级忙态必须阻断 G09 存档管理");

        clear_toast(&ui);
        ui.invoke_prepare_delete();
        assert!(!ui.get_show_del(), "升级忙态必须阻断 G04 删除");

        // 正向互斥 G03（缺件重检 / 重试）
        super::super::missing::open_target(
            &ui,
            MissingTarget {
                game_root: game_root_a.clone(),
                name: "PackOld".into(),
                isolated: true,
            },
        );
        clear_toast(&ui);
        ui.invoke_recheck_pack_missing();
        assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("升级整合包"));
        clear_toast(&ui);
        ui.invoke_retry_pack_missing();
        assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("升级整合包"));
        assert!(!ui.get_install_busy());
        ui.set_show_pack_missing(false);

        // 正向互斥 G07（启禁用 / 锁定）
        clear_toast(&ui);
        ui.invoke_mod_toggle(0);
        assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("升级整合包"));
        assert!(
            old_dir.join("mods").join("old_mod.jar").is_file(),
            "升级忙态期间不得禁用 Mod"
        );
        clear_toast(&ui);
        ui.invoke_mod_toggle_lock(0);
        assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("升级整合包"));

        clear_toast(&ui);
        assert_eq!(
            crate::window_state::handle_close_request(&ui),
            slint::CloseRequestResponse::KeepWindowShown,
            "升级忙态必须阻断 Alt+F4 关闭"
        );

        clear_active(lock_gen);
        ui.set_upgrade_busy(false);

        // 反向互斥 G03（缺件处理中阻断打开整合包升级）
        clear_toast(&ui);
        let mis_gen = super::super::missing::try_begin_recheck_for_test(&game_root_a, "PackOld");
        ui.invoke_open_upgrade();
        assert!(!ui.get_show_upgrade(), "G03 缺件处理中必须阻断打开升级");
        assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("缺失文件"));
        super::super::missing::end_test_op(&game_root_a, "PackOld", mis_gen);

        // 反向互斥 G07（批量更新 / 撤销 / 恢复阶段阻断打开整合包升级）
        for phase in [0u8, 1u8, 2u8] {
            clear_toast(&ui);
            let batch_gen = crate::ui::mods::begin_batch_for_test(
                &game_root_a,
                "PackOld",
                &old_dir.join("mods"),
                phase,
            );
            ui.invoke_open_upgrade();
            assert!(
                !ui.get_show_upgrade(),
                "G07 批量阶段 {phase} 必须阻断打开升级"
            );
            assert!(ui.get_show_toast() && ui.get_toast_text().as_str().contains("批量更新"));
            crate::ui::mods::end_batch_for_test(batch_gen);
        }

        drop(_mods_recover_init);
        reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();

        let _ = std::fs::remove_dir_all(&root);
    }
}
