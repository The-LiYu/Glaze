//! 存档管理弹窗（G09）
//!
//! 列表、预览与执行均在后台线程同步调用冻结后端接口 `crate::mc::install::saves`，
//! UI 不构造后端快照、不直接拼路径写盘、不占用全局安装或资源下载槽。
//! - 等待用户确认期间释放忙态，确认时重核根/版本/隔离并重新获取互斥；
//! - 工作期间与 G08、G03、G04、G07、游戏启动/运行、安装/资源槽、自更新、切根、切隔离、关闭及 Alt+F4 双向互斥；
//! - 取消等待工作线程收尾后再释放忙态，成功显示产物路径，失败完整保留恢复路径。

use crate::mc::install::saves::{
    self as backend, BackupItem, SaveAction, SaveCatalog, SaveError, SaveOutcome, SavePlan,
    WorldItem,
};
use crate::prelude::*;
use std::sync::Arc;
use super::cloning::{format_progress_text, name_eq, path_eq};
use super::missing::BusyReason;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePhase {
    Loading,
    Previewing,
    Applying,
}

#[derive(Clone)]
struct ActiveSavesOp {
    op_gen: u64,
    phase: ActivePhase,
    version: String,
    prog: net::Progress,
}

impl ActiveSavesOp {
    fn busy_text(&self) -> String {
        match self.phase {
            ActivePhase::Loading => {
                format!("正在扫描「{}」的存档列表，请等待完成或取消后再操作", self.version)
            }
            ActivePhase::Previewing => {
                format!("正在预览「{}」的存档操作，请等待完成或取消后再操作", self.version)
            }
            ActivePhase::Applying => {
                format!("正在执行「{}」的存档备份或恢复，请等待完成或取消后再操作", self.version)
            }
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
struct FakeSaveCatalog {
    worlds: Vec<WorldItem>,
    backups: Vec<BackupItem>,
    warnings: Vec<String>,
}

#[derive(Clone)]
enum SaveCatalogHandle {
    Real(Arc<SaveCatalog>),
    #[cfg(test)]
    Fake(Arc<FakeSaveCatalog>),
}

impl SaveCatalogHandle {
    fn worlds(&self) -> &[WorldItem] {
        match self {
            Self::Real(c) => &c.worlds,
            #[cfg(test)]
            Self::Fake(c) => &c.worlds,
        }
    }

    fn backups(&self) -> &[BackupItem] {
        match self {
            Self::Real(c) => &c.backups,
            #[cfg(test)]
            Self::Fake(c) => &c.backups,
        }
    }

    fn warnings(&self) -> &[String] {
        match self {
            Self::Real(c) => &c.warnings,
            #[cfg(test)]
            Self::Fake(c) => &c.warnings,
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
struct FakeSavePlan {
    action: SaveAction,
    source: WorldItem,
    target_name: String,
    existing: Option<WorldItem>,
    required_bytes: u64,
}

enum SavePlanHandle {
    Real(Box<SavePlan>),
    #[cfg(test)]
    Fake(FakeSavePlan),
}

impl SavePlanHandle {
    fn action(&self) -> SaveAction {
        match self {
            Self::Real(p) => p.action,
            #[cfg(test)]
            Self::Fake(p) => p.action,
        }
    }

    fn source(&self) -> &WorldItem {
        match self {
            Self::Real(p) => &p.source,
            #[cfg(test)]
            Self::Fake(p) => &p.source,
        }
    }

    fn target_name(&self) -> &str {
        match self {
            Self::Real(p) => &p.target_name,
            #[cfg(test)]
            Self::Fake(p) => &p.target_name,
        }
    }

    fn existing(&self) -> Option<&WorldItem> {
        match self {
            Self::Real(p) => p.existing.as_ref(),
            #[cfg(test)]
            Self::Fake(p) => p.existing.as_ref(),
        }
    }

    fn required_bytes(&self) -> u64 {
        match self {
            Self::Real(p) => p.required_bytes,
            #[cfg(test)]
            Self::Fake(p) => p.required_bytes,
        }
    }
}

struct LoadedCatalog {
    catalog_gen: u64,
    game_root: PathBuf,
    version: String,
    isolated: bool,
    catalog: SaveCatalogHandle,
}

struct PendingSave {
    plan_gen: u64,
    game_root: PathBuf,
    version: String,
    isolated: bool,
    plan: SavePlanHandle,
}

struct SavesUiState {
    catalog_gen: u64,
    plan_gen: u64,
    catalog: Option<LoadedCatalog>,
    pending: Option<PendingSave>,
    active_op_gen: Option<u64>,
    poll_timer: Option<slint::Timer>,
}

impl SavesUiState {
    const fn new() -> Self {
        Self {
            catalog_gen: 0,
            plan_gen: 0,
            catalog: None,
            pending: None,
            active_op_gen: None,
            poll_timer: None,
        }
    }
}

struct ListRequest {
    game_root: PathBuf,
    version: String,
    isolated: bool,
    keep_error: bool,
    keep_result: bool,
}

static ACTIVE_SAVES: Mutex<Option<ActiveSavesOp>> = Mutex::new(None);
static SAVES_OP_GEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static SAVES_STATE: RefCell<SavesUiState> = const { RefCell::new(SavesUiState::new()) };
    static SAVES_APP_STATE: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

#[cfg(test)]
type ListHookFn = Arc<
    dyn Fn(&Path, &str, bool, &net::Progress) -> Result<FakeSaveCatalog, SaveError> + Send + Sync,
>;

#[cfg(test)]
type PlanHookFn = Arc<
    dyn Fn(&FakeSaveCatalog, SaveAction, &net::Progress) -> Result<FakeSavePlan, SaveError>
        + Send
        + Sync,
>;

#[cfg(test)]
type ApplyHookFn =
    Arc<dyn Fn(FakeSavePlan, &net::Progress) -> Result<SaveOutcome, SaveError> + Send + Sync>;

#[cfg(test)]
#[derive(Clone)]
struct TestSavesHooks {
    list: ListHookFn,
    plan: PlanHookFn,
    apply: ApplyHookFn,
}

#[cfg(test)]
static TEST_SAVES_HOOK: Mutex<Option<TestSavesHooks>> = Mutex::new(None);

#[cfg(test)]
fn get_test_saves_hook() -> Option<TestSavesHooks> {
    TEST_SAVES_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn active_saves() -> Option<ActiveSavesOp> {
    ACTIVE_SAVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn try_begin_active(op: ActiveSavesOp) -> Result<(), String> {
    let mut guard = ACTIVE_SAVES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Err(existing.busy_text());
    }
    *guard = Some(op);
    Ok(())
}

fn clear_active(op_gen: u64) {
    let mut guard = ACTIVE_SAVES.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = None;
    }
}

/// 当前是否有存档列表/预览/执行工作线程在运行（等待用户确认期间不占锁）。
pub(crate) fn busy() -> bool {
    ACTIVE_SAVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// 若当前正在执行存档管理后台任务，返回面向用户的中文提示。
pub(crate) fn busy_message_if_busy(u: &AppWindow) -> Option<String> {
    if let Some(op) = active_saves() {
        return Some(op.busy_text());
    }
    if u.get_saves_busy() {
        return Some("正在执行存档操作，请等待完成或取消后再操作".to_string());
    }
    None
}

/// 校验待打开的 `saves` 目录已存在且父链均为普通目录（拒绝符号链接、Windows 联接点/重解析点与非法段）。
pub(crate) fn validated_existing_saves_dir(
    game_root: &Path,
    version: &str,
    isolated: bool,
) -> Result<PathBuf, String> {
    if isolated {
        crate::mc::modpack::missing::validate_segment(version)
            .map_err(|e| format!("版本名非法，已拒绝打开存档目录：{e}"))?;
    }
    let check_real_dir = |path: &Path, missing_msg: &str| -> Result<(), String> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(missing_msg.to_string());
            }
            Err(e) => return Err(format!("无法访问目录：{}（{e}）", path.display())),
        };
        let is_reparse = {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
                meta.file_type().is_symlink()
                    || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
            }
            #[cfg(not(windows))]
            {
                meta.file_type().is_symlink()
            }
        };
        if is_reparse {
            return Err("存档目录或其父路径包含符号链接或联接点，已拒绝打开".to_string());
        }
        if !meta.file_type().is_dir() {
            return Err("目标存档路径不是普通目录，已拒绝打开".to_string());
        }
        Ok(())
    };

    check_real_dir(game_root, "当前游戏目录不存在")?;
    if isolated {
        let versions_dir = game_root.join("versions");
        check_real_dir(&versions_dir, "当前版本目录不存在")?;
        let ver_dir = versions_dir.join(version);
        check_real_dir(&ver_dir, "当前实例目录不存在")?;
        let saves_dir = ver_dir.join("saves");
        check_real_dir(&saves_dir, "当前实例尚未创建存档目录")?;
        Ok(saves_dir)
    } else {
        let saves_dir = game_root.join("saves");
        check_real_dir(&saves_dir, "当前共享存档目录不存在")?;
        Ok(saves_dir)
    }
}

/// 切根、切版本选择或改变版本隔离设置时，始终递增代次并清空旧列表与待确认计划；
/// 若工作线程仍在运行，则保留忙态直至工作线程收尾。
pub(crate) fn on_context_changed(u: &AppWindow) {
    let busy_now = saves_is_busy(u);
    let had_state = SAVES_STATE.with_borrow_mut(|ss| {
        ss.catalog_gen = ss.catalog_gen.wrapping_add(1);
        ss.plan_gen = ss.plan_gen.wrapping_add(1);
        let had_cat = ss.catalog.take().is_some();
        let had_plan = ss.pending.take().is_some();
        had_cat || had_plan
    });
    if u.get_show_saves() {
        let cur_sel = selected_version_from_tls();
        let isolated = cur_sel
            .as_deref()
            .map(effective_isolated)
            .unwrap_or_else(|| settings::Settings::load().version_isolation);
        let was_ready = u.get_saves_phase().as_str() == "ready";
        u.set_saves_instance(SharedString::from(cur_sel.as_deref().unwrap_or("")));
        u.set_saves_isolated(isolated);
        clear_catalog_models(u);
        clear_preview_fields(u);
        u.set_saves_last_result(SharedString::default());
        if !busy_now {
            u.set_saves_phase(SharedString::from("idle"));
            if had_state || was_ready {
                u.set_saves_error(SharedString::from(
                    "当前实例、游戏目录或隔离设置已变更，旧列表与预览已失效，请刷新列表",
                ));
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    *ACTIVE_SAVES.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *TEST_SAVES_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SAVES_STATE.with_borrow_mut(|ss| {
        ss.catalog_gen = 0;
        ss.plan_gen = 0;
        ss.catalog = None;
        ss.pending = None;
        ss.active_op_gen = None;
        if let Some(t) = ss.poll_timer.take() {
            t.stop();
        }
    });
}

fn saves_is_busy(u: &AppWindow) -> bool {
    busy() || u.get_saves_busy() || SAVES_STATE.with_borrow(|ss| ss.active_op_gen.is_some())
}

fn effective_isolated(version: &str) -> bool {
    instance::effective(&settings::Settings::load(), version).version_isolation
}

fn selected_version(st: &Rc<RefCell<AppState>>) -> Option<String> {
    let s = st.borrow();
    s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
}

fn selected_version_from_tls() -> Option<String> {
    SAVES_APP_STATE.with_borrow(|weak| {
        let rc = weak.as_ref()?.upgrade()?;
        let s = rc.borrow();
        s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
    })
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

fn stop_poll_timer() {
    SAVES_STATE.with_borrow_mut(|ss| {
        if let Some(t) = ss.poll_timer.take() {
            t.stop();
        }
    });
}

fn clear_catalog_models(u: &AppWindow) {
    u.set_saves_worlds(ModelRc::new(VecModel::from(Vec::<SaveWorldItem>::new())));
    u.set_saves_backups(ModelRc::new(VecModel::from(Vec::<SaveBackupItem>::new())));
    u.set_saves_warnings(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
}

fn clear_preview_fields(u: &AppWindow) {
    u.set_saves_preview_title(SharedString::default());
    u.set_saves_preview_source(SharedString::default());
    u.set_saves_preview_target(SharedString::default());
    u.set_saves_preview_size(SharedString::default());
    u.set_saves_preview_existing(SharedString::default());
    u.set_saves_preview_shared_note(SharedString::default());
    u.set_saves_preview_preserve_note(SharedString::default());
    u.set_saves_preview_confirm_label(SharedString::from("确认"));
    u.set_saves_preview_overwrite(false);
}

fn clear_progress_fields(u: &AppWindow) {
    u.set_saves_status(SharedString::default());
    u.set_saves_progress(0.0);
    u.set_saves_indeterminate(true);
    u.set_saves_progress_text(SharedString::default());
}

fn reset_saves_dialog_ui(u: &AppWindow) {
    clear_catalog_models(u);
    clear_preview_fields(u);
    clear_progress_fields(u);
    u.set_saves_instance(SharedString::default());
    u.set_saves_phase(SharedString::default());
    u.set_saves_busy(false);
    u.set_saves_cancelling(false);
    u.set_saves_error(SharedString::default());
    u.set_saves_last_result(SharedString::default());
}

fn scope_label(isolated: bool) -> &'static str {
    if isolated {
        "独立"
    } else {
        "共享"
    }
}

/// 公历日期转 1970-01-01 起的整天数（Howard Hinnant 算法）。
#[cfg(windows)]
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// 1970-01-01 起的整天数转公历 `(year, month, day)`。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

#[cfg(windows)]
fn local_offset_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    let local_secs = days_from_civil(i64::from(t.wYear), u32::from(t.wMonth), u32::from(t.wDay))
        * 86_400
        + i64::from(t.wHour) * 3600
        + i64::from(t.wMinute) * 60
        + i64::from(t.wSecond);
    let utc_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let raw = local_secs - utc_secs;
    let rounded = if raw >= 0 {
        ((raw + 450) / 900) * 900
    } else {
        ((raw - 450) / 900) * 900
    };
    rounded.clamp(-12 * 3600, 14 * 3600)
}

fn format_timestamp_with_offset(ms: Option<u64>, offset_secs: i64, utc_suffix: bool) -> String {
    let Some(ms) = ms.filter(|&v| v > 0) else {
        return "未知时间".to_string();
    };
    let secs = (ms / 1000) as i64 + offset_secs;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    if utc_suffix {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02} UTC")
    } else {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
    }
}

fn format_timestamp_ms(ms: Option<u64>) -> String {
    #[cfg(windows)]
    {
        format_timestamp_with_offset(ms, local_offset_secs(), false)
    }
    #[cfg(not(windows))]
    {
        format_timestamp_with_offset(ms, 0, true)
    }
}

fn build_world_items(worlds: &[WorldItem]) -> Vec<SaveWorldItem> {
    worlds
        .iter()
        .map(|w| SaveWorldItem {
            name: SharedString::from(w.name.as_str()),
            size: SharedString::from(human_size(w.bytes)),
            modified: SharedString::from(format_timestamp_ms(w.modified_ms)),
        })
        .collect()
}

fn build_backup_items(backups: &[BackupItem]) -> Vec<SaveBackupItem> {
    backups
        .iter()
        .map(|b| SaveBackupItem {
            backup_id: SharedString::from(b.backup_id.as_str()),
            world_name: SharedString::from(b.world.name.as_str()),
            source: SharedString::from(if b.isolated {
                b.source.clone()
            } else if b.source.is_empty() {
                "共享目录".to_string()
            } else {
                format!("{}（共享）", b.source)
            }),
            scope: SharedString::from(scope_label(b.isolated)),
            size: SharedString::from(human_size(b.world.bytes)),
            created: SharedString::from(format_timestamp_ms(Some(b.created_ms))),
            modified: SharedString::from(format_timestamp_ms(b.world.modified_ms)),
            can_overwrite: b.can_overwrite,
        })
        .collect()
}

fn validate_row_index(raw: i32, len: usize) -> Option<usize> {
    let idx = usize::try_from(raw).ok()?;
    (idx < len).then_some(idx)
}

fn format_outcome_message(
    action: SaveAction,
    source_name: &str,
    target_name: &str,
    outcome: &SaveOutcome,
) -> String {
    let target_path = outcome.target.display().to_string();
    match (action, &outcome.preserved) {
        (SaveAction::Backup(_), _) => {
            format!("已备份世界「{source_name}」至：{target_path}")
        }
        (SaveAction::RestoreCopy(_), _) => {
            format!("已恢复独立副本「{target_name}」至：{target_path}")
        }
        (SaveAction::Overwrite(_), Some(preserved)) => format!(
            "已覆盖世界「{target_name}」→ {target_path}；原世界已永久保留至：{}",
            preserved.display()
        ),
        (SaveAction::Overwrite(_), None) => {
            format!("已覆盖世界「{target_name}」至：{target_path}")
        }
    }
}

fn apply_progress_snapshot(u: &AppWindow, prog: &net::Progress) {
    let cancelling = prog.cancelled();
    let snap = prog.snapshot(0);
    u.set_saves_indeterminate(cancelling || snap.percent.is_none());
    u.set_saves_progress(
        snap.percent
            .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32)
            .unwrap_or(0.0),
    );
    u.set_saves_progress_text(SharedString::from(format_progress_text(&snap, cancelling)));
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
            let still_active = active_saves().is_some_and(|op| op.op_gen == op_gen);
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
    SAVES_STATE.with_borrow_mut(|ss| {
        ss.poll_timer = Some(timer);
    });
}

/// 反向冲突检查：G08 克隆、G03 缺件（含共享 mods 兄弟实例）、G04 删除、
/// G07 更新/撤销/恢复、运行或启动中的游戏（含共享兄弟实例）、安装/资源槽与自更新。
fn reverse_conflict(
    u: &AppWindow,
    game_root: &Path,
    version: &str,
    isolated: bool,
) -> Option<String> {
    // 1. G08 实例克隆 / G10 整合包升级
    if let Some(msg) = super::cloning::busy_message_if_busy(u)
        .or_else(|| super::upgrade::busy_message_if_busy(u))
        .or_else(|| super::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
    {
        return Some(msg);
    }
    // 2. G04 删除
    if u.get_del_busy() {
        return Some("正在备份并删除版本，请等待完成后再管理存档".to_string());
    }
    // 3. G03 缺失文件补全 / 删除（含共享目录兄弟实例）
    let mods_dir = if isolated {
        game_root.join("versions").join(version).join("mods")
    } else {
        game_root.join("mods")
    };
    if let Some(reason) = super::missing::busy_reason_sharing_mods(game_root, version, &mods_dir) {
        return Some(match reason {
            BusyReason::Delete => format!("「{version}」正在删除，无法管理存档"),
            BusyReason::Missing => {
                "当前实例或共享目录正在补全或检测缺失文件，请等待完成或取消后再管理存档"
                    .to_string()
            }
        });
    }
    // 4. G07 Mod 批量更新 / 撤销 / 恢复（覆盖隔离与共享兄弟实例）
    if let Some(msg) = crate::ui::mods::busy_conflict_for_mods(game_root, version, isolated)
        .or_else(|| crate::ui::mods::busy_conflict_for_instance(u, game_root, version))
    {
        return Some(msg);
    }
    if u.get_mod_batch_busy() {
        return Some("正在执行 Mod 批量更新、撤销或恢复，请等待完成后再管理存档".to_string());
    }
    // 5. 正在启动或运行的游戏（共享模式覆盖同游戏根下兄弟实例）
    if let Some(msg) = game_conflict(u, game_root, version, isolated) {
        return Some(msg);
    }
    // 6. 全局安装槽与资源下载槽
    if u.get_install_busy()
        || install_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Some("正在执行安装或修复任务，请等待完成后再管理存档".to_string());
    }
    if u.get_res_dl_busy()
        || res_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Some("正在执行资源下载任务，请等待完成后再管理存档".to_string());
    }
    // 7. 启动器自更新下载或安装中
    if crate::ui::update::is_installing(u) {
        return Some("正在下载或安装启动器更新，请等待完成后再管理存档".to_string());
    }
    None
}

fn game_conflict(u: &AppWindow, game_root: &Path, version: &str, isolated: bool) -> Option<String> {
    let cur_isolated = effective_isolated(version);
    let shared_mode = !isolated || !cur_isolated;
    let same_active_root = path_eq(&paths::game_dir(), game_root);

    if u.get_launching() {
        let gv = u.get_game_ver();
        let sel = u.get_sel_name();
        let hit = gv.is_empty()
            || name_eq(gv.as_str(), version)
            || name_eq(sel.as_str(), version)
            || (shared_mode && same_active_root);
        if hit {
            return Some("游戏正在启动中，请等待或结束后再管理存档".to_string());
        }
    }
    match mc::launch::game_info() {
        Some(info) => {
            let same_ver = name_eq(&info.version, version);
            let ver_dir = game_root.join("versions").join(version);
            let dir_conflict = match mc::launch::last_game_dir() {
                Some(dir) => {
                    path_eq(&dir, &ver_dir)
                        || (shared_mode && path_eq(&dir, game_root))
                        || (same_ver && path_eq(&dir, game_root))
                }
                None => same_ver || shared_mode,
            };
            if dir_conflict {
                return Some(format!(
                    "游戏「{}」正在运行，请先结束游戏后再管理存档",
                    info.version
                ));
            }
        }
        None => {
            if u.get_game_running() {
                let gv = u.get_game_ver();
                let hit = gv.is_empty()
                    || name_eq(gv.as_str(), version)
                    || (shared_mode && same_active_root);
                if hit {
                    return Some("游戏正在运行中，请先结束游戏后再管理存档".to_string());
                }
            }
        }
    }
    None
}

fn run_list_saves(
    game_root: &Path,
    version: &str,
    isolated: bool,
    prog: &net::Progress,
) -> Result<SaveCatalogHandle, SaveError> {
    #[cfg(test)]
    if let Some(hook) = get_test_saves_hook() {
        return (hook.list)(game_root, version, isolated, prog)
            .map(|cat| SaveCatalogHandle::Fake(Arc::new(cat)));
    }
    backend::list_saves(game_root, version, isolated, prog)
        .map(|cat| SaveCatalogHandle::Real(Arc::new(cat)))
}

fn run_plan_save(
    catalog: &SaveCatalogHandle,
    action: SaveAction,
    prog: &net::Progress,
) -> Result<SavePlanHandle, SaveError> {
    match catalog {
        SaveCatalogHandle::Real(real_cat) => backend::plan_save(real_cat.as_ref(), action, prog)
            .map(|plan| SavePlanHandle::Real(Box::new(plan))),
        #[cfg(test)]
        SaveCatalogHandle::Fake(fake_cat) => {
            if let Some(hook) = get_test_saves_hook() {
                (hook.plan)(fake_cat.as_ref(), action, prog).map(SavePlanHandle::Fake)
            } else {
                Err(SaveError::Failed("测试假核心未注册".to_string()))
            }
        }
    }
}

fn run_apply_save(plan: SavePlanHandle, prog: &net::Progress) -> Result<SaveOutcome, SaveError> {
    match plan {
        SavePlanHandle::Real(real_plan) => backend::apply_save(*real_plan, prog),
        #[cfg(test)]
        SavePlanHandle::Fake(fake_plan) => {
            if let Some(hook) = get_test_saves_hook() {
                (hook.apply)(fake_plan, prog)
            } else {
                Err(SaveError::Failed("测试假核心未注册".to_string()))
            }
        }
    }
}

struct SavesWorkerGuard {
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    disarmed: bool,
}

impl SavesWorkerGuard {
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

impl Drop for SavesWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        clear_active(self.op_gen);
        let weak = self.weak.clone();
        let op_gen = self.op_gen;
        let _ = slint::invoke_from_event_loop(move || {
            SAVES_STATE.with_borrow_mut(|ss| {
                if ss.active_op_gen == Some(op_gen) {
                    ss.active_op_gen = None;
                    if let Some(t) = ss.poll_timer.take() {
                        t.stop();
                    }
                }
            });
            let Some(u) = weak.upgrade() else { return };
            if !busy() {
                u.set_saves_busy(false);
                u.set_saves_cancelling(false);
                if matches!(
                    u.get_saves_phase().as_str(),
                    "loading" | "previewing" | "applying"
                ) {
                    clear_progress_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                }
            }
        });
    }
}

fn start_list_saves(u: &AppWindow, req: ListRequest) {
    let op_gen = SAVES_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let prog = net::Progress::new("正在扫描存档与备份…");
    let active = ActiveSavesOp {
        op_gen,
        phase: ActivePhase::Loading,
        version: req.version.clone(),
        prog: prog.clone(),
    };
    if let Err(msg) = try_begin_active(active) {
        toast(u, &msg);
        return;
    }

    let catalog_gen = SAVES_STATE.with_borrow_mut(|ss| {
        ss.catalog_gen = ss.catalog_gen.wrapping_add(1);
        ss.plan_gen = ss.plan_gen.wrapping_add(1);
        ss.catalog = None;
        ss.pending = None;
        ss.active_op_gen = Some(op_gen);
        ss.catalog_gen
    });

    clear_preview_fields(u);
    clear_progress_fields(u);
    u.set_saves_instance(SharedString::from(req.version.as_str()));
    u.set_saves_isolated(req.isolated);
    u.set_saves_busy(true);
    u.set_saves_cancelling(false);
    u.set_saves_phase(SharedString::from("loading"));
    u.set_saves_status(SharedString::from("正在扫描当前范围世界与本游戏根备份…"));
    if !req.keep_error {
        u.set_saves_error(SharedString::default());
    }
    if !req.keep_result {
        u.set_saves_last_result(SharedString::default());
    }
    start_poll_timer(u, op_gen, prog.clone());

    let weak = u.as_weak();
    let game_root_bg = req.game_root;
    let version_bg = req.version;
    let isolated = req.isolated;
    let keep_error = req.keep_error;
    let spawned = std::thread::Builder::new().spawn(move || {
        let mut guard = SavesWorkerGuard::new(weak.clone(), op_gen);
        let res = run_list_saves(&game_root_bg, &version_bg, isolated, &prog);
        let _ = slint::invoke_from_event_loop(move || {
            guard.disarm();
            clear_active(op_gen);
            stop_poll_timer();
            SAVES_STATE.with_borrow_mut(|ss| {
                if ss.active_op_gen == Some(op_gen) {
                    ss.active_op_gen = None;
                }
            });
            let Some(u) = weak.upgrade() else { return };
            u.set_saves_busy(false);
            u.set_saves_cancelling(false);
            clear_progress_fields(&u);

            let cur_sel = selected_version_from_tls();
            let cur_isolated = cur_sel.as_deref().map(effective_isolated);
            let same_context = SAVES_STATE.with_borrow(|ss| ss.catalog_gen == catalog_gen)
                && u.get_show_saves()
                && path_eq(&paths::game_dir(), &game_root_bg)
                && cur_sel.as_deref() == Some(version_bg.as_str())
                && cur_isolated == Some(isolated);

            if !same_context {
                drop(res);
                if u.get_show_saves() {
                    u.set_saves_instance(SharedString::from(cur_sel.as_deref().unwrap_or("")));
                    u.set_saves_isolated(
                        cur_isolated.unwrap_or_else(|| settings::Settings::load().version_isolation),
                    );
                    clear_catalog_models(&u);
                    clear_preview_fields(&u);
                    u.set_saves_last_result(SharedString::default());
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(
                        "当前实例、游戏目录或隔离设置已变更，请刷新列表",
                    ));
                }
                return;
            }

            match res {
                Ok(catalog) => {
                    let worlds = build_world_items(catalog.worlds());
                    let backups = build_backup_items(catalog.backups());
                    let warnings: Vec<SharedString> = catalog
                        .warnings()
                        .iter()
                        .map(|w| SharedString::from(w.as_str()))
                        .collect();
                    u.set_saves_worlds(ModelRc::new(VecModel::from(worlds)));
                    u.set_saves_backups(ModelRc::new(VecModel::from(backups)));
                    u.set_saves_warnings(ModelRc::new(VecModel::from(warnings)));
                    if !keep_error {
                        u.set_saves_error(SharedString::default());
                    }
                    u.set_saves_phase(SharedString::from("idle"));
                    SAVES_STATE.with_borrow_mut(|ss| {
                        if ss.catalog_gen == catalog_gen {
                            ss.catalog = Some(LoadedCatalog {
                                catalog_gen,
                                game_root: game_root_bg,
                                version: version_bg,
                                isolated,
                                catalog,
                            });
                        }
                    });
                }
                Err(SaveError::Cancelled) => {
                    clear_catalog_models(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_status(SharedString::from("已取消扫描存档"));
                    toast(&u, "已取消扫描存档");
                }
                Err(SaveError::Changed(msg)) | Err(SaveError::Busy(msg)) => {
                    clear_catalog_models(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(msg.as_str()));
                    push_log(&u, &format!("[Glaze] 扫描存档未完成（{version_bg}）：{msg}"));
                    toast(&u, &msg);
                }
                Err(SaveError::InvalidBackup(msg)) | Err(SaveError::Failed(msg)) => {
                    clear_catalog_models(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(msg.as_str()));
                    push_log(&u, &format!("[Glaze] 扫描存档失败（{version_bg}）：{msg}"));
                    show_error_brief(&u, format!("读取存档列表失败：{msg}"));
                }
            }
        });
    });

    if let Err(e) = spawned {
        clear_active(op_gen);
        stop_poll_timer();
        SAVES_STATE.with_borrow_mut(|ss| {
            if ss.active_op_gen == Some(op_gen) {
                ss.active_op_gen = None;
            }
        });
        u.set_saves_busy(false);
        u.set_saves_cancelling(false);
        clear_progress_fields(u);
        u.set_saves_phase(SharedString::from("idle"));
        let msg = format!("无法启动存档扫描：{e}");
        u.set_saves_error(SharedString::from(msg.as_str()));
        push_log(u, &format!("[Glaze] {msg}"));
    }
}

fn fill_preview_ui(
    u: &AppWindow,
    plan: &SavePlanHandle,
    isolated: bool,
    backup_provenance: Option<&str>,
) {
    let src = plan.source();
    let src_meta = format!(
        "{}（{} · 修改于 {}）",
        src.name,
        human_size(src.bytes),
        format_timestamp_ms(src.modified_ms)
    );
    let source_text = match backup_provenance {
        Some(prov) => format!("{src_meta} · {prov}"),
        None => src_meta,
    };

    let (title, confirm_label, is_overwrite, target_text, preserve_note) = match plan.action() {
        SaveAction::Backup(_) => (
            "确认备份存档",
            "确认备份",
            false,
            format!("新建备份：{}", plan.target_name()),
            "原世界不会被改动；备份将写入本游戏根的 backups/Glaze 并永久保留，不自动清理。",
        ),
        SaveAction::RestoreCopy(_) => (
            "确认恢复为独立副本",
            "确认恢复副本",
            false,
            format!("新建独立副本：{}", plan.target_name()),
            "不会覆盖现有世界；原备份与现有世界均永久保留至您自行处理，不自动清理。",
        ),
        SaveAction::Overwrite(_) => (
            "确认覆盖当前存档",
            "确认覆盖",
            true,
            format!("覆盖当前世界：{}", plan.target_name()),
            "覆盖前会先将当前同名世界完整备份并校验至安全位置；原件与本次所用备份均永久保留至您自行处理，绝不自动清理。",
        ),
    };

    let existing_text = plan
        .existing()
        .map(|ex| {
            format!(
                "{}（{} · 修改于 {}）",
                ex.name,
                human_size(ex.bytes),
                format_timestamp_ms(ex.modified_ms)
            )
        })
        .unwrap_or_default();

    let shared_note = if isolated {
        ""
    } else {
        "当前为共享存档模式：此操作作用于本游戏根的共享 saves 目录，会影响所有共享该目录的实例。"
    };

    u.set_saves_preview_title(SharedString::from(title));
    u.set_saves_preview_source(SharedString::from(source_text));
    u.set_saves_preview_target(SharedString::from(target_text));
    u.set_saves_preview_size(SharedString::from(human_size(plan.required_bytes())));
    u.set_saves_preview_existing(SharedString::from(existing_text));
    u.set_saves_preview_shared_note(SharedString::from(shared_note));
    u.set_saves_preview_preserve_note(SharedString::from(preserve_note));
    u.set_saves_preview_confirm_label(SharedString::from(confirm_label));
    u.set_saves_preview_overwrite(is_overwrite);
}

fn start_plan_action(
    u: &AppWindow,
    st: &Rc<RefCell<AppState>>,
    raw_idx: i32,
    is_backup: bool,
    overwrite: bool,
) {
    if let Some(msg) = busy_message_if_busy(u) {
        toast(u, &msg);
        return;
    }
    if !u.get_show_saves() {
        return;
    }
    let Some(version) = selected_version(st) else {
        u.set_saves_error(SharedString::from("当前未选中版本，请先选择版本"));
        return;
    };
    let game_root = paths::game_dir();
    let isolated = effective_isolated(&version);

    let lookup = SAVES_STATE.with_borrow(|ss| {
        let loaded = ss.catalog.as_ref()?;
        if loaded.catalog_gen != ss.catalog_gen
            || !path_eq(&loaded.game_root, &game_root)
            || loaded.version != version
            || loaded.isolated != isolated
        {
            return None;
        }
        Some((loaded.catalog_gen, loaded.catalog.clone()))
    });
    let Some((catalog_gen, catalog)) = lookup else {
        u.set_saves_error(SharedString::from("当前存档列表已过期，请刷新后重试"));
        toast(u, "存档列表已过期，请刷新后重试");
        return;
    };

    let (action, backup_provenance) = if is_backup {
        let Some(index) = validate_row_index(raw_idx, catalog.worlds().len()) else {
            toast(u, "无效的存档索引，请刷新列表后重试");
            return;
        };
        (SaveAction::Backup(index), None)
    } else {
        let Some(index) = validate_row_index(raw_idx, catalog.backups().len()) else {
            toast(u, "无效的备份索引，请刷新列表后重试");
            return;
        };
        let b = &catalog.backups()[index];
        if overwrite && !b.can_overwrite {
            let msg = "该备份不属于当前范围或同名世界不存在，仅支持恢复为独立副本";
            u.set_saves_error(SharedString::from(msg));
            toast(u, msg);
            return;
        }
        let prov = format!(
            "来自 {}（{} · 备份于 {}）",
            if b.source.is_empty() {
                "共享目录"
            } else {
                b.source.as_str()
            },
            scope_label(b.isolated),
            format_timestamp_ms(Some(b.created_ms))
        );
        let act = if overwrite {
            SaveAction::Overwrite(index)
        } else {
            SaveAction::RestoreCopy(index)
        };
        (act, Some(prov))
    };

    if let Some(msg) = reverse_conflict(u, &game_root, &version, isolated) {
        u.set_saves_error(SharedString::from(msg.as_str()));
        toast(u, &msg);
        return;
    }

    let op_gen = SAVES_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let prog = net::Progress::new("正在生成存档操作预览…");
    let active = ActiveSavesOp {
        op_gen,
        phase: ActivePhase::Previewing,
        version: version.clone(),
        prog: prog.clone(),
    };
    if let Err(msg) = try_begin_active(active) {
        toast(u, &msg);
        return;
    }

    let plan_gen = SAVES_STATE.with_borrow_mut(|ss| {
        ss.plan_gen = ss.plan_gen.wrapping_add(1);
        ss.pending = None;
        ss.active_op_gen = Some(op_gen);
        ss.plan_gen
    });

    clear_preview_fields(u);
    clear_progress_fields(u);
    u.set_saves_busy(true);
    u.set_saves_cancelling(false);
    u.set_saves_phase(SharedString::from("previewing"));
    u.set_saves_error(SharedString::default());
    u.set_saves_status(SharedString::from("正在校验文件摘要与所需空间…"));
    start_poll_timer(u, op_gen, prog.clone());

    let weak = u.as_weak();
    let game_root_bg = game_root.clone();
    let version_bg = version.clone();
    let spawned = std::thread::Builder::new().spawn(move || {
        let mut guard = SavesWorkerGuard::new(weak.clone(), op_gen);
        let res = run_plan_save(&catalog, action, &prog);
        let _ = slint::invoke_from_event_loop(move || {
            guard.disarm();
            clear_active(op_gen);
            stop_poll_timer();
            SAVES_STATE.with_borrow_mut(|ss| {
                if ss.active_op_gen == Some(op_gen) {
                    ss.active_op_gen = None;
                }
            });
            let Some(u) = weak.upgrade() else { return };
            u.set_saves_busy(false);
            u.set_saves_cancelling(false);
            clear_progress_fields(&u);

            let cur_sel = selected_version_from_tls();
            let cur_isolated = cur_sel.as_deref().map(effective_isolated);
            let same_context = SAVES_STATE.with_borrow(|ss| {
                ss.plan_gen == plan_gen && ss.catalog_gen == catalog_gen
            }) && u.get_show_saves()
                && path_eq(&paths::game_dir(), &game_root_bg)
                && cur_sel.as_deref() == Some(version_bg.as_str())
                && cur_isolated == Some(isolated);

            if !same_context {
                drop(res);
                if u.get_show_saves() {
                    u.set_saves_instance(SharedString::from(cur_sel.as_deref().unwrap_or("")));
                    u.set_saves_isolated(
                        cur_isolated.unwrap_or_else(|| settings::Settings::load().version_isolation),
                    );
                    clear_catalog_models(&u);
                    clear_preview_fields(&u);
                    u.set_saves_last_result(SharedString::default());
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(
                        "当前实例、游戏目录或隔离设置已变更，旧预览已失效，请刷新列表",
                    ));
                }
                return;
            }

            match res {
                Ok(plan) => {
                    fill_preview_ui(&u, &plan, isolated, backup_provenance.as_deref());
                    u.set_saves_error(SharedString::default());
                    u.set_saves_phase(SharedString::from("ready"));
                    SAVES_STATE.with_borrow_mut(|ss| {
                        if ss.plan_gen == plan_gen && ss.catalog_gen == catalog_gen {
                            ss.pending = Some(PendingSave {
                                plan_gen,
                                game_root: game_root_bg,
                                version: version_bg,
                                isolated,
                                plan,
                            });
                        }
                    });
                }
                Err(SaveError::Cancelled) => {
                    clear_preview_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_status(SharedString::from("已取消预览"));
                    toast(&u, "已取消存档预览");
                }
                Err(SaveError::Changed(msg)) => {
                    clear_preview_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    let text = format!("存档或备份已变化（{msg}），旧计划已失效，正在刷新列表");
                    u.set_saves_error(SharedString::from(text.as_str()));
                    push_log(&u, &format!("[Glaze] 存档预览发现变化：{msg}"));
                    toast(&u, "存档内容已变化，正在刷新列表");
                    start_list_saves(
                        &u,
                        ListRequest {
                            game_root: game_root_bg,
                            version: version_bg,
                            isolated,
                            keep_error: true,
                            keep_result: false,
                        },
                    );
                }
                Err(SaveError::Busy(msg)) => {
                    clear_preview_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(msg.as_str()));
                    push_log(&u, &format!("[Glaze] 存档预览受阻（占用）：{msg}"));
                    toast(&u, &msg);
                }
                Err(SaveError::InvalidBackup(msg)) => {
                    clear_preview_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(msg.as_str()));
                    push_log(&u, &format!("[Glaze] 存档备份校验失败：{msg}"));
                    show_error_brief(&u, format!("备份校验失败：{msg}"));
                }
                Err(SaveError::Failed(msg)) => {
                    clear_preview_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));
                    u.set_saves_error(SharedString::from(msg.as_str()));
                    push_log(&u, &format!("[Glaze] 存档预览失败：{msg}"));
                    show_error_brief(&u, format!("存档预览失败：{msg}"));
                }
            }
        });
    });

    if let Err(e) = spawned {
        clear_active(op_gen);
        stop_poll_timer();
        SAVES_STATE.with_borrow_mut(|ss| {
            if ss.active_op_gen == Some(op_gen) {
                ss.active_op_gen = None;
            }
        });
        u.set_saves_busy(false);
        u.set_saves_cancelling(false);
        clear_preview_fields(u);
        clear_progress_fields(u);
        u.set_saves_phase(SharedString::from("idle"));
        let msg = format!("无法启动存档预览：{e}");
        u.set_saves_error(SharedString::from(msg.as_str()));
        push_log(u, &format!("[Glaze] {msg}"));
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    SAVES_APP_STATE.set(Some(Rc::downgrade(&state)));

    // 1. 打开存档管理弹窗并加载当前范围世界与本根备份
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_saves(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(version) = selected_version(&st) else {
                toast(&u, "先在左边选一个版本");
                return;
            };
            let game_root = paths::game_dir();
            let isolated = effective_isolated(&version);
            if let Some(msg) = reverse_conflict(&u, &game_root, &version, isolated) {
                toast(&u, &msg);
                return;
            }
            reset_saves_dialog_ui(&u);
            u.set_show_saves(true);
            start_list_saves(
                &u,
                ListRequest {
                    game_root,
                    version,
                    isolated,
                    keep_error: false,
                    keep_result: false,
                },
            );
        });
    }

    // 2. 刷新列表
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_refresh_saves(move || {
            let Some(u) = u.upgrade() else { return };
            if !u.get_show_saves() {
                return;
            }
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(version) = selected_version(&st) else {
                u.set_saves_error(SharedString::from("当前未选中版本，请先选择版本"));
                return;
            };
            let game_root = paths::game_dir();
            let isolated = effective_isolated(&version);
            if let Some(msg) = reverse_conflict(&u, &game_root, &version, isolated) {
                u.set_saves_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }
            start_list_saves(
                &u,
                ListRequest {
                    game_root,
                    version,
                    isolated,
                    keep_error: false,
                    keep_result: false,
                },
            );
        });
    }

    // 3. 备份单世界（按原始世界列表索引预览）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_backup_save(move |idx| {
            let Some(u) = u.upgrade() else { return };
            start_plan_action(&u, &st, idx, true, false);
        });
    }

    // 4. 恢复备份（false = 自动命名独立副本，true = 覆盖当前同名世界）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_restore_save(move |idx, overwrite| {
            let Some(u) = u.upgrade() else { return };
            start_plan_action(&u, &st, idx, false, overwrite);
        });
    }

    // 5. 确认执行：一次消费计划、重核上下文与互斥、后台提交并刷新
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_confirm_save(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            if !u.get_show_saves() || u.get_saves_phase().as_str() != "ready" {
                toast(&u, "请先选择需要执行的存档操作");
                return;
            }

            let (current_plan_gen, pending) =
                SAVES_STATE.with_borrow_mut(|ss| (ss.plan_gen, ss.pending.take()));
            let Some(pending) = pending else {
                clear_preview_fields(&u);
                u.set_saves_phase(SharedString::from("idle"));
                toast(&u, "存档操作计划已失效，请重新选择");
                return;
            };

            let cur_root = paths::game_dir();
            let cur_sel = selected_version(&st);
            let cur_isolated = cur_sel.as_deref().map(effective_isolated);
            let context_ok = pending.plan_gen == current_plan_gen
                && path_eq(&pending.game_root, &cur_root)
                && cur_sel.as_deref() == Some(pending.version.as_str())
                && cur_isolated == Some(pending.isolated);

            if !context_ok {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_saves_phase(SharedString::from("idle"));
                u.set_saves_error(SharedString::from(
                    "当前实例、游戏目录或隔离设置已变更，旧计划已失效，正在刷新列表",
                ));
                toast(&u, "上下文已变更，旧计划已失效");
                if let Some(ver) = cur_sel {
                    let iso = cur_isolated.unwrap_or_else(|| effective_isolated(&ver));
                    if reverse_conflict(&u, &cur_root, &ver, iso).is_none() {
                        start_list_saves(
                            &u,
                            ListRequest {
                                game_root: cur_root,
                                version: ver,
                                isolated: iso,
                                keep_error: true,
                                keep_result: false,
                            },
                        );
                    }
                }
                return;
            }

            let version = pending.version;
            let isolated = pending.isolated;
            if let Some(msg) = reverse_conflict(&u, &cur_root, &version, isolated) {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_saves_phase(SharedString::from("idle"));
                u.set_saves_error(SharedString::from(msg.as_str()));
                toast(&u, &msg);
                return;
            }

            let action = pending.plan.action();
            let source_name = pending.plan.source().name.clone();
            let target_name = pending.plan.target_name().to_owned();

            let op_gen = SAVES_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let prog = net::Progress::new("正在执行存档操作…");
            let active = ActiveSavesOp {
                op_gen,
                phase: ActivePhase::Applying,
                version: version.clone(),
                prog: prog.clone(),
            };
            if let Err(msg) = try_begin_active(active) {
                drop(pending.plan);
                clear_preview_fields(&u);
                u.set_saves_phase(SharedString::from("idle"));
                toast(&u, &msg);
                return;
            }

            let apply_gen = SAVES_STATE.with_borrow_mut(|ss| {
                ss.plan_gen = ss.plan_gen.wrapping_add(1);
                ss.active_op_gen = Some(op_gen);
                ss.plan_gen
            });

            clear_preview_fields(&u);
            clear_progress_fields(&u);
            u.set_saves_busy(true);
            u.set_saves_cancelling(false);
            u.set_saves_phase(SharedString::from("applying"));
            u.set_saves_error(SharedString::default());
            u.set_saves_status(SharedString::from(match action {
                SaveAction::Backup(_) => format!("正在备份「{source_name}」，请勿关闭启动器…"),
                SaveAction::RestoreCopy(_) => {
                    format!("正在恢复独立副本「{target_name}」，请勿关闭启动器…")
                }
                SaveAction::Overwrite(_) => {
                    format!("正在备份原世界并覆盖「{target_name}」，请勿关闭启动器…")
                }
            }));
            start_poll_timer(&u, op_gen, prog.clone());
            push_log(
                &u,
                &format!("[Glaze] 开始存档操作：{action:?}（{source_name} -> {target_name}）"),
            );

            let weak = u.as_weak();
            let game_root_bg = cur_root;
            let version_bg = version;
            let plan = pending.plan;
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = SavesWorkerGuard::new(weak.clone(), op_gen);
                let res = run_apply_save(plan, &prog);
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    clear_active(op_gen);
                    stop_poll_timer();
                    SAVES_STATE.with_borrow_mut(|ss| {
                        if ss.active_op_gen == Some(op_gen) {
                            ss.active_op_gen = None;
                        }
                    });
                    let Some(u) = weak.upgrade() else { return };
                    u.set_saves_busy(false);
                    u.set_saves_cancelling(false);
                    clear_progress_fields(&u);
                    u.set_saves_phase(SharedString::from("idle"));

                    let cur_sel = selected_version_from_tls();
                    let cur_isolated = cur_sel.as_deref().map(effective_isolated);
                    let same_context = SAVES_STATE.with_borrow(|ss| ss.plan_gen == apply_gen)
                        && u.get_show_saves()
                        && path_eq(&paths::game_dir(), &game_root_bg)
                        && cur_sel.as_deref() == Some(version_bg.as_str())
                        && cur_isolated == Some(isolated);

                    if !same_context {
                        if u.get_show_saves() {
                            u.set_saves_instance(SharedString::from(
                                cur_sel.as_deref().unwrap_or(""),
                            ));
                            u.set_saves_isolated(
                                cur_isolated
                                    .unwrap_or_else(|| settings::Settings::load().version_isolation),
                            );
                            clear_catalog_models(&u);
                            clear_preview_fields(&u);
                            u.set_saves_last_result(SharedString::default());
                        }
                        match res {
                            Ok(outcome) => {
                                let msg = format_outcome_message(
                                    action,
                                    &source_name,
                                    &target_name,
                                    &outcome,
                                );
                                push_log(&u, &format!("[Glaze] 原实例「{version_bg}」{msg}"));
                            }
                            Err(SaveError::Cancelled) => {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] 原实例「{version_bg}」已取消存档操作：{source_name} -> {target_name}"
                                    ),
                                );
                            }
                            Err(SaveError::Changed(msg)) => {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] 原实例「{version_bg}」存档操作中止（内容变化）：{msg}"
                                    ),
                                );
                            }
                            Err(SaveError::Busy(msg)) => {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] 原实例「{version_bg}」存档操作受阻（占用）：{msg}"
                                    ),
                                );
                            }
                            Err(SaveError::InvalidBackup(msg)) => {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] 原实例「{version_bg}」存档操作备份校验失败：{msg}"
                                    ),
                                );
                                show_error_brief(
                                    &u,
                                    format!("原实例「{version_bg}」备份校验失败：{msg}"),
                                );
                            }
                            Err(SaveError::Failed(msg)) => {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] 原实例「{version_bg}」存档操作失败：{msg}"
                                    ),
                                );
                                show_error_brief(
                                    &u,
                                    format!("原实例「{version_bg}」存档操作失败：{msg}"),
                                );
                            }
                        }
                        return;
                    }

                    match res {
                        Ok(outcome) => {
                            let msg = format_outcome_message(
                                action,
                                &source_name,
                                &target_name,
                                &outcome,
                            );
                            push_log(&u, &format!("[Glaze] 实例「{version_bg}」{msg}"));
                            u.set_saves_error(SharedString::default());
                            u.set_saves_last_result(SharedString::from(msg.as_str()));
                            toast(&u, &msg);
                            if reverse_conflict(&u, &game_root_bg, &version_bg, isolated).is_none()
                            {
                                start_list_saves(
                                    &u,
                                    ListRequest {
                                        game_root: game_root_bg,
                                        version: version_bg,
                                        isolated,
                                        keep_error: false,
                                        keep_result: true,
                                    },
                                );
                            }
                        }
                        Err(SaveError::Cancelled) => {
                            push_log(
                                &u,
                                &format!("[Glaze] 实例「{version_bg}」已取消存档操作：{source_name} -> {target_name}"),
                            );
                            u.set_saves_status(SharedString::from("已取消存档操作"));
                            toast(&u, "已取消存档操作");
                        }
                        Err(SaveError::Changed(msg)) => {
                            let text =
                                format!("存档或备份内容已变化（{msg}），旧计划已失效，正在刷新列表");
                            push_log(&u, &format!("[Glaze] 实例「{version_bg}」存档操作中止（内容变化）：{msg}"));
                            u.set_saves_error(SharedString::from(text.as_str()));
                            toast(&u, "存档内容已变化，正在刷新列表");
                            if reverse_conflict(&u, &game_root_bg, &version_bg, isolated).is_none()
                            {
                                start_list_saves(
                                    &u,
                                    ListRequest {
                                        game_root: game_root_bg,
                                        version: version_bg,
                                        isolated,
                                        keep_error: true,
                                        keep_result: false,
                                    },
                                );
                            }
                        }
                        Err(SaveError::Busy(msg)) => {
                            push_log(&u, &format!("[Glaze] 实例「{version_bg}」存档操作受阻（占用）：{msg}"));
                            u.set_saves_error(SharedString::from(msg.as_str()));
                            toast(&u, &msg);
                        }
                        Err(SaveError::InvalidBackup(msg)) => {
                            push_log(&u, &format!("[Glaze] 实例「{version_bg}」存档操作备份校验失败：{msg}"));
                            u.set_saves_error(SharedString::from(msg.as_str()));
                            show_error_brief(&u, format!("备份校验失败：{msg}"));
                        }
                        Err(SaveError::Failed(msg)) => {
                            // 失败信息可能包含回滚受阻时的保留原件路径，必须原样展示，绝不截断或吞掉
                            push_log(&u, &format!("[Glaze] 实例「{version_bg}」存档操作失败：{msg}"));
                            u.set_saves_error(SharedString::from(msg.as_str()));
                            show_error_brief(&u, format!("存档操作失败：{msg}"));
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                clear_active(op_gen);
                stop_poll_timer();
                SAVES_STATE.with_borrow_mut(|ss| {
                    if ss.active_op_gen == Some(op_gen) {
                        ss.active_op_gen = None;
                    }
                });
                u.set_saves_busy(false);
                u.set_saves_cancelling(false);
                clear_progress_fields(&u);
                u.set_saves_phase(SharedString::from("idle"));
                let msg = format!("启动存档操作失败：{e}");
                u.set_saves_error(SharedString::from(msg.as_str()));
                show_error_brief(&u, msg);
            }
        });
    }

    // 6. 取消：忙态时向当前工作线程发 cancel 并等待收尾；就绪态时丢弃计划返回列表
    {
        let u = ui.as_weak();
        ui.on_cancel_save(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(op) = active_saves() {
                if u.get_saves_cancelling() {
                    return;
                }
                op.prog.cancel.store(true, Ordering::Relaxed);
                op.prog.set_label("正在取消…");
                u.set_saves_cancelling(true);
                u.set_saves_indeterminate(true);
                u.set_saves_progress_text(SharedString::from("正在取消…"));
                u.set_saves_status(SharedString::from("正在取消，等待后台收尾…"));
                toast(&u, "正在取消存档操作…");
                return;
            }
            if u.get_saves_busy() {
                return;
            }
            SAVES_STATE.with_borrow_mut(|ss| {
                ss.plan_gen = ss.plan_gen.wrapping_add(1);
                ss.pending = None;
            });
            clear_preview_fields(&u);
            if u.get_saves_phase().as_str() == "ready" {
                u.set_saves_phase(SharedString::from("idle"));
            }
        });
    }

    // 7. 关闭弹窗（忙态阻断关闭）
    {
        let u = ui.as_weak();
        ui.on_close_saves(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = busy_message_if_busy(&u) {
                toast(&u, &msg);
                return;
            }
            SAVES_STATE.with_borrow_mut(|ss| {
                ss.catalog_gen = ss.catalog_gen.wrapping_add(1);
                ss.plan_gen = ss.plan_gen.wrapping_add(1);
                ss.catalog = None;
                ss.pending = None;
                if let Some(t) = ss.poll_timer.take() {
                    t.stop();
                }
            });
            reset_saves_dialog_ui(&u);
            u.set_show_saves(false);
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

    struct SavesHookGuard;

    impl SavesHookGuard {
        fn set(hooks: TestSavesHooks) -> Self {
            *TEST_SAVES_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(hooks);
            Self
        }
    }

    impl Drop for SavesHookGuard {
        fn drop(&mut self) {
            *TEST_SAVES_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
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

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:GLAZE_TEST_LINK -Target $env:GLAZE_TEST_TARGET | Out-Null",
            ])
            .env("GLAZE_TEST_LINK", link)
            .env("GLAZE_TEST_TARGET", target)
            .status()
            .expect("创建测试联接点");
        assert!(status.success(), "创建测试联接点失败：{link:?}");
        assert!(std::fs::symlink_metadata(link).is_ok());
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
        std::fs::create_dir_all(vdir.join("saves").join("WorldAlpha").join("region")).unwrap();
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
            vdir.join("saves").join("WorldAlpha").join("level.dat"),
            b"world-alpha-v1",
        )
        .unwrap();
        std::fs::write(
            vdir.join("saves")
                .join("WorldAlpha")
                .join("region")
                .join("r.0.0.mca"),
            b"region-bytes-v1",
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

    fn worlds_list(ui: &AppWindow) -> Vec<SaveWorldItem> {
        let model = ui.get_saves_worlds();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn backups_list(ui: &AppWindow) -> Vec<SaveBackupItem> {
        let model = ui.get_saves_backups();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn sample_fake_catalog(can_overwrite: bool) -> FakeSaveCatalog {
        FakeSaveCatalog {
            worlds: vec![WorldItem {
                name: "WorldAlpha".into(),
                bytes: 2048,
                modified_ms: Some(1_700_000_000_000),
            }],
            backups: vec![BackupItem {
                backup_id: "bk-001".into(),
                source: "InstSrc".into(),
                isolated: true,
                created_ms: 1_700_000_100_000,
                world: WorldItem {
                    name: "WorldAlpha".into(),
                    bytes: 2048,
                    modified_ms: Some(1_700_000_000_000),
                },
                can_overwrite,
            }],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn validate_row_index_rejects_negative_and_oob() {
        assert_eq!(validate_row_index(-1, 3), None);
        assert_eq!(validate_row_index(i32::MIN, 3), None);
        assert_eq!(validate_row_index(3, 3), None);
        assert_eq!(validate_row_index(0, 0), None);
        assert_eq!(validate_row_index(0, 3), Some(0));
        assert_eq!(validate_row_index(2, 3), Some(2));
    }

    #[test]
    fn format_timestamp_and_outcome_message_preserve_full_paths() {
        assert_eq!(format_timestamp_with_offset(None, 0, true), "未知时间");
        assert_eq!(format_timestamp_with_offset(Some(0), 0, true), "未知时间");
        assert_eq!(
            format_timestamp_with_offset(Some(1_700_000_000_000), 8 * 3600, false),
            "2023-11-15 06:13"
        );
        let outcome = SaveOutcome {
            target: PathBuf::from(r"D:\Root\saves\WorldAlpha"),
            preserved: Some(PathBuf::from(
                r"D:\Root\backups\Glaze\bk-preserve\saves\WorldAlpha",
            )),
        };
        let msg = format_outcome_message(
            SaveAction::Overwrite(0),
            "WorldAlpha",
            "WorldAlpha",
            &outcome,
        );
        assert!(msg.contains(r"D:\Root\saves\WorldAlpha"));
        assert!(msg.contains(r"D:\Root\backups\Glaze\bk-preserve\saves\WorldAlpha"));
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证 G09 存档管理全流程与双向互斥"]
    fn save_manager_callbacks() {
        reset_test_state();
        super::super::cloning::reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-saves-callbacks-{}", uuid::Uuid::new_v4()));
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
        super::super::cloning::bind(&ui, state.clone());
        bind(&ui, state.clone());
        crate::ui::mods::bind(&ui);
        crate::ui::downloads::bind(&ui);
        crate::ui::shell::bind(&ui, state.clone());
        crate::ui::install::bind(&ui, state.clone());

        {
            let weak = ui.as_weak();
            let st = state.clone();
            ui.on_rescan(move || {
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

        // ===== 1. 真实后端：首页打开 -> 非法索引拦截 -> 备份预览与取消 -> 确认备份 -> 恢复副本 -> 覆盖确认 -> 刷新 =====
        ui.invoke_open_saves();
        assert!(ui.get_show_saves());
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "idle",
            Duration::from_secs(15),
            "隔离模式真实扫描存档超时",
        );
        assert!(ui.get_saves_isolated());
        assert_eq!(ui.get_saves_instance().as_str(), "InstSrc");
        let wlist = worlds_list(&ui);
        assert_eq!(wlist.len(), 1);
        assert_eq!(wlist[0].name.as_str(), "WorldAlpha");
        assert!(!wlist[0].size.is_empty());
        assert!(!wlist[0].modified.is_empty());
        assert!(backups_list(&ui).is_empty());

        // 拒绝负数与越界索引
        ui.invoke_backup_save(-1);
        assert!(!ui.get_saves_busy());
        assert_eq!(ui.get_saves_phase().as_str(), "idle");
        ui.invoke_backup_save(99);
        assert!(!ui.get_saves_busy());
        ui.invoke_restore_save(-1, false);
        assert!(!ui.get_saves_busy());
        ui.invoke_restore_save(99, true);
        assert!(!ui.get_saves_busy());

        // 备份预览 + 取消预览（等待确认期间不占锁）
        ui.invoke_backup_save(0);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "真实备份预览超时",
        );
        assert!(!busy(), "等待用户确认期间不得占锁");
        assert!(!ui.get_saves_preview_overwrite());
        assert!(ui.get_saves_preview_source().contains("WorldAlpha"));
        assert!(!ui.get_saves_preview_size().is_empty());
        assert!(!ui.get_saves_preview_preserve_note().is_empty());

        ui.invoke_cancel_save();
        assert_eq!(ui.get_saves_phase().as_str(), "idle");
        assert!(ui.get_show_saves());

        // 确认备份 + 自动刷新列出新备份
        ui.invoke_backup_save(0);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "第二次真实备份预览超时",
        );
        ui.invoke_confirm_save();
        wait_until(
            &ui,
            |u| {
                !u.get_saves_busy()
                    && u.get_saves_phase().as_str() == "idle"
                    && u.get_saves_backups().row_count() >= 1
            },
            Duration::from_secs(20),
            "真实备份确认并自动刷新超时",
        );
        assert!(!busy());
        assert!(
            ui.get_saves_last_result().contains("backups"),
            "备份成功后必须显示产物路径，实际={}",
            ui.get_saves_last_result()
        );
        let blist = backups_list(&ui);
        assert_eq!(blist.len(), 1);
        assert_eq!(blist[0].world_name.as_str(), "WorldAlpha");
        assert!(blist[0].can_overwrite);

        // 恢复为独立副本（默认选项）
        ui.invoke_restore_save(0, false);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "恢复副本预览超时",
        );
        assert!(!ui.get_saves_preview_overwrite());
        assert!(ui.get_saves_preview_target().contains("副本"));
        ui.invoke_confirm_save();
        wait_until(
            &ui,
            |u| {
                !u.get_saves_busy()
                    && u.get_saves_phase().as_str() == "idle"
                    && u.get_saves_worlds().row_count() >= 2
            },
            Duration::from_secs(20),
            "恢复副本提交并刷新超时",
        );
        let wlist_after_copy = worlds_list(&ui);
        assert!(
            wlist_after_copy
                .iter()
                .any(|w| w.name.as_str().contains("WorldAlpha") && w.name.as_str().contains("副本")),
            "应存在自动命名的独立副本"
        );

        // 修改原世界后执行覆盖（独立预览确认 + 保留原件路径）
        std::fs::write(
            game_root_a
                .join("versions")
                .join("InstSrc")
                .join("saves")
                .join("WorldAlpha")
                .join("level.dat"),
            b"world-alpha-v2-modified",
        )
        .unwrap();
        ui.invoke_refresh_saves();
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "idle",
            Duration::from_secs(15),
            "手动刷新超时",
        );
        let overwrite_idx = backups_list(&ui)
            .iter()
            .position(|b| b.world_name.as_str() == "WorldAlpha" && b.can_overwrite)
            .expect("应存在可覆盖的 WorldAlpha 备份") as i32;
        ui.invoke_restore_save(overwrite_idx, true);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "覆盖预览超时",
        );
        assert!(ui.get_saves_preview_overwrite());
        assert!(ui.get_saves_preview_existing().contains("WorldAlpha"));
        assert!(ui.get_saves_preview_preserve_note().contains("永久保留"));
        ui.invoke_confirm_save();
        wait_until(
            &ui,
            |u| {
                !u.get_saves_busy()
                    && u.get_saves_phase().as_str() == "idle"
                    && u.get_saves_backups().row_count() >= 2
            },
            Duration::from_secs(20),
            "覆盖提交并刷新超时",
        );
        assert!(
            ui.get_saves_last_result().contains("原世界已永久保留至"),
            "覆盖成功后必须显示原件保留路径，实际={}",
            ui.get_saves_last_result()
        );
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("versions")
                    .join("InstSrc")
                    .join("saves")
                    .join("WorldAlpha")
                    .join("level.dat")
            )
            .unwrap(),
            b"world-alpha-v1"
        );
        ui.invoke_close_saves();
        assert!(!ui.get_show_saves());

        // ===== 2. 真实后端：共享模式展示共享影响，跨范围备份禁止覆盖但允许恢复副本 =====
        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        std::fs::create_dir_all(game_root_a.join("saves").join("SharedWorld")).unwrap();
        std::fs::write(
            game_root_a
                .join("saves")
                .join("SharedWorld")
                .join("level.dat"),
            b"shared-world-bytes",
        )
        .unwrap();

        ui.invoke_open_saves();
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "idle",
            Duration::from_secs(15),
            "共享模式扫描超时",
        );
        assert!(!ui.get_saves_isolated());
        assert!(worlds_list(&ui)
            .iter()
            .any(|w| w.name.as_str() == "SharedWorld"));
        let iso_bk_idx = backups_list(&ui)
            .iter()
            .position(|b| !b.can_overwrite)
            .expect("共享模式下独立备份必须标记 can_overwrite=false") as i32;
        clear_toast(&ui);
        ui.invoke_restore_save(iso_bk_idx, true);
        assert!(!ui.get_saves_busy());
        assert_ne!(ui.get_saves_phase().as_str(), "ready");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("独立副本"));

        ui.invoke_restore_save(iso_bk_idx, false);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "共享模式恢复隔离备份副本预览超时",
        );
        assert!(
            !ui.get_saves_preview_shared_note().is_empty(),
            "共享模式预览必须显示共享目录影响说明"
        );
        ui.invoke_confirm_save();
        wait_until(
            &ui,
            |u| {
                !u.get_saves_busy()
                    && u.get_saves_phase().as_str() == "idle"
                    && u.get_saves_worlds().row_count() >= 2
            },
            Duration::from_secs(20),
            "共享模式恢复隔离备份副本提交并刷新超时",
        );
        let restored_iso_name = worlds_list(&ui)
            .into_iter()
            .find(|w| w.name.as_str() != "SharedWorld" && w.name.as_str().contains("WorldAlpha"))
            .expect("共享根目录应出现由隔离备份恢复的独立副本")
            .name
            .to_string();
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("saves")
                    .join(&restored_iso_name)
                    .join("region")
                    .join("r.0.0.mca")
            )
            .unwrap(),
            b"region-bytes-v1"
        );
        assert!(
            game_root_a
                .join("saves")
                .join(&restored_iso_name)
                .join("level.dat")
                .is_file(),
            "共享副本 level.dat 必须完整恢复"
        );
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("saves")
                    .join("SharedWorld")
                    .join("level.dat")
            )
            .unwrap(),
            b"shared-world-bytes"
        );
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("versions")
                    .join("InstSrc")
                    .join("saves")
                    .join("WorldAlpha")
                    .join("level.dat")
            )
            .unwrap(),
            b"world-alpha-v1"
        );

        // 共享模式备份 SharedWorld 并真正恢复为独立副本，核对共享根与独立实例数据均完整
        let shared_world_idx = worlds_list(&ui)
            .iter()
            .position(|w| w.name.as_str() == "SharedWorld")
            .expect("应列出 SharedWorld") as i32;
        ui.invoke_backup_save(shared_world_idx);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "共享世界备份预览超时",
        );
        assert!(!ui.get_saves_preview_shared_note().is_empty());
        ui.invoke_confirm_save();
        wait_until(
            &ui,
            |u| {
                !u.get_saves_busy()
                    && u.get_saves_phase().as_str() == "idle"
                    && backups_list(u)
                        .iter()
                        .any(|b| b.world_name.as_str() == "SharedWorld")
            },
            Duration::from_secs(20),
            "共享世界备份并刷新超时",
        );
        let shared_bk_idx = backups_list(&ui)
            .iter()
            .position(|b| b.world_name.as_str() == "SharedWorld" && b.can_overwrite)
            .expect("共享世界备份在共享模式下应标记 can_overwrite=true") as i32;
        ui.invoke_restore_save(shared_bk_idx, false);
        wait_until(
            &ui,
            |u| !u.get_saves_busy() && u.get_saves_phase().as_str() == "ready",
            Duration::from_secs(15),
            "共享世界恢复副本预览超时",
        );
        ui.invoke_confirm_save();
        wait_until(
            &ui,
            |u| {
                !u.get_saves_busy()
                    && u.get_saves_phase().as_str() == "idle"
                    && worlds_list(u).iter().any(|w| {
                        w.name.as_str() != "SharedWorld" && w.name.as_str().contains("SharedWorld")
                    })
            },
            Duration::from_secs(20),
            "共享世界恢复副本并刷新超时",
        );
        let restored_shared_name = worlds_list(&ui)
            .into_iter()
            .find(|w| w.name.as_str() != "SharedWorld" && w.name.as_str().contains("SharedWorld"))
            .expect("共享根目录应出现 SharedWorld 副本")
            .name
            .to_string();
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("saves")
                    .join(&restored_shared_name)
                    .join("level.dat")
            )
            .unwrap(),
            b"shared-world-bytes"
        );
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("saves")
                    .join("SharedWorld")
                    .join("level.dat")
            )
            .unwrap(),
            b"shared-world-bytes"
        );
        assert_eq!(
            std::fs::read(
                game_root_a
                    .join("versions")
                    .join("InstSrc")
                    .join("saves")
                    .join("WorldAlpha")
                    .join("level.dat")
            )
            .unwrap(),
            b"world-alpha-v1"
        );
        ui.invoke_close_saves();

        ui.set_cfg_isolation(true);
        ui.invoke_cfg_changed();
        ui.invoke_select_version("InstSrc".into());

        // 2b. 非忙态下 open-dir(4) 也不得创建缺失 saves 目录，且父目录为 junction 时拒绝打开并不向外创建 saves
        create_test_instance(&game_root_a, "InstNoSaves");
        std::fs::remove_dir_all(game_root_a.join("versions").join("InstNoSaves").join("saves"))
            .unwrap();
        {
            let old_sel_name = ui.get_sel_name();
            clear_toast(&ui);
            ui.set_sel_name("InstNoSaves".into());
            ui.invoke_open_dir(4);
            assert!(
                !game_root_a
                    .join("versions")
                    .join("InstNoSaves")
                    .join("saves")
                    .exists(),
                "缺失 saves 目录时 open-dir(4) 不得自动创建"
            );
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档目录"));
            ui.set_sel_name(old_sel_name);
        }
        #[cfg(windows)]
        {
            let ext_target = root.join("external-junction-target");
            std::fs::create_dir_all(&ext_target).unwrap();
            let junction_ver = game_root_a.join("versions").join("InstJunction");
            create_junction(&junction_ver, &ext_target);

            let old_sel_name = ui.get_sel_name();
            clear_toast(&ui);
            ui.set_sel_name("InstJunction".into());
            ui.invoke_open_dir(4);
            assert!(
                !ext_target.join("saves").exists(),
                "父目录为 junction 且缺失 saves 时 open-dir(4) 必须拒绝且不得向外部创建目录"
            );
            assert!(
                ui.get_show_toast()
                    && (ui.get_toast_text().contains("联接点")
                        || ui.get_toast_text().contains("拒绝")),
                "junction 父目录拒绝打开应有明确提示，实际={}",
                ui.get_toast_text()
            );
            ui.set_sel_name(old_sel_name);
            let _ = std::fs::remove_dir(&junction_ver);
        }

        // ===== 3. 切选择 / 切根 / 移除活动根 / 切隔离废弃旧计划与旧代索引 + 迟到回调丢弃 =====
        {
            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(|_, _, _, _| Ok(sample_fake_catalog(true))),
                plan: Arc::new(|cat, action, _| {
                    Ok(FakeSavePlan {
                        action,
                        source: cat.worlds[0].clone(),
                        target_name: "WorldAlpha".into(),
                        existing: Some(cat.worlds[0].clone()),
                        required_bytes: 2048,
                    })
                }),
                apply: Arc::new(|_, _| panic!("失效计划绝不能进入 apply_save")),
            });

            // 3a. 切版本选择废弃旧计划与旧代目录
            ui.invoke_open_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "3a 列表超时",
            );
            ui.invoke_backup_save(0);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "3a 预览超时",
            );
            ui.invoke_select_version("InstSibling".into());
            assert_eq!(ui.get_saves_phase().as_str(), "idle");
            assert!(worlds_list(&ui).is_empty(), "切选择必须清空旧代列表防止旧索引误操作");
            ui.invoke_backup_save(0);
            assert!(!ui.get_saves_busy());
            ui.invoke_confirm_save();
            assert!(!ui.get_saves_busy());
            ui.invoke_select_version("InstSrc".into());

            // 3b. 切游戏根废弃旧计划
            ui.invoke_refresh_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "3b 刷新超时",
            );
            ui.invoke_backup_save(0);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "3b 预览超时",
            );
            ui.invoke_switch_root("r_b".into());
            assert!(path_eq(&paths::game_dir(), &game_root_b));
            assert_eq!(ui.get_saves_phase().as_str(), "idle");
            ui.invoke_confirm_save();
            assert!(!ui.get_saves_busy());
            ui.invoke_switch_root("r_a".into());
            ui.invoke_select_version("InstSrc".into());

            // 3c. 移除活动根废弃旧计划
            ui.invoke_refresh_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "3c 刷新超时",
            );
            ui.invoke_backup_save(0);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "3c 预览超时",
            );
            ui.invoke_remove_root("r_a".into());
            assert!(path_eq(&paths::game_dir(), &game_root_b));
            assert_eq!(ui.get_saves_phase().as_str(), "idle");
            ui.invoke_confirm_save();
            assert!(!ui.get_saves_busy());
            configure_two_roots(&game_root_a, &game_root_b, true);
            {
                let mut s = state.borrow_mut();
                s.sel = None;
                rescan_into(&ui, &mut s);
                refresh_dl(&ui, &s);
            }
            ui.invoke_select_version("InstSrc".into());

            // 3d. 切换隔离设置废弃旧计划
            ui.invoke_refresh_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "3d 刷新超时",
            );
            ui.invoke_backup_save(0);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "3d 预览超时",
            );
            ui.set_cfg_isolation(false);
            ui.invoke_cfg_changed();
            assert_eq!(ui.get_saves_phase().as_str(), "idle");
            ui.invoke_confirm_save();
            assert!(!ui.get_saves_busy());
            ui.set_cfg_isolation(true);
            ui.invoke_cfg_changed();
            ui.invoke_close_saves();
        }

        // 3e. A->B->A 与迟到列表、迟到预览、迟到执行：均不得污染新上下文，且原件保留路径写日志并注明原实例
        {
            // 3e-1. 迟到列表（A -> B -> A）
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(move |_, _, _, _| {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(sample_fake_catalog(true))
                }),
                plan: Arc::new(|_, _, _| Err(SaveError::Cancelled)),
                apply: Arc::new(|_, _| Err(SaveError::Cancelled)),
            });

            ui.invoke_select_version("InstSrc".into());
            ui.invoke_open_saves();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("迟到列表线程未进入");
            ui.invoke_select_version("InstSibling".into());
            ui.invoke_select_version("InstSrc".into());
            assert!(busy(), "切版本期间不得提前释放工作线程忙态");
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_saves_busy(),
                Duration::from_secs(10),
                "迟到列表回调未结束",
            );
            assert!(
                worlds_list(&ui).is_empty(),
                "A->B->A 迟到列表结果不得写入界面"
            );
            ui.invoke_close_saves();
        }
        {
            // 3e-2. 迟到预览（A -> B -> A）：不得重新进入 ready，也不得允许 confirm
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(|_, _, _, _| Ok(sample_fake_catalog(true))),
                plan: Arc::new(move |cat, action, _| {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(FakeSavePlan {
                        action,
                        source: cat.worlds[0].clone(),
                        target_name: "WorldAlpha".into(),
                        existing: Some(cat.worlds[0].clone()),
                        required_bytes: 2048,
                    })
                }),
                apply: Arc::new(|_, _| panic!("A->B->A 迟到预览绝不能进入 apply_save")),
            });

            ui.invoke_select_version("InstSrc".into());
            ui.invoke_open_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "3e-2 列表超时",
            );
            ui.invoke_backup_save(0);
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("迟到预览线程未进入");
            ui.invoke_select_version("InstSibling".into());
            ui.invoke_select_version("InstSrc".into());
            assert!(busy(), "预览中切版本必须保持忙态直到工作线程收尾");
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_saves_busy(),
                Duration::from_secs(10),
                "迟到预览回调未结束",
            );
            assert_eq!(
                ui.get_saves_phase().as_str(),
                "idle",
                "A->B->A 迟到预览不得落入 ready 态"
            );
            assert!(worlds_list(&ui).is_empty(), "迟到预览收尾后不得残留旧世界模型");
            ui.invoke_confirm_save();
            assert!(!ui.get_saves_busy());
            ui.invoke_close_saves();
        }
        {
            // 3e-3. 迟到执行（A -> B -> A）：不把旧结果写入弹窗、不自动刷新，但原件保留路径写日志并注明原实例
            let list_calls = Arc::new(AtomicUsize::new(0));
            let list_calls_bg = Arc::clone(&list_calls);
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(move |_, _, _, _| {
                    list_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(sample_fake_catalog(true))
                }),
                plan: Arc::new(|cat, action, _| {
                    Ok(FakeSavePlan {
                        action,
                        source: cat.worlds[0].clone(),
                        target_name: "WorldAlpha".into(),
                        existing: Some(cat.worlds[0].clone()),
                        required_bytes: 2048,
                    })
                }),
                apply: Arc::new(move |_, _| {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    Ok(SaveOutcome {
                        target: PathBuf::from(r"D:\Late\saves\WorldAlpha"),
                        preserved: Some(PathBuf::from(r"D:\Late\Preserved\WorldAlpha")),
                    })
                }),
            });

            ui.invoke_select_version("InstSrc".into());
            ui.invoke_open_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "3e-3 列表超时",
            );
            ui.invoke_restore_save(0, true);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "3e-3 预览超时",
            );
            let list_before_apply = list_calls.load(Ordering::SeqCst);
            ui.set_log_text(SharedString::default());
            ui.invoke_confirm_save();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("迟到执行线程未进入");
            ui.invoke_select_version("InstSibling".into());
            ui.invoke_select_version("InstSrc".into());
            assert!(busy(), "执行中切版本必须保持忙态直到工作线程收尾");
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_saves_busy(),
                Duration::from_secs(10),
                "迟到执行回调未结束",
            );
            assert!(
                ui.get_saves_last_result().is_empty(),
                "迟到执行结果不得写入新上下文弹窗，实际={}",
                ui.get_saves_last_result()
            );
            assert_eq!(
                list_calls.load(Ordering::SeqCst),
                list_before_apply,
                "迟到执行不得触发旧上下文自动刷新"
            );
            let log = ui.get_log_text().to_string();
            assert!(
                log.contains("InstSrc") && log.contains(r"D:\Late\Preserved\WorldAlpha"),
                "迟到执行完成时必须把原件保留路径写入日志并注明原实例，实际 log={log}"
            );
            ui.invoke_close_saves();
            ui.invoke_select_version("InstSrc".into());
        }

        // ===== 4. 执行忙态：进度、双击、关闭/Alt+F4、open-dir(4) 拦截、正向互斥（含 G08/G03/G04/G07/自更新/启动/切根/切隔离）、取消等待收尾 =====
        {
            let apply_calls = Arc::new(AtomicUsize::new(0));
            let apply_calls_bg = Arc::clone(&apply_calls);
            let (entered_tx, entered_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
            let release_rx = Arc::new(Mutex::new(release_rx));

            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(|_, _, _, _| Ok(sample_fake_catalog(true))),
                plan: Arc::new(|cat, action, _| {
                    Ok(FakeSavePlan {
                        action,
                        source: cat.worlds[0].clone(),
                        target_name: "WorldAlpha".into(),
                        existing: None,
                        required_bytes: 4096,
                    })
                }),
                apply: Arc::new(move |_, prog| {
                    apply_calls_bg.fetch_add(1, Ordering::SeqCst);
                    prog.set_label("复制世界区块");
                    prog.add_total_bytes(4096);
                    prog.add_bytes(2048);
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_rx.lock().unwrap().recv();
                    if prog.cancelled() {
                        Err(SaveError::Cancelled)
                    } else {
                        Ok(SaveOutcome {
                            target: PathBuf::from("ok"),
                            preserved: None,
                        })
                    }
                }),
            });

            // 先将 G08 克隆推进到等待确认的 ready 态（不占锁），用于随后验证 G09 忙态阻断 G08 确认
            ui.invoke_open_clone();
            ui.set_clone_target("CloneReadyBeforeG09".into());
            ui.invoke_clone_preview();
            wait_until(
                &ui,
                |u| !u.get_clone_busy() && u.get_clone_phase().as_str() == "ready",
                Duration::from_secs(15),
                "4 前置 G08 预览超时",
            );

            ui.invoke_open_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "4 列表超时",
            );
            ui.invoke_backup_save(0);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4 预览超时",
            );
            ui.invoke_confirm_save();
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("4 执行线程未进入");

            assert!(busy());
            assert!(ui.get_saves_busy());
            assert!(install_slot().lock().unwrap().is_none(), "存档管理不得占安装槽");
            assert!(res_slot().lock().unwrap().is_none(), "存档管理不得占资源槽");

            wait_until(
                &ui,
                |u| {
                    u.get_saves_progress() > 0.4
                        && u.get_saves_progress_text().contains("复制世界区块")
                },
                Duration::from_secs(5),
                "存档进度未轮询到 UI",
            );

            // 双击确认与忙时关闭拦截
            clear_toast(&ui);
            ui.invoke_confirm_save();
            assert_eq!(apply_calls.load(Ordering::SeqCst), 1);
            ui.invoke_close_saves();
            assert!(ui.get_show_saves(), "忙态禁止关闭存档弹窗");

            // open-dir(4) 忙时拦截，避免 open_path 创建缺失 saves 目录
            clear_toast(&ui);
            let old_sel_name = ui.get_sel_name();
            ui.set_sel_name("InstNoSaves".into());
            ui.invoke_open_dir(4);
            assert!(
                !game_root_a
                    .join("versions")
                    .join("InstNoSaves")
                    .join("saves")
                    .exists(),
                "忙态 open-dir(4) 必须被拦截且不得创建缺失 saves 目录"
            );
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));
            ui.set_sel_name(old_sel_name);

            // 启动、自绘关闭、Alt+F4、自更新保护
            clear_toast(&ui);
            ui.set_launching(false);
            ui.invoke_launch();
            assert!(!ui.get_launching());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.invoke_quit();
            assert!(ui.get_saves_busy());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("关闭启动器"));

            clear_toast(&ui);
            assert!(matches!(
                crate::window_state::handle_close_request(&ui),
                slint::CloseRequestResponse::KeepWindowShown
            ));
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("关闭启动器"));

            clear_toast(&ui);
            ui.invoke_install_update();
            assert!(!ui.get_update_busy());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            // 切根、移除活动根、切换隔离保护
            clear_toast(&ui);
            ui.invoke_switch_root("r_b".into());
            assert!(path_eq(&paths::game_dir(), &game_root_a));
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.invoke_remove_root("r_a".into());
            assert!(path_eq(&paths::game_dir(), &game_root_a));
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.set_cfg_isolation(false);
            ui.invoke_cfg_changed();
            assert!(ui.get_cfg_isolation());
            assert!(settings::Settings::load().version_isolation);
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            // 正向互斥 G08（确认、打开、预览均被 G09 拦截）
            clear_toast(&ui);
            ui.invoke_clone_confirm();
            assert!(!ui.get_clone_busy(), "G09 忙态必须阻断 G08 确认");
            assert_eq!(ui.get_clone_phase().as_str(), "idle");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));
            ui.invoke_clone_cancel();

            clear_toast(&ui);
            ui.invoke_open_clone();
            assert!(!ui.get_show_clone());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.set_show_clone(true);
            ui.set_clone_source("InstSrc".into());
            ui.set_clone_target("BlockedByG09".into());
            ui.invoke_clone_preview();
            assert!(!ui.get_clone_busy());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));
            ui.set_show_clone(false);

            // 正向互斥 G04（删除 & 重命名 & 改备注）
            clear_toast(&ui);
            ui.invoke_prepare_delete();
            assert!(!ui.get_show_del());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.set_edit_note(false);
            ui.set_edit_value("InstSrcRenamed".into());
            ui.set_show_edit(true);
            ui.invoke_edit_confirm();
            assert!(!ui.get_show_edit());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.set_edit_note(true);
            ui.set_edit_value("BlockedNote".into());
            ui.set_show_edit(true);
            ui.invoke_edit_confirm();
            assert!(!ui.get_show_edit());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            // 正向互斥 G03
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
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));
            clear_toast(&ui);
            ui.invoke_retry_pack_missing();
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));
            ui.set_show_pack_missing(false);

            // 正向互斥 G07 自动恢复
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
                "4 G07 扫描等待超时",
            );
            assert_eq!(recover_calls.load(Ordering::SeqCst), 0);

            // 正向互斥安装与修复
            clear_toast(&ui);
            ui.invoke_open_install("1.21.1".into());
            assert!(!ui.get_show_install());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            clear_toast(&ui);
            ui.invoke_repair_version();
            assert!(!ui.get_install_busy());
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("存档"));

            // 取消等待工作线程收尾后释放忙态，不弹错误框
            ui.set_show_error(false);
            ui.invoke_cancel_save();
            assert!(ui.get_saves_cancelling());
            assert!(busy(), "工作线程退出前不得释放 busy");
            release_tx.send(()).unwrap();
            wait_until(
                &ui,
                |u| !u.get_saves_busy(),
                Duration::from_secs(10),
                "4 取消收尾超时",
            );
            assert!(!busy());
            assert!(!ui.get_show_error());
            assert!(matches!(
                crate::window_state::handle_close_request(&ui),
                slint::CloseRequestResponse::HideWindow
            ));
            ui.invoke_close_saves();
        }

        // ===== 5. 失败不得吞掉恢复路径 & Changed 自动刷新 =====
        {
            let list_calls = Arc::new(AtomicUsize::new(0));
            let list_calls_bg = Arc::clone(&list_calls);
            let apply_step = Arc::new(AtomicUsize::new(0));
            let apply_step_bg = Arc::clone(&apply_step);
            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(move |_, _, _, _| {
                    list_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(sample_fake_catalog(true))
                }),
                plan: Arc::new(|cat, action, _| {
                    Ok(FakeSavePlan {
                        action,
                        source: cat.worlds[0].clone(),
                        target_name: "WorldAlpha".into(),
                        existing: Some(cat.worlds[0].clone()),
                        required_bytes: 1024,
                    })
                }),
                apply: Arc::new(move |_, _| {
                    if apply_step_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(SaveError::Failed(
                            r"回滚受阻，原件已保留至 D:\Preserve\WorldAlpha".into(),
                        ))
                    } else {
                        Err(SaveError::Changed("目标已被外部修改".into()))
                    }
                }),
            });

            ui.invoke_open_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "5 列表超时",
            );
            ui.invoke_restore_save(0, true);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "5a 预览超时",
            );
            ui.set_show_error(false);
            ui.invoke_confirm_save();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_show_error(),
                Duration::from_secs(10),
                "5a 失败应弹错误框",
            );
            assert!(
                ui.get_saves_error().contains(r"D:\Preserve\WorldAlpha"),
                "失败不得吞掉恢复路径"
            );
            assert!(ui.get_error_brief().contains(r"D:\Preserve\WorldAlpha"));
            ui.set_show_error(false);

            // 5b. Changed 自动刷新且不弹崩溃错误框
            let before_lists = list_calls.load(Ordering::SeqCst);
            ui.invoke_restore_save(0, true);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "5b 预览超时",
            );
            ui.invoke_confirm_save();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_error().contains("内容已变化"),
                Duration::from_secs(10),
                "5b Changed 返回超时",
            );
            assert!(
                list_calls.load(Ordering::SeqCst) > before_lists,
                "Changed 必须自动刷新列表"
            );
            assert!(!ui.get_show_error());
            ui.invoke_close_saves();
        }

        // ===== 6. 反向互斥：G08 / G04 / G03（含共享兄弟）/ G07（含共享兄弟）/ 游戏运行与启动（含共享兄弟）/ 安装与资源槽 / 自更新 =====
        // 6a. G08 占用
        clear_toast(&ui);
        ui.set_clone_busy(true);
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves(), "G08 克隆中应阻止打开存档管理");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));
        ui.set_clone_busy(false);

        // 6b. G04 删除占用
        clear_toast(&ui);
        let del_gen = super::super::missing::try_begin_delete(&game_root_a, "InstSrc").unwrap();
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves());
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("删除"));
        super::super::missing::end_delete(Some(&ui), &game_root_a, "InstSrc", del_gen);

        // 6c. G03 缺件（同实例 + 共享兄弟实例）
        clear_toast(&ui);
        let mis_gen = super::super::missing::try_begin_recheck_for_test(&game_root_a, "InstSrc");
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves());
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("缺失文件"));
        super::super::missing::end_test_op(&game_root_a, "InstSrc", mis_gen);

        ui.set_cfg_isolation(false);
        ui.invoke_cfg_changed();
        clear_toast(&ui);
        let sib_mis_gen =
            super::super::missing::try_begin_recheck_for_test(&game_root_a, "InstSibling");
        ui.invoke_open_saves();
        assert!(
            !ui.get_show_saves(),
            "共享模式下兄弟实例 G03 缺件处理必须阻止存档管理"
        );
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("缺失文件"));
        super::super::missing::end_test_op(&game_root_a, "InstSibling", sib_mis_gen);

        // 6d. G07 更新 / 撤销 / 恢复（共享兄弟实例）
        for phase in [0u8, 1u8, 2u8] {
            clear_toast(&ui);
            let batch_gen = crate::ui::mods::begin_batch_for_test(
                &game_root_a,
                "InstSibling",
                &game_root_a.join("mods"),
                phase,
            );
            ui.invoke_open_saves();
            assert!(
                !ui.get_show_saves(),
                "共享模式下 G07 批量阶段 {phase} 必须阻止存档管理"
            );
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("批量更新"));
            crate::ui::mods::end_batch_for_test(batch_gen);
        }

        // 6e. 共享兄弟实例运行中 & 启动中
        clear_toast(&ui);
        ui.set_game_running(true);
        ui.set_game_ver("InstSibling".into());
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves(), "共享兄弟实例运行中必须阻止存档管理");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("运行"));
        ui.set_game_running(false);
        ui.set_game_ver(SharedString::default());

        ui.set_cfg_isolation(true);
        ui.invoke_cfg_changed();

        clear_toast(&ui);
        ui.set_launching(true);
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves(), "游戏启动中必须阻止存档管理");
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("启动"));
        ui.set_launching(false);

        // 6f. 安装槽、资源下载槽及自更新
        clear_toast(&ui);
        let (_p1, _) = DownloadSlot::Install.start(&ui, "1.21.1", "测试", "测试");
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves());
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("安装"));
        DownloadSlot::Install.finish(&ui);

        clear_toast(&ui);
        let (_p2, _) = DownloadSlot::Resource.start(&ui, "mod.jar", "测试", "测试");
        ui.invoke_open_saves();
        assert!(!ui.get_show_saves());
        assert!(ui.get_show_toast() && ui.get_toast_text().contains("资源下载"));
        DownloadSlot::Resource.finish(&ui);

        for status in ["downloading", "installing"] {
            clear_toast(&ui);
            ui.set_update_busy(true);
            ui.set_update_status(SharedString::from(status));
            ui.invoke_open_saves();
            assert!(!ui.get_show_saves(), "启动器更新 {status} 中应阻止存档管理");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("更新"));
        }
        ui.set_update_busy(false);
        ui.set_update_status(SharedString::default());

        // 6g. 预览就绪态不占锁，确认前外部进入 G08 冲突时必须拒绝并废弃计划
        {
            let _hook = SavesHookGuard::set(TestSavesHooks {
                list: Arc::new(|_, _, _, _| Ok(sample_fake_catalog(true))),
                plan: Arc::new(|cat, action, _| {
                    Ok(FakeSavePlan {
                        action,
                        source: cat.worlds[0].clone(),
                        target_name: "WorldAlpha".into(),
                        existing: None,
                        required_bytes: 512,
                    })
                }),
                apply: Arc::new(|_, _| panic!("存在反向冲突时绝不能执行 apply_save")),
            });
            ui.invoke_open_saves();
            wait_until(
                &ui,
                |u| !u.get_saves_busy() && u.get_saves_worlds().row_count() == 1,
                Duration::from_secs(10),
                "6g 列表超时",
            );
            ui.invoke_backup_save(0);
            wait_until(
                &ui,
                |u| u.get_saves_phase().as_str() == "ready",
                Duration::from_secs(10),
                "6g 预览超时",
            );
            assert!(!busy(), "就绪态不得占锁");
            clear_toast(&ui);
            ui.set_clone_busy(true);
            ui.invoke_confirm_save();
            assert!(!ui.get_saves_busy());
            assert_eq!(ui.get_saves_phase().as_str(), "idle");
            assert!(ui.get_show_toast() && ui.get_toast_text().contains("克隆"));
            ui.set_clone_busy(false);
            ui.invoke_close_saves();
        }

        reset_test_state();
        super::super::cloning::reset_test_state();
        super::super::missing::reset_test_state();
        crate::ui::mods::reset_test_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
