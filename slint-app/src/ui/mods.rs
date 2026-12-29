//! Mod 管理页：扫描实例 mods、搜索、检查更新、行级锁定、禁用/启用、卸载、从文件安装。

pub(crate) mod bisect;

use crate::mc::mods as jar;
use crate::prelude::*;
use slint::Model as _;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSnap {
    path: PathBuf,
    exists: bool,
    size: u64,
    mtime: Option<SystemTime>,
    edge_hash: Option<[u8; 20]>,
}

struct CheckTarget {
    scan_gen: u64,
    check_gen: u64,
    game_root: PathBuf,
    version_name: String,
    instance_dir: PathBuf,
    mods_dir: PathBuf,
    mc: String,
    loader: String,
    files: Vec<FileSnap>,
    retry_locks: bool,
}

struct UpdateStats {
    updatable: usize,
    locked: usize,
    summary: String,
}

struct UiSnapshot {
    items: Vec<ModItem>,
    total: usize,
    off: usize,
    sel: usize,
    has_ver: bool,
    scanning: bool,
    checking: bool,
    stats: UpdateStats,
    can_undo: bool,
    pick_count: usize,
    batch_notice: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchPhase {
    Preview,
    Applying,
    Undoing,
    Recovering,
}

impl BatchPhase {
    fn is_uncancellable(self) -> bool {
        matches!(self, Self::Undoing | Self::Recovering)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Preview => "正在生成 Mod 批量更新预览",
            Self::Applying => "正在批量更新 Mod",
            Self::Undoing => "正在撤销上次 Mod 批量更新",
            Self::Recovering => "正在恢复未完成的 Mod 批量更新",
        }
    }
}

#[derive(Clone)]
struct ActiveBatchOp {
    op_gen: u64,
    phase: BatchPhase,
    game_root: PathBuf,
    version_name: String,
    instance_dir: PathBuf,
    mods_dir: PathBuf,
    cancel: Arc<AtomicBool>,
}

enum BatchPlanHandle {
    Real(Box<jar::batch::BatchPlan>),
    #[cfg(test)]
    Fake(u64),
}

struct BatchPreviewData {
    added: Vec<String>,
    replaced: Vec<String>,
    conflicts: Vec<String>,
    plan: Option<BatchPlanHandle>,
}

struct BatchSnapshot {
    scan_gen: u64,
    check_gen: u64,
    game_root: PathBuf,
    version_name: String,
    isolated: bool,
    target: jar::batch::Target,
    files: Vec<FileSnap>,
    selected_indices: Vec<usize>,
    locks: jar::updates::Locks,
    picks: Vec<jar::batch::Pick>,
}

struct PendingBatchPreview {
    preview_gen: u64,
    snapshot: BatchSnapshot,
    plan: Option<BatchPlanHandle>,
    has_conflicts: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeKind {
    RecoverError,
    BatchError,
}

#[derive(Clone, Debug)]
struct BatchNotice {
    kind: NoticeKind,
    text: String,
}

struct ModsState {
    entries: Vec<jar::ModEntry>,
    /// 与 entries 1:1 对应的文件快照（path/size/mtime），识别切实例、重扫、启禁用与磁盘改动
    snaps: Vec<FileSnap>,
    /// 手动检查更新结果（与 entries 1:1 对应），与 locks 分离存储
    results: Option<Vec<jar::updates::Row>>,
    /// 当前实例持久化锁定集合（固定按 versions/<id> 读写），与 results 分离
    locks: jar::updates::Locks,
    /// 读取实例锁失败时的报错，避免盲目覆盖磁盘
    lock_load_err: Option<String>,
    /// 选中的条目下标（entries 的下标，不随搜索变化）
    sel: Vec<usize>,
    q: String,
    /// 0 全部 / 1 启用中 / 2 已禁用
    filter: i32,
    gen: u64,
    check_gen: u64,
    scanning: bool,
    checking: bool,
    check_summary: String,
    /// 当前实例是否存在可撤销的上次批量更新记录
    can_undo: bool,
    /// 因资源槽繁忙而延后的未完成事务恢复检查
    recover_pending: bool,
    /// 扫描时固定的目标上下文（路径、根、实际 MC 与加载器）
    game_root: PathBuf,
    version_name: String,
    instance_dir: PathBuf,
    mods_dir: PathBuf,
    mc_version: String,
    loader: String,
    /// 有没有真正选中版本；没有时列表为空、提示先选版本
    has_ver: bool,
}

impl ModsState {
    fn empty(gen: u64, check_gen: u64, has_ver: bool) -> Self {
        Self {
            entries: Vec::new(),
            snaps: Vec::new(),
            results: None,
            locks: jar::updates::Locks::new(),
            lock_load_err: None,
            sel: Vec::new(),
            q: String::new(),
            filter: 0,
            gen,
            check_gen,
            scanning: false,
            checking: false,
            check_summary: String::new(),
            can_undo: false,
            recover_pending: false,
            game_root: PathBuf::new(),
            version_name: String::new(),
            instance_dir: PathBuf::new(),
            mods_dir: PathBuf::new(),
            mc_version: String::new(),
            loader: String::new(),
            has_ver,
        }
    }
}

static MODS: Mutex<Option<ModsState>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);
static CHECK_GEN: AtomicU64 = AtomicU64::new(0);
static DETAIL_IDX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static ACTIVE_BATCH: Mutex<Option<ActiveBatchOp>> = Mutex::new(None);
static BATCH_OP_GEN: AtomicU64 = AtomicU64::new(1);
static PREVIEW_GEN: AtomicU64 = AtomicU64::new(1);
static BATCH_NOTICES: OnceLock<Mutex<HashMap<String, BatchNotice>>> = OnceLock::new();

thread_local! {
    static PENDING_BATCH: RefCell<Option<PendingBatchPreview>> = const { RefCell::new(None) };
}

#[cfg(test)]
type CheckHook = Arc<
    dyn Fn(String, String, String, Vec<jar::updates::Input>) -> Vec<jar::updates::Row>
        + Send
        + Sync,
>;

#[cfg(test)]
static TEST_CHECK_HOOK: Mutex<Option<CheckHook>> = Mutex::new(None);

#[cfg(test)]
fn get_test_check_hook() -> Option<CheckHook> {
    TEST_CHECK_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[cfg(test)]
type BatchPreviewFn = Arc<
    dyn Fn(
            jar::batch::Target,
            Vec<jar::batch::Pick>,
            String,
            &net::Progress,
        ) -> Result<BatchPreviewData, String>
        + Send
        + Sync,
>;

#[cfg(test)]
type BatchApplyFn =
    Arc<dyn Fn(u64, &net::Progress, &report::Emitter) -> Result<(), String> + Send + Sync>;

#[cfg(test)]
type BatchCanUndoFn = Arc<dyn Fn(&jar::batch::Target) -> Result<bool, String> + Send + Sync>;

#[cfg(test)]
type BatchTargetOpFn = Arc<dyn Fn(&jar::batch::Target) -> Result<(), String> + Send + Sync>;

#[cfg(test)]
#[derive(Clone)]
struct TestBatchHooks {
    preview: BatchPreviewFn,
    apply: BatchApplyFn,
    can_undo: BatchCanUndoFn,
    undo: BatchTargetOpFn,
    recover: BatchTargetOpFn,
}

#[cfg(test)]
static TEST_BATCH_HOOK: Mutex<Option<TestBatchHooks>> = Mutex::new(None);

#[cfg(test)]
fn get_test_batch_hook() -> Option<TestBatchHooks> {
    TEST_BATCH_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn lock() -> std::sync::MutexGuard<'static, Option<ModsState>> {
    MODS.lock().unwrap_or_else(|e| e.into_inner())
}

fn path_eq(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn notice_key(instance_dir: &Path) -> String {
    #[cfg(windows)]
    {
        instance_dir.to_string_lossy().to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        instance_dir.to_string_lossy().into_owned()
    }
}

fn batch_notices() -> &'static Mutex<HashMap<String, BatchNotice>> {
    BATCH_NOTICES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn set_batch_notice(instance_dir: &Path, kind: NoticeKind, text: String) {
    batch_notices()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(notice_key(instance_dir), BatchNotice { kind, text });
}

fn clear_batch_notice(instance_dir: &Path) {
    batch_notices()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&notice_key(instance_dir));
}

fn clear_recover_notice(instance_dir: &Path) {
    let mut map = batch_notices().lock().unwrap_or_else(|e| e.into_inner());
    let key = notice_key(instance_dir);
    if map
        .get(&key)
        .is_some_and(|n| n.kind == NoticeKind::RecoverError)
    {
        map.remove(&key);
    }
}

fn get_batch_notice(instance_dir: &Path) -> String {
    if instance_dir.as_os_str().is_empty() {
        return String::new();
    }
    batch_notices()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&notice_key(instance_dir))
        .map(|n| n.text.clone())
        .unwrap_or_default()
}

fn active_batch() -> Option<ActiveBatchOp> {
    ACTIVE_BATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_active_batch(op: ActiveBatchOp) {
    *ACTIVE_BATCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(op);
}

fn clear_active_batch(op_gen: u64) {
    let mut guard = ACTIVE_BATCH.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|op| op.op_gen == op_gen) {
        *guard = None;
    }
}

pub(crate) fn batch_is_busy() -> bool {
    ACTIVE_BATCH
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

fn mods_dir_for(game_root: &Path, version_name: &str, isolated: bool) -> PathBuf {
    if isolated {
        game_root.join("versions").join(version_name).join("mods")
    } else {
        game_root.join("mods")
    }
}

/// 判断目标实例（含同游戏根下共享 mods 的其他实例）是否与进行中的 Mod 批量更新/撤销/恢复冲突。
pub(crate) fn busy_conflict_for_mods(
    game_root: &Path,
    version_name: &str,
    isolated: bool,
) -> Option<String> {
    let op = active_batch()?;
    let target_instance = game_root.join("versions").join(version_name);
    let target_mods = mods_dir_for(game_root, version_name, isolated);
    let target_isolated_mods = target_instance.join("mods");
    let same_instance =
        path_eq(&op.instance_dir, &target_instance)
            || (path_eq(&op.game_root, game_root) && op.version_name == version_name);
    let same_mods = path_eq(&op.mods_dir, &target_mods) || path_eq(&op.mods_dir, &target_isolated_mods);
    if same_instance {
        Some(format!("「{}」{}，请等待完成后再操作", op.version_name, op.phase.label()))
    } else if same_mods {
        Some(format!(
            "「{}」{}（与当前实例共用同一 mods 目录），请等待完成后再操作",
            op.version_name,
            op.phase.label()
        ))
    } else {
        None
    }
}

/// 启动游戏前检查：阻止同实例及共享 mods 目录的其他实例在批量更新/回滚期间启动。
pub(crate) fn busy_conflict_for_launch(
    u: &AppWindow,
    game_root: &Path,
    version_name: &str,
) -> Option<String> {
    if let Some(msg) = crate::ui::resource::busy_message(u) { return Some(msg); }
    let isolated = settings::Settings::load().version_isolation;
    if let Some(msg) = busy_conflict_for_mods(game_root, version_name, isolated) {
        return Some(msg);
    }
    if u.get_mod_batch_busy() && !batch_is_busy() {
        return Some("正在执行 Mod 批量更新或回滚，请等待完成后再启动".to_string());
    }
    None
}

/// 重命名 / 删除实例前检查：阻止同实例及共享 mods 目录的实例在批量更新/回滚期间破坏事务与目录。
pub(crate) fn busy_conflict_for_instance(
    u: &AppWindow,
    game_root: &Path,
    version_name: &str,
) -> Option<String> {
    if let Some(msg) = crate::ui::resource::busy_message(u) { return Some(msg); }
    let isolated = settings::Settings::load().version_isolation;
    if let Some(msg) = busy_conflict_for_mods(game_root, version_name, isolated) {
        return Some(msg);
    }
    if u.get_mod_batch_busy() && !batch_is_busy() {
        return Some("正在执行 Mod 批量更新或回滚，请等待完成后再操作".to_string());
    }
    None
}

fn mods_dir_is_busy(mods_dir: &Path) -> Option<String> {
    let op = active_batch()?;
    if path_eq(&op.mods_dir, mods_dir) {
        Some(format!(
            "「{}」{}，当前 mods 目录被占用，请等待完成后再操作",
            op.version_name,
            op.phase.label()
        ))
    } else {
        None
    }
}

fn current_mods_busy_msg(u: &AppWindow) -> Option<String> {
    if let Some(msg) = crate::ui::resource::busy_message(u) { return Some(msg); }
    if let Some(msg) = bisect::busy_message_if_busy(u) {
        return Some(msg);
    }
    if let Some((game_root, version_name, instance_dir, mods_dir)) = {
        let guard = lock();
        guard.as_ref().filter(|st| st.has_ver).map(|st| {
            (
                st.game_root.clone(),
                st.version_name.clone(),
                st.instance_dir.clone(),
                st.mods_dir.clone(),
            )
        })
    } {
        if let Some(op) = active_batch() {
            if path_eq(&op.instance_dir, &instance_dir) || path_eq(&op.mods_dir, &mods_dir) {
                return Some(format!(
                    "「{}」{}，请等待完成后再操作",
                    op.version_name,
                    op.phase.label()
                ));
            }
        }
        let isolated = settings::Settings::load().version_isolation;
        if let Some(msg) = busy_conflict_for_mods(&game_root, &version_name, isolated) {
            return Some(msg);
        }
        if let Some(msg) = crate::ui::version::cloning::busy_conflict_for_mods(
            u,
            &game_root,
            &version_name,
            &mods_dir,
        )
        .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
        {
            return Some(msg);
        }
    }
    if u.get_mod_batch_busy() {
        return Some("正在执行 Mod 批量更新或回滚，请等待完成后再操作".to_string());
    }
    None
}

fn game_busy_conflict(
    u: &AppWindow,
    game_root: &Path,
    version_name: &str,
    mods_dir: &Path,
) -> Option<String> {
    let shared_mods = game_root.join("mods");
    let uses_shared = path_eq(mods_dir, &shared_mods);
    let isolated = settings::Settings::load().version_isolation;
    if u.get_launching() {
        let gv = u.get_game_ver();
        let sel = u.get_sel_name();
        if gv.as_str() == version_name
            || sel.as_str() == version_name
            || gv.is_empty()
            || (uses_shared && !isolated && path_eq(&paths::game_dir(), game_root))
        {
            return Some("游戏正在启动中，请等待或结束后再操作 Mod".to_string());
        }
    }
    match mc::launch::game_info() {
        Some(info) => {
            let same_ver = info.version == version_name;
            let dir_conflict = match mc::launch::last_game_dir() {
                Some(dir) => {
                    path_eq(&dir.join("mods"), mods_dir)
                        || path_eq(&dir, &game_root.join("versions").join(version_name))
                        || (same_ver && path_eq(&dir, game_root))
                }
                None => same_ver || uses_shared,
            };
            if dir_conflict {
                return Some(format!(
                    "游戏「{}」正在运行并占用该 mods 目录，请先结束游戏后再操作",
                    info.version
                ));
            }
        }
        None => {
            if u.get_game_running() {
                let gv = u.get_game_ver();
                if gv.as_str() == version_name
                    || (uses_shared && !isolated && path_eq(&paths::game_dir(), game_root))
                {
                    return Some("游戏正在运行中，请先结束游戏后再操作".to_string());
                }
            }
        }
    }
    None
}

fn cross_module_conflict(
    u: &AppWindow,
    game_root: &Path,
    version_name: &str,
    mods_dir: &Path,
) -> Option<String> {
    if u.get_del_busy() {
        return Some("正在备份并删除版本，请等待完成后再操作".to_string());
    }
    if let Some(msg) =
        crate::ui::version::cloning::busy_conflict_for_mods(u, game_root, version_name, mods_dir)
            .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
            .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
            .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
            .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
    {
        return Some(msg);
    }
    if let Some(reason) =
        crate::ui::version::missing::busy_reason_sharing_mods(game_root, version_name, mods_dir)
    {
        return Some(match reason {
            crate::ui::version::missing::BusyReason::Delete => {
                format!("「{version_name}」正在删除，无法执行 Mod 批量操作")
            }
            crate::ui::version::missing::BusyReason::Missing => {
                "当前实例或共享 mods 目录正在补全缺失文件，请等待完成或取消后再操作".to_string()
            }
        });
    }
    game_busy_conflict(u, game_root, version_name, mods_dir)
}

fn picks_eq(a: &[jar::batch::Pick], b: &[jar::batch::Pick]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.path == y.path
                && x.project_id == y.project_id
                && x.version_id == y.version_id
                && x.lock_key == y.lock_key
        })
}

fn selected_indices_sorted(st: &ModsState) -> Vec<usize> {
    let mut out: Vec<usize> = st
        .sel
        .iter()
        .copied()
        .filter(|&i| i < st.entries.len())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// 复用 ModsState.sel，仅提取 G06 检查结果为 Available 且 project_id/version_id 明确、未锁定的项；
/// 锁读取失败时一律返回空集合，禁止执行批量更新。
fn extract_eligible_picks(st: &ModsState) -> Vec<jar::batch::Pick> {
    if !st.has_ver || st.scanning || st.checking || st.lock_load_err.is_some() {
        return Vec::new();
    }
    let Some(rows) = st.results.as_ref() else {
        return Vec::new();
    };
    let mut picks = Vec::new();
    for (i, entry) in st.entries.iter().enumerate() {
        if !st.sel.contains(&i) {
            continue;
        }
        let lock_key = jar::updates::lock_key(entry);
        if st.locks.contains(&lock_key) {
            continue;
        }
        let Some(row) = rows.get(i) else {
            continue;
        };
        let Some(project_id) = row
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let jar::updates::Status::Available { version_id, .. } = &row.status else {
            continue;
        };
        let version_id = version_id.trim();
        if version_id.is_empty() {
            continue;
        }
        picks.push(jar::batch::Pick {
            path: entry.path.clone(),
            project_id: project_id.to_string(),
            version_id: version_id.to_string(),
            lock_key,
        });
    }
    picks
}

fn is_pure_cancel(err: &str) -> bool {
    err.contains("取消")
        && !err.contains("回滚")
        && !err.contains("备份")
        && !err.contains("恢复")
        && !err.contains("残留")
        && !err.contains("损坏")
        && !err.contains("失败")
}

fn format_batch_target(
    version_name: &str,
    mc: &str,
    loader: &str,
    isolated: bool,
    mods_dir: &Path,
) -> String {
    let env_tag = format_env_tag(mc, loader);
    let mode = if isolated { "版本隔离" } else { "共享 mods" };
    if env_tag.is_empty() {
        format!("目标：{version_name}（{mode}） · {}", mods_dir.display())
    } else {
        format!(
            "目标：{version_name}（{env_tag} · {mode}） · {}",
            mods_dir.display()
        )
    }
}

fn set_string_list(items: &[String]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|s| SharedString::from(s.as_str()))
            .collect::<Vec<_>>(),
    ))
}

fn reset_batch_dialog_ui(u: &AppWindow) {
    u.set_show_mod_batch(false);
    u.set_mod_batch_phase(SharedString::default());
    u.set_mod_batch_can_cancel(false);
    u.set_mod_batch_can_confirm(false);
    u.set_mod_batch_target(SharedString::default());
    u.set_mod_batch_status(SharedString::default());
    u.set_mod_batch_added(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_mod_batch_replaced(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    u.set_mod_batch_conflicts(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
}

/// 使任何旧预览和待确认计划立即失效（切根/实例/目录/隔离/选择/启禁用/切锁/重扫调用）。
fn invalidate_batch_preview(u: &AppWindow) {
    PREVIEW_GEN.fetch_add(1, Ordering::Relaxed);
    PENDING_BATCH.take();
    if u.get_mod_batch_phase().as_str() == "ready" {
        reset_batch_dialog_ui(u);
    }
}

fn release_own_resource_slot(u: &AppWindow, expected_cancel: &Arc<AtomicBool>) {
    let owns = res_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, expected_cancel));
    if owns {
        DownloadSlot::Resource.finish(u);
    }
}

fn snapshot_matches_state(snap: &BatchSnapshot, st: &ModsState, u: &AppWindow) -> bool {
    let cur_isolated = settings::Settings::load().version_isolation;
    st.has_ver
        && !st.scanning
        && !st.checking
        && st.lock_load_err.is_none()
        && st.gen == snap.scan_gen
        && st.check_gen == snap.check_gen
        && st.game_root == snap.game_root
        && st.version_name == snap.version_name
        && st.instance_dir == snap.target.instance_dir
        && st.mods_dir == snap.target.mods_dir
        && st.mc_version == snap.target.mc
        && st.loader == snap.target.loader
        && cur_isolated == snap.isolated
        && target_matches_ui(st, u)
        && st.snaps == snap.files
        && !has_mods_drift(st)
        && st.locks == snap.locks
        && selected_indices_sorted(st) == snap.selected_indices
        && picks_eq(&extract_eligible_picks(st), &snap.picks)
}

/// 后台批次/撤销/恢复线程退出守卫：任何正常、报错或 panic 退出都释放自身槽位与忙碌态。
struct BatchWorkerGuard {
    weak: slint::Weak<AppWindow>,
    op_gen: u64,
    own_cancel: Option<Arc<AtomicBool>>,
    disarmed: bool,
}

impl BatchWorkerGuard {
    fn new(weak: slint::Weak<AppWindow>, op_gen: u64, own_cancel: Option<Arc<AtomicBool>>) -> Self {
        Self {
            weak,
            op_gen,
            own_cancel,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for BatchWorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        clear_active_batch(self.op_gen);
        let weak = self.weak.clone();
        let cancel_bg = self.own_cancel.clone();
        let scheduled = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            if let Some(cancel) = &cancel_bg {
                release_own_resource_slot(&u, cancel);
            }
            if !batch_is_busy() {
                u.set_mod_batch_busy(false);
                u.set_mod_batch_uncancellable(false);
                u.set_mod_batch_can_cancel(false);
                if matches!(
                    u.get_mod_batch_phase().as_str(),
                    "preview" | "applying" | "undoing" | "recovering"
                ) {
                    reset_batch_dialog_ui(&u);
                }
            }
        });
        if let Some(cancel) = self.own_cancel.as_ref().filter(|_| scheduled.is_err()) {
            let mut slot = res_slot().lock().unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(&p.cancel, cancel))
            {
                *slot = None;
            }
        }
    }
}

fn run_batch_preview(
    target: jar::batch::Target,
    picks: Vec<jar::batch::Pick>,
    ua: String,
    prog: &net::Progress,
) -> Result<BatchPreviewData, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_batch_hook() {
        return (hook.preview)(target, picks, ua, prog);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;
    let p = rt.block_on(jar::batch::preview(target, picks, &ua, prog))?;
    Ok(BatchPreviewData {
        added: p.added,
        replaced: p.replaced,
        conflicts: p.conflicts,
        plan: p.plan.map(|plan| BatchPlanHandle::Real(Box::new(plan))),
    })
}

fn run_batch_apply(
    plan: BatchPlanHandle,
    prog: &net::Progress,
    emitter: &report::Emitter,
) -> Result<(), String> {
    match plan {
        BatchPlanHandle::Real(real_plan) => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("无法创建运行时：{e}"))?;
            rt.block_on(jar::batch::apply(*real_plan, prog, emitter))
        }
        #[cfg(test)]
        BatchPlanHandle::Fake(token) => {
            if let Some(hook) = get_test_batch_hook() {
                (hook.apply)(token, prog, emitter)
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

fn run_batch_can_undo(target: &jar::batch::Target) -> Result<bool, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_batch_hook() {
        return (hook.can_undo)(target);
    }
    jar::batch::can_undo(target)
}

fn run_batch_undo(target: &jar::batch::Target) -> Result<(), String> {
    #[cfg(test)]
    if let Some(hook) = get_test_batch_hook() {
        return (hook.undo)(target);
    }
    jar::batch::undo(target)
}

fn run_batch_recover(target: &jar::batch::Target) -> Result<(), String> {
    #[cfg(test)]
    if let Some(hook) = get_test_batch_hook() {
        return (hook.recover)(target);
    }
    jar::batch::recover(target)
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

/// mods 目录（跟随版本隔离设置）
fn dir_of(version: &str) -> PathBuf {
    let cfg = settings::Settings::load();
    paths::instance_dir(version, cfg.version_isolation).join("mods")
}

fn edge_hash(path: &Path, size: u64) -> Option<[u8; 20]> {
    use sha1::{Digest as _, Sha1};
    use std::io::{Read as _, Seek as _, SeekFrom};

    const WINDOW: usize = 4096;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha1::new();
    hasher.update(size.to_le_bytes());
    let mut buf = [0u8; WINDOW];
    if size <= (WINDOW as u64) * 2 {
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        let mut left = WINDOW;
        while left > 0 {
            let n = file.read(&mut buf[..left]).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            left -= n;
        }
        file.seek(SeekFrom::End(-(WINDOW as i64))).ok()?;
        let mut tail_left = WINDOW;
        while tail_left > 0 {
            let n = file.read(&mut buf[..tail_left]).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            tail_left -= n;
        }
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&hasher.finalize());
    Some(out)
}

fn disk_snap(path: &Path, fallback_size: u64) -> FileSnap {
    let meta = std::fs::metadata(path).ok();
    let exists = meta.is_some();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(fallback_size);
    let mtime = meta.and_then(|m| m.modified().ok());
    let edge_hash = if exists { edge_hash(path, size) } else { None };
    FileSnap {
        path: path.to_path_buf(),
        exists,
        size,
        mtime,
        edge_hash,
    }
}

fn file_snap(entry: &jar::ModEntry) -> FileSnap {
    disk_snap(&entry.path, entry.size)
}

fn is_mod_filename(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    if let Some(stem) = lower.strip_suffix(".jar.disabled") {
        !stem.is_empty()
    } else if let Some(stem) = lower.strip_suffix(".jar") {
        !stem.is_empty()
    } else {
        false
    }
}

fn dir_mod_paths(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for item in rd.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let Some(file) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if is_mod_filename(file) {
            out.insert(path);
        }
    }
    out
}

fn snaps_match_disk(mods_dir: &Path, snaps: &[FileSnap]) -> bool {
    let current_paths = dir_mod_paths(mods_dir);
    if current_paths.len() != snaps.len() {
        return false;
    }
    snaps.iter().all(|want| {
        want.exists
            && current_paths.contains(&want.path)
            && disk_snap(&want.path, want.size) == *want
    })
}

fn has_mods_drift(st: &ModsState) -> bool {
    st.entries.len() != st.snaps.len()
        || !st
            .entries
            .iter()
            .zip(&st.snaps)
            .all(|(e, want)| e.path == want.path)
        || !snaps_match_disk(&st.mods_dir, &st.snaps)
}

fn load_manifest_at(instance_dir: &Path) -> mc::manifest::InstallManifest {
    std::fs::read_to_string(instance_dir.join("glaze").join("install.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<mc::manifest::InstallManifest>(&t).ok())
        .unwrap_or_default()
}

fn instance_game_meta(instance_dir: &Path) -> (String, String) {
    let mf = load_manifest_at(instance_dir);
    let (mc, loader, _) = mc::export::game_meta(instance_dir, &mf);
    (mc.trim().to_string(), loader.trim().to_ascii_lowercase())
}

fn target_matches_ui(st: &ModsState, u: &AppWindow) -> bool {
    let cur_ver = u.get_sel_name();
    st.has_ver
        && !st.version_name.is_empty()
        && st.version_name == cur_ver.as_str()
        && st.game_root == paths::game_dir()
        && st.instance_dir == paths::versions_dir().join(&st.version_name)
        && st.mods_dir == dir_of(&st.version_name)
}

fn format_env_tag(mc: &str, loader: &str) -> String {
    let l = loader_label(loader);
    let l = if l.is_empty() { loader } else { l };
    match (mc.is_empty(), l.is_empty()) {
        (true, true) => String::new(),
        (false, true) => mc.to_string(),
        (true, false) => l.to_string(),
        (false, false) => format!("{mc} · {l}"),
    }
}

fn update_stats(st: &ModsState) -> UpdateStats {
    if !st.has_ver || st.scanning {
        return UpdateStats {
            updatable: 0,
            locked: 0,
            summary: String::new(),
        };
    }
    let locks_unknown = st.lock_load_err.is_some();
    let locked = if locks_unknown {
        0
    } else {
        st.entries
            .iter()
            .filter(|e| st.locks.contains(&jar::updates::lock_key(e)))
            .count()
    };
    if st.checking {
        let summary = if let Some(err) = st.lock_load_err.as_deref() {
            format!(
                "正在检查 {} 个 Mod 的更新…（读取锁定失败：{err}）",
                st.entries.len()
            )
        } else {
            format!("正在检查 {} 个 Mod 的更新…", st.entries.len())
        };
        return UpdateStats {
            updatable: 0,
            locked,
            summary,
        };
    }
    let Some(rows) = st.results.as_ref() else {
        let summary = if !st.check_summary.is_empty() {
            if let Some(err) = st.lock_load_err.as_deref() {
                format!("{} · 读取锁定失败：{err}", st.check_summary)
            } else {
                st.check_summary.clone()
            }
        } else if let Some(err) = st.lock_load_err.as_deref() {
            format!("读取锁定失败：{err}")
        } else {
            String::new()
        };
        return UpdateStats {
            updatable: 0,
            locked,
            summary,
        };
    };

    let mut updatable = 0usize;
    let mut locked_avail = 0usize;
    let mut avail_total = 0usize;
    let mut current = 0usize;
    let mut no_compat = 0usize;
    let mut unknown = 0usize;

    for (i, e) in st.entries.iter().enumerate() {
        let is_locked = !locks_unknown && st.locks.contains(&jar::updates::lock_key(e));
        match rows.get(i).map(|r| &r.status) {
            Some(jar::updates::Status::Available { .. }) => {
                avail_total += 1;
                if !locks_unknown {
                    if is_locked {
                        locked_avail += 1;
                    } else {
                        updatable += 1;
                    }
                }
            }
            Some(jar::updates::Status::Current) => current += 1,
            Some(jar::updates::Status::NoCompatible) => no_compat += 1,
            Some(jar::updates::Status::Unknown(_)) | None => unknown += 1,
        }
    }

    if let Some(err) = st.lock_load_err.as_deref() {
        let mut parts = Vec::new();
        if avail_total > 0 {
            parts.push(format!("发现新版本 {avail_total}（已暂停可更新计数）"));
        } else {
            parts.push("已暂停可更新计数".to_string());
        }
        if current > 0 {
            parts.push(format!("最新 {current}"));
        }
        if no_compat > 0 {
            parts.push(format!("无兼容版 {no_compat}"));
        }
        if unknown > 0 {
            parts.push(format!("未知 {unknown}"));
        }
        parts.push(format!("读取锁定失败：{err}"));
        let env_tag = format_env_tag(&st.mc_version, &st.loader);
        let summary = if env_tag.is_empty() {
            parts.join(" · ")
        } else {
            format!("{}（{env_tag}）", parts.join(" · "))
        };
        return UpdateStats {
            updatable: 0,
            locked: 0,
            summary,
        };
    }

    let all_current =
        updatable == 0 && locked_avail == 0 && no_compat == 0 && unknown == 0 && current > 0;
    let mut parts = Vec::new();
    if all_current {
        parts.push(format!("全部 {current} 个已是最新"));
    } else {
        parts.push(format!("可更新 {updatable}"));
        if locked_avail > 0 {
            parts.push(format!("已锁定跳过 {locked_avail}"));
        }
        if current > 0 {
            parts.push(format!("最新 {current}"));
        }
        if no_compat > 0 {
            parts.push(format!("无兼容版 {no_compat}"));
        }
        if unknown > 0 {
            parts.push(format!("未知 {unknown}"));
        }
    }
    let env_tag = format_env_tag(&st.mc_version, &st.loader);
    let summary = if env_tag.is_empty() {
        parts.join(" · ")
    } else {
        format!("{}（{env_tag}）", parts.join(" · "))
    };
    UpdateStats {
        updatable,
        locked,
        summary,
    }
}

fn image_of(icon: &Option<jar::Icon>) -> (bool, slint::Image) {
    if let Some(icon) = icon {
        let len = (icon.width as usize) * (icon.height as usize) * 4;
        if icon.width > 0 && icon.height > 0 && icon.rgba.len() == len {
            let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(icon.width, icon.height);
            buf.make_mut_bytes().copy_from_slice(&icon.rgba);
            return (true, slint::Image::from_rgba8(buf));
        }
    }
    (false, slint::Image::default())
}

fn hit(e: &jar::ModEntry, q: &str, filter: i32) -> bool {
    let by_state = match filter {
        1 => !e.disabled,
        2 => e.disabled,
        _ => true,
    };
    by_state
        && (q.is_empty()
            || e.name.to_lowercase().contains(q)
            || e.id.to_lowercase().contains(q)
            || e.file.to_lowercase().contains(q)
            || e.desc.to_lowercase().contains(q))
}

/// entries 里的一条 → 列表里的一行
fn item_of(
    i: usize,
    e: &jar::ModEntry,
    selected: bool,
    locked: bool,
    locks_unknown: bool,
    row: Option<&jar::updates::Row>,
) -> ModItem {
    let (has_icon, icon) = image_of(&e.icon);
    let ver = row
        .map(|r| r.current.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| e.version.trim());
    let (source_label, update_kind, update_text, candidate_ver) = match row {
        None => (String::new(), 0, String::new(), String::new()),
        Some(r) => {
            let src = if r
                .project_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
            {
                "Modrinth".to_string()
            } else {
                "未知".to_string()
            };
            match &r.status {
                jar::updates::Status::Available { version, .. } => {
                    let v = version.trim();
                    let text = if locks_unknown {
                        format!("发现新版本 {v}（锁定读取失败，状态未知）")
                    } else if locked {
                        format!("已锁定（发现新版本 {v}）")
                    } else {
                        format!("可更新：{v}")
                    };
                    (src, 1, text, v.to_string())
                }
                jar::updates::Status::Current => (src, 2, "已是最新".to_string(), String::new()),
                jar::updates::Status::NoCompatible => {
                    (src, 3, "当前环境无兼容版本".to_string(), String::new())
                }
                jar::updates::Status::Unknown(reason) => {
                    let reason = reason.trim();
                    let text = if reason.is_empty() {
                        "无法识别来源".to_string()
                    } else {
                        format!("未知：{reason}")
                    };
                    (src, 4, text, String::new())
                }
            }
        }
    };
    ModItem {
        idx: i as i32,
        name: SharedString::from(e.name.as_str()),
        id: SharedString::from(e.id.as_str()),
        ver: SharedString::from(ver),
        desc: SharedString::from(e.desc.as_str()),
        file_name: SharedString::from(e.file.as_str()),
        disabled: e.disabled,
        selected,
        has_icon,
        icon,
        locked: !locks_unknown && locked,
        source_label: SharedString::from(source_label),
        update_kind,
        update_text: SharedString::from(update_text),
        candidate_ver: SharedString::from(candidate_ver),
    }
}

/// 列表上方的汇总文案
fn state_text(has_ver: bool, scanning: bool, total: usize, off: usize) -> String {
    if !has_ver {
        "先在主页选一个版本".to_string()
    } else if scanning {
        "正在读取 mods…".to_string()
    } else if total == 0 {
        "这个版本还没装 Mod，可以点「从文件安装」".to_string()
    } else if off > 0 {
        format!("共 {total} 个 Mod · {off} 个已禁用")
    } else {
        format!("共 {total} 个 Mod")
    }
}

fn collect_ui_snapshot() -> Option<UiSnapshot> {
    let guard = lock();
    let st = guard.as_ref()?;
    let q = st.q.to_lowercase();
    let locks_unknown = st.lock_load_err.is_some();
    let items: Vec<ModItem> = st
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| hit(e, &q, st.filter))
        .map(|(i, e)| {
            let locked = !locks_unknown && st.locks.contains(&jar::updates::lock_key(e));
            let row = st.results.as_ref().and_then(|rows| rows.get(i));
            item_of(i, e, st.sel.contains(&i), locked, locks_unknown, row)
        })
        .collect();
    let total = st.entries.len();
    let off = st.entries.iter().filter(|e| e.disabled).count();
    let sel = st.sel.len();
    let has_ver = st.has_ver;
    let scanning = st.scanning;
    let checking = st.checking;
    let stats = update_stats(st);
    let can_undo = st.has_ver && !st.scanning && st.can_undo;
    let pick_count = extract_eligible_picks(st).len();
    let batch_notice = if st.has_ver {
        get_batch_notice(&st.instance_dir)
    } else {
        String::new()
    };
    Some(UiSnapshot {
        items,
        total,
        off,
        sel,
        has_ver,
        scanning,
        checking,
        stats,
        can_undo,
        pick_count,
        batch_notice,
    })
}

fn apply_meta(u: &AppWindow, snap: &UiSnapshot, vis: usize) {
    u.set_mod_count(snap.total as i32);
    u.set_mod_off_count(snap.off as i32);
    u.set_mod_vis_count(vis as i32);
    u.set_mod_sel_count(snap.sel as i32);
    u.set_mod_state(SharedString::from(state_text(
        snap.has_ver,
        snap.scanning,
        snap.total,
        snap.off,
    )));
    u.set_mod_checking(snap.checking);
    u.set_mod_update_count(snap.stats.updatable as i32);
    u.set_mod_locked_count(snap.stats.locked as i32);
    u.set_mod_update_summary(SharedString::from(snap.stats.summary.as_str()));
    u.set_mod_can_undo(snap.can_undo);
    u.set_mod_batch_pick_count(snap.pick_count as i32);
    u.set_mod_batch_notice(SharedString::from(snap.batch_notice.as_str()));
}

/// 把当前状态刷到界面（搜索、勾选、列表、更新状态、计数）
fn rebuild(u: &AppWindow) {
    let Some(snap) = collect_ui_snapshot() else {
        return;
    };
    let vis = snap.items.len();
    apply_meta(u, &snap, vis);
    u.set_mod_items(ModelRc::new(VecModel::from(snap.items)));
}

/// 只把每行的数据就地刷一遍，不换 ModelRc：列表不会跳回顶部。
/// 可见的行和当前列表对不上（比如开关把某条筛掉了）时返回 false，交给调用方整表重建。
fn sync_rows(u: &AppWindow) -> bool {
    let Some(snap) = collect_ui_snapshot() else {
        return false;
    };
    let model = u.get_mod_items();
    if model.row_count() != snap.items.len() {
        return false;
    }
    let same = snap
        .items
        .iter()
        .enumerate()
        .all(|(row, it)| model.row_data(row).map(|cur| cur.idx == it.idx).unwrap_or(false));
    if !same {
        return false;
    }
    let vis = snap.items.len();
    apply_meta(u, &snap, vis);
    for (row, it) in snap.items.into_iter().enumerate() {
        model.set_row_data(row, it);
    }
    true
}

/// 只同步勾选状态：就地改选中标记，不重建列表，也不重算图标
fn sync_selection(u: &AppWindow) {
    let (sel, pick_count): (Vec<usize>, usize) = {
        let guard = lock();
        match guard.as_ref() {
            Some(st) => (st.sel.clone(), extract_eligible_picks(st).len()),
            None => return,
        }
    };
    let model = u.get_mod_items();
    for row in 0..model.row_count() {
        if let Some(mut it) = model.row_data(row) {
            let want = sel.contains(&(it.idx.max(0) as usize));
            if it.selected != want {
                it.selected = want;
                model.set_row_data(row, it);
            }
        }
    }
    u.set_mod_sel_count(sel.len() as i32);
    u.set_mod_batch_pick_count(pick_count as i32);
}

/// 进页时调用：读当前选中版本的 mods
pub(crate) fn enter(u: &AppWindow) {
    if let Some(msg) = bisect::busy_message_if_busy(u) {
        toast(u, &msg);
        return;
    }
    invalidate_batch_preview(u);
    let name = u.get_sel_name().to_string();
    if name.trim().is_empty() {
        let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
        let check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        *lock() = Some(ModsState::empty(gen, check_gen, false));
        u.set_mod_q(SharedString::from(""));
        u.set_mod_filter(0);
        rebuild(u);
        return;
    }
    // 每次进页回到「全部」，避免上次停在「已禁用」时看不到已启用的
    if let Some(st) = lock().as_mut() {
        st.filter = 0;
        st.sel.clear();
    }
    u.set_mod_filter(0);
    scan(u, &name);
}

fn scan(u: &AppWindow, name: &str) {
    if let Some(msg) = bisect::busy_message_if_busy(u) {
        toast(u, &msg);
        return;
    }
    let game_root = paths::game_dir();
    let version_name = name.to_string();
    let instance_dir = game_root.join("versions").join(&version_name);
    let mods_dir = dir_of(&version_name);

    // 若当前实例正在执行批量更新/撤销/恢复，不重置其状态或触发重复恢复
    if active_batch().is_some_and(|op| path_eq(&op.instance_dir, &instance_dir)) {
        rebuild(u);
        return;
    }

    invalidate_batch_preview(u);
    let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;

    // 重开 / 进页优先检查并安全恢复未完成的本事务，期间占用资源槽且不可取消；
    // 若存在跨模块冲突（游戏启动/运行、删除、共享目录补件）或资源槽被占用，
    // 不执行 recover、不抢占对方，标记 recover_pending 供冲突结束后刷新重试。
    let can_acquire_recover = instance_dir.is_dir()
        && cross_module_conflict(u, &game_root, &version_name, &mods_dir).is_none()
        && !batch_is_busy()
        && !u.get_res_dl_busy()
        && res_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
    let recover_lease = if can_acquire_recover {
        let op_gen = BATCH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        let (prog, _emitter) = DownloadSlot::Resource.start(
            u,
            &version_name,
            "Mod 批量更新",
            "正在检查未完成的批量更新恢复",
        );
        let own_cancel = Arc::clone(&prog.cancel);
        set_active_batch(ActiveBatchOp {
            op_gen,
            phase: BatchPhase::Recovering,
            game_root: game_root.clone(),
            version_name: version_name.clone(),
            instance_dir: instance_dir.clone(),
            mods_dir: mods_dir.clone(),
            cancel: Arc::clone(&own_cancel),
        });
        u.set_mod_batch_busy(true);
        u.set_mod_batch_uncancellable(true);
        u.set_mod_batch_can_cancel(false);
        Some((op_gen, own_cancel))
    } else {
        None
    };
    let recover_skipped_busy = instance_dir.is_dir() && recover_lease.is_none();

    {
        let mut guard = lock();
        let (q, filter) = guard
            .as_ref()
            .map(|st| (st.q.clone(), st.filter))
            .unwrap_or_else(|| (String::new(), 0));
        let mut next = ModsState::empty(gen, check_gen, true);
        next.q = q;
        next.filter = filter;
        next.scanning = true;
        next.recover_pending = recover_skipped_busy;
        next.game_root = game_root.clone();
        next.version_name = version_name.clone();
        next.instance_dir = instance_dir.clone();
        next.mods_dir = mods_dir.clone();
        *guard = Some(next);
    }
    // 扫描开始立即清空旧条目与旧检查结果，期间搜索/筛选不会重建陈旧列表
    rebuild(u);

    let weak = u.as_weak();
    let recover_lease_err = recover_lease.clone();
    let spawned = std::thread::Builder::new().spawn(move || {
        let mut worker_guard = recover_lease.as_ref().map(|(op_gen, cancel)| {
            BatchWorkerGuard::new(weak.clone(), *op_gen, Some(Arc::clone(cancel)))
        });
        let (mc_version, loader) = instance_game_meta(&instance_dir);
        let batch_target = jar::batch::Target {
            instance_dir: instance_dir.clone(),
            mods_dir: mods_dir.clone(),
            mc: mc_version.clone(),
            loader: loader.clone(),
        };
        let recover_res = if recover_lease.is_some() {
            Some(run_batch_recover(&batch_target))
        } else {
            None
        };
        let entries = jar::scan(&mods_dir);
        let snaps: Vec<FileSnap> = entries.iter().map(file_snap).collect();
        let locks_res = jar::updates::load_locks(&instance_dir);
        let can_undo_res = if instance_dir.is_dir() {
            run_batch_can_undo(&batch_target)
        } else {
            Ok(false)
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(g) = worker_guard.as_mut() {
                g.disarm();
            }
            let u = weak.upgrade();
            if let Some((op_gen, own_cancel)) = recover_lease {
                clear_active_batch(op_gen);
                if let Some(u) = u.as_ref() {
                    release_own_resource_slot(u, &own_cancel);
                    if !batch_is_busy() {
                        u.set_mod_batch_busy(false);
                        u.set_mod_batch_uncancellable(false);
                        u.set_mod_batch_can_cancel(false);
                    }
                }
            }
            let Some(u) = u else { return };

            let mut popup_recover_err: Option<String> = None;
            if let Some(res) = recover_res {
                match res {
                    Ok(()) => {
                        clear_recover_notice(&instance_dir);
                    }
                    Err(e) => {
                        let msg = format!(
                            "恢复未完成的 Mod 批量更新失败（备份已保留，请勿删除）：{e}"
                        );
                        log_error!("{}（实例 {}）", msg, version_name);
                        set_batch_notice(&instance_dir, NoticeKind::RecoverError, msg.clone());
                        popup_recover_err = Some(msg);
                    }
                }
            }
            let (can_undo, can_undo_err) = match can_undo_res {
                Ok(v) => (v, None),
                Err(e) => {
                    log_warn!("读取实例 {} 批量更新撤销状态失败：{e}", version_name);
                    (false, Some(format!("读取批量更新回滚记录失败：{e}")))
                }
            };
            if let Some(err) = can_undo_err.filter(|_| get_batch_notice(&instance_dir).is_empty()) {
                set_batch_notice(&instance_dir, NoticeKind::RecoverError, err);
            }

            let mut show_recover_popup = false;
            {
                let mut guard = lock();
                let Some(st) = guard.as_mut() else { return };
                if st.gen != gen {
                    let need_deferred = st.has_ver && !st.scanning && st.recover_pending;
                    drop(guard);
                    if need_deferred && !batch_is_busy() && !u.get_res_dl_busy() {
                        rescan(&u);
                    }
                    return;
                }
                let target_ok = paths::game_dir() == game_root
                    && u.get_sel_name().as_str() == version_name
                    && dir_of(&version_name) == mods_dir;
                st.scanning = false;
                if target_ok {
                    st.entries = entries;
                    st.snaps = snaps;
                    st.results = None;
                    st.sel.clear();
                    st.mc_version = mc_version;
                    st.loader = loader;
                    st.can_undo = can_undo;
                    match locks_res {
                        Ok(locks) => {
                            st.locks = locks;
                            st.lock_load_err = None;
                        }
                        Err(e) => {
                            st.locks.clear();
                            st.lock_load_err = Some(e);
                        }
                    }
                    show_recover_popup = popup_recover_err.is_some();
                } else {
                    st.has_ver = false;
                    st.entries.clear();
                    st.snaps.clear();
                    st.results = None;
                    st.locks.clear();
                    st.sel.clear();
                    st.can_undo = false;
                }
            }
            rebuild(&u);
            if let Some(msg) = popup_recover_err.filter(|_| show_recover_popup) {
                show_error_brief(&u, msg);
            }
        });
    });
    if let Err(e) = spawned {
        if let Some((op_gen, own_cancel)) = recover_lease_err {
            clear_active_batch(op_gen);
            release_own_resource_slot(u, &own_cancel);
            if !batch_is_busy() {
                u.set_mod_batch_busy(false);
                u.set_mod_batch_uncancellable(false);
                u.set_mod_batch_can_cancel(false);
            }
        }
        {
            let mut guard = lock();
            if let Some(st) = guard.as_mut().filter(|st| st.gen == gen) {
                st.scanning = false;
            }
        }
        rebuild(u);
        show_error_brief(u, format!("启动 Mod 扫描失败：{e}"));
    }
}

fn rescan(u: &AppWindow) {
    let name = u.get_sel_name().to_string();
    if name.trim().is_empty() {
        enter(u);
        return;
    }
    scan(u, &name);
}

fn run_update_check(
    ua: String,
    mc: String,
    loader: String,
    inputs: Vec<jar::updates::Input>,
) -> Vec<jar::updates::Row> {
    #[cfg(test)]
    if let Some(hook) = get_test_check_hook() {
        return hook(ua, mc, loader, inputs);
    }
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(jar::updates::check(&ua, &mc, &loader, inputs)),
        Err(e) => {
            let reason = format!("无法创建运行时：{e}");
            inputs
                .into_iter()
                .map(|_| jar::updates::Row {
                    project_id: None,
                    current: String::new(),
                    status: jar::updates::Status::Unknown(reason.clone()),
                })
                .collect()
        }
    }
}

fn entry_at(idx: i32) -> Option<jar::ModEntry> {
    let guard = lock();
    guard
        .as_ref()
        .and_then(|st| usize::try_from(idx).ok().and_then(|i| st.entries.get(i)))
        .cloned()
}

/// 把一次「启用/禁用」的结果记回状态：文件名与快照跟着变，免得下次还拿旧路径去改名，
/// 同时丢弃仍在途的旧更新检查响应；实例锁定集合不受影响。
fn mark_toggled(idx: usize, to: &Path, disabled: bool) {
    let mut guard = lock();
    let Some(st) = guard.as_mut() else { return };
    let Some(ent) = st.entries.get_mut(idx) else { return };
    ent.disabled = disabled;
    ent.path = to.to_path_buf();
    if let Some(name) = to.file_name().and_then(|s| s.to_str()) {
        ent.file = name.to_string();
    }
    let snap = file_snap(ent);
    if let Some(slot) = st.snaps.get_mut(idx) {
        *slot = snap;
    }
    if st.checking {
        st.check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        st.checking = false;
    }
}

fn visible_indices() -> Vec<usize> {
    let guard = lock();
    let Some(st) = guard.as_ref() else { return Vec::new() };
    let q = st.q.to_lowercase();
    let filter = st.filter;
    st.entries
        .iter()
        .enumerate()
        .filter(|(_, e)| hit(e, &q, filter))
        .map(|(i, _)| i)
        .collect()
}

pub(crate) fn bind_recovery(ui: &AppWindow) {
    bisect::bind(ui);
}

pub(crate) fn bind(ui: &AppWindow) {
    bisect::bind(ui);
    // 搜索
    {
        let u = ui.as_weak();
        ui.on_mod_search(move |q| {
            let Some(u) = u.upgrade() else { return };
            {
                let mut guard = lock();
                if let Some(st) = guard.as_mut() {
                    st.q = q.to_string();
                }
            }
            u.set_mod_q(q);
            rebuild(&u);
        });
    }
    // 刷新（进页、操作后由 Rust 自己调）
    {
        let u = ui.as_weak();
        ui.on_mod_refresh(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            rescan(&u);
        });
    }
    // 手动全表检查更新（只读 JAR；严格校验实例 MC 与加载器，不走资源页筛选）
    {
        let u = ui.as_weak();
        ui.on_mod_check_updates(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            invalidate_batch_preview(&u);
            let prepared = {
                let mut guard = lock();
                let Some(st) = guard.as_mut() else {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                };
                if !st.has_ver {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                }
                if st.scanning {
                    drop(guard);
                    toast(&u, "正在读取 mods，请稍候");
                    return;
                }
                if st.checking {
                    drop(guard);
                    toast(&u, "正在检查更新，请稍候");
                    return;
                }
                if !target_matches_ui(st, &u) {
                    drop(guard);
                    toast(&u, "当前版本或游戏目录已变更，请先刷新 Mod 列表");
                    return;
                }
                if st.entries.is_empty() {
                    drop(guard);
                    toast(&u, "当前没有可检查的 Mod");
                    return;
                }
                let mc = st.mc_version.trim().to_string();
                let loader = st.loader.trim().to_string();
                if mc.is_empty() || loader.is_empty() {
                    let msg = match (mc.is_empty(), loader.is_empty()) {
                        (true, true) => "无法识别当前实例的 MC 版本与加载器，不能检查更新",
                        (true, false) => "无法识别当前实例的 MC 版本，不能检查更新",
                        (false, true) => "当前实例未识别到模组加载器，不能检查更新",
                        (false, false) => unreachable!(),
                    };
                    st.results = None;
                    st.check_summary = msg.to_string();
                    drop(guard);
                    if !sync_rows(&u) {
                        rebuild(&u);
                    }
                    toast(&u, msg);
                    return;
                }
                // 检查开始前核对上次扫描快照（path/exists/size/mtime/首尾摘要及目录文件集），
                // 发现任何漂移立即清空旧结果、触发重扫并终止本次检查，绝不覆盖旧快照套用旧条目。
                if has_mods_drift(st) {
                    let ver = st.version_name.clone();
                    st.results = None;
                    drop(guard);
                    toast(&u, "检测到 mods 目录已变化，正在重新扫描…");
                    scan(&u, &ver);
                    return;
                }
                let files_snap = st.snaps.clone();
                let inputs: Vec<jar::updates::Input> = files_snap
                    .iter()
                    .map(|s| jar::updates::Input {
                        path: s.path.clone(),
                        size: s.size,
                    })
                    .collect();
                let check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
                st.check_gen = check_gen;
                st.checking = true;
                st.results = None;
                st.check_summary.clear();
                let target = CheckTarget {
                    scan_gen: st.gen,
                    check_gen,
                    game_root: st.game_root.clone(),
                    version_name: st.version_name.clone(),
                    instance_dir: st.instance_dir.clone(),
                    mods_dir: st.mods_dir.clone(),
                    mc,
                    loader,
                    files: files_snap,
                    retry_locks: st.lock_load_err.is_some(),
                };
                (target, inputs)
            };

            if !sync_rows(&u) {
                rebuild(&u);
            }

            let (target, inputs) = prepared;
            let check_gen = target.check_gen;
            let ua = modrinth_ua(&settings::Settings::load());
            let weak = u.as_weak();
            let spawned = std::thread::Builder::new().spawn(move || {
                let reloaded_locks = if target.retry_locks {
                    Some(jar::updates::load_locks(&target.instance_dir))
                } else {
                    None
                };
                let rows = run_update_check(ua, target.mc.clone(), target.loader.clone(), inputs);
                let disk_ok = snaps_match_disk(&target.mods_dir, &target.files);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    {
                        let mut guard = lock();
                        let Some(st) = guard.as_mut() else { return };
                        if st.gen != target.scan_gen || st.check_gen != target.check_gen {
                            return;
                        }
                        let still_valid = st.has_ver
                            && !st.scanning
                            && st.game_root == target.game_root
                            && st.instance_dir == target.instance_dir
                            && st.mods_dir == target.mods_dir
                            && st.version_name == target.version_name
                            && st.mc_version == target.mc
                            && st.loader == target.loader
                            && target_matches_ui(st, &u)
                            && st.snaps == target.files
                            && disk_ok
                            && !has_mods_drift(st);
                        st.checking = false;
                        if still_valid {
                            if let Some(res) = reloaded_locks {
                                if st.lock_load_err.is_some() {
                                    match res {
                                        Ok(locks) => {
                                            st.locks = locks;
                                            st.lock_load_err = None;
                                        }
                                        Err(e) => {
                                            st.locks.clear();
                                            st.lock_load_err = Some(e);
                                        }
                                    }
                                }
                            }
                            st.results = Some(rows);
                            st.check_summary.clear();
                        }
                    }
                    if !sync_rows(&u) {
                        rebuild(&u);
                    }
                });
            });
            if let Err(e) = spawned {
                {
                    let mut guard = lock();
                    if let Some(st) = guard.as_mut().filter(|st| st.check_gen == check_gen) {
                        st.checking = false;
                        st.check_summary = format!("启动更新检查失败：{e}");
                    }
                }
                if !sync_rows(&u) {
                    rebuild(&u);
                }
                show_error_brief(&u, format!("启动更新检查失败：{e}"));
            }
        });
    }
    // 行级锁定切换：显式操作、原子保存成功后才更新内存与 UI，失败提示且不假成功
    {
        let u = ui.as_weak();
        ui.on_mod_toggle_lock(move |idx| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            let prep = {
                let guard = lock();
                let Some(st) = guard.as_ref() else { return };
                if !st.has_ver || st.scanning {
                    return;
                }
                if !target_matches_ui(st, &u) {
                    drop(guard);
                    toast(&u, "当前版本或游戏目录已变更，请先刷新 Mod 列表");
                    return;
                }
                let Some(entry) = usize::try_from(idx).ok().and_then(|i| st.entries.get(i)) else {
                    return;
                };
                (
                    st.gen,
                    st.instance_dir.clone(),
                    entry.name.clone(),
                    jar::updates::lock_key(entry),
                    st.locks.clone(),
                    st.lock_load_err.is_some(),
                )
            };
            let (snap_gen, instance_dir, mod_name, key, mut next_locks, had_load_err) = prep;
            if had_load_err {
                match jar::updates::load_locks(&instance_dir) {
                    Ok(loaded) => next_locks = loaded,
                    Err(err) => {
                        {
                            let mut guard = lock();
                            if let Some(st) = guard
                                .as_mut()
                                .filter(|st| st.gen == snap_gen && st.instance_dir == instance_dir)
                            {
                                st.locks.clear();
                                st.lock_load_err = Some(err.clone());
                            }
                        }
                        if !sync_rows(&u) {
                            rebuild(&u);
                        }
                        show_error_brief(&u, format!("读取 Mod 锁定状态失败：{err}"));
                        return;
                    }
                }
            }
            let want_locked = if next_locks.contains(&key) {
                next_locks.remove(&key);
                false
            } else {
                next_locks.insert(key);
                true
            };
            if let Err(err) = jar::updates::save_locks(&instance_dir, &next_locks) {
                show_error_brief(&u, format!("保存 Mod 锁定失败：{err}"));
                return;
            }
            let applied = {
                let mut guard = lock();
                match guard.as_mut() {
                    Some(st)
                        if st.gen == snap_gen
                            && st.instance_dir == instance_dir
                            && target_matches_ui(st, &u) =>
                    {
                        st.locks = next_locks;
                        st.lock_load_err = None;
                        true
                    }
                    _ => false,
                }
            };
            if applied {
                invalidate_batch_preview(&u);
                if !sync_rows(&u) {
                    rebuild(&u);
                }
                toast(
                    &u,
                    &format!(
                        "{} {}",
                        if want_locked { "已锁定" } else { "已解锁" },
                        mod_name
                    ),
                );
            }
        });
    }
    // 打开 mods 文件夹
    {
        let u = ui.as_weak();
        ui.on_mod_open_dir(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_sel_name().to_string();
            if name.trim().is_empty() {
                toast(&u, "先在主页选一个版本");
                return;
            }
            open_path(&dir_of(&name), false);
        });
    }
    // 从文件安装
    {
        let u = ui.as_weak();
        ui.on_mod_pick_file(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_sel_name().to_string();
            if name.trim().is_empty() {
                toast(&u, "先在主页选一个版本");
                return;
            }
            let dir = dir_of(&name);
            let game_root = paths::game_dir();
            if let Some(msg) = mods_dir_is_busy(&dir)
                .or_else(|| {
                    crate::ui::version::cloning::busy_conflict_for_mods(&u, &game_root, &name, &dir)
                })
                .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                .or_else(|| crate::ui::version::health::busy_message_if_busy(&u))
                .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
                .or_else(|| current_mods_busy_msg(&u))
            {
                toast(&u, &msg);
                return;
            }
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("选择要安装的 Mod")
                    .add_filter("Mod", &["jar"])
                    .pick_file();
                let Some(path) = picked else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if let Some(msg) = crate::ui::resource::busy_message(&u)
                        .or_else(|| mods_dir_is_busy(&dir))
                        .or_else(|| {
                            crate::ui::version::cloning::busy_conflict_for_mods(
                                &u, &game_root, &name, &dir,
                            )
                        })
                        .or_else(|| crate::ui::version::saves::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::version::health::busy_message_if_busy(&u))
                        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
                    {
                        toast(&u, &msg);
                        return;
                    }
                    match jar::install_file(&path, &dir) {
                        Ok(dst) => {
                            let file = dst
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Mod")
                                .to_string();
                            toast(&u, &format!("已安装 {file}"));
                            rescan(&u);
                        }
                        Err(e) => show_error_brief(&u, format!("安装 Mod 失败：{e}")),
                    }
                });
            });
        });
    }
    // 筛选：全部 / 启用中 / 已禁用
    {
        let u = ui.as_weak();
        ui.on_mod_filter_set(move |f| {
            let Some(u) = u.upgrade() else { return };
            let f = f.clamp(0, 2);
            if let Some(st) = lock().as_mut() {
                st.filter = f;
            }
            u.set_mod_filter(f);
            rebuild(&u);
        });
    }
    // 勾选单个
    {
        let u = ui.as_weak();
        ui.on_mod_select(move |idx| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            {
                let mut guard = lock();
                if let Some(st) = guard.as_mut() {
                    if let Some(idx) = usize::try_from(idx).ok().filter(|&i| i < st.entries.len()) {
                        if let Some(pos) = st.sel.iter().position(|&x| x == idx) {
                            st.sel.remove(pos);
                        } else {
                            st.sel.push(idx);
                        }
                    }
                }
            }
            invalidate_batch_preview(&u);
            sync_selection(&u);
        });
    }
    // 全选 / 取消全选（按当前搜索结果）
    {
        let u = ui.as_weak();
        ui.on_mod_select_all(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            let all = visible_indices();
            {
                let mut guard = lock();
                if let Some(st) = guard.as_mut() {
                    let every = !all.is_empty() && all.iter().all(|i| st.sel.contains(i));
                    if every {
                        st.sel.clear();
                    } else {
                        st.sel = all;
                    }
                }
            }
            invalidate_batch_preview(&u);
            sync_selection(&u);
        });
    }
    // 清空勾选
    {
        let u = ui.as_weak();
        ui.on_mod_clear_sel(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            if let Some(st) = lock().as_mut() {
                st.sel.clear();
            }
            invalidate_batch_preview(&u);
            sync_selection(&u);
        });
    }
    // 详情：跳到「资源下载」里这个 Mod 的 Modrinth 页面（先按 jar 反查项目）
    {
        let u = ui.as_weak();
        ui.on_mod_detail(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let Some(e) = entry_at(idx) else { return };
            crate::ui::resource::open_mod(&u, &e);
        });
    }
    // 详情里「打开所在文件夹」
    {
        let u = ui.as_weak();
        ui.on_mod_detail_folder(move || {
            let Some(_u) = u.upgrade() else { return };
            if let Some(e) = entry_at(DETAIL_IDX.load(Ordering::Relaxed)) {
                open_path(&e.path, true);
            }
        });
    }
    // 单条禁用 / 启用（列表里的开关）
    {
        let u = ui.as_weak();
        ui.on_mod_toggle(move |idx| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(e) = entry_at(idx) else { return };
            if let Some(msg) = e.path.parent().and_then(mods_dir_is_busy) {
                toast(&u, &msg);
                return;
            }
            let target = !e.disabled;
            match jar::set_disabled(&e, target) {
                Ok(to) => {
                    // 只改这一条的状态与文件名，不整表重扫：列表停在原处，不跳回顶部
                    mark_toggled(idx.max(0) as usize, &to, target);
                    invalidate_batch_preview(&u);
                    if !sync_rows(&u) {
                        rebuild(&u);
                    }
                    toast(
                        &u,
                        &format!(
                            "{} {}",
                            if target { "已禁用" } else { "已启用" },
                            e.name
                        ),
                    );
                }
                Err(err) => show_error_brief(&u, format!("操作 Mod 失败：{err}")),
            }
        });
    }
    // 单条卸载：先弹确认
    {
        let u = ui.as_weak();
        ui.on_mod_uninstall(move |idx| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            let Some(e) = entry_at(idx) else { return };
            u.set_mod_del_idx(idx);
            u.set_mod_del_tip(SharedString::from(format!(
                "将删除「{}」（{}），文件会从 mods 目录里移除，不可恢复。",
                e.name, e.file
            )));
            u.set_show_mod_del(true);
        });
    }
    // 批量：0 启用 / 1 禁用 / 2 卸载（卸载先确认）
    {
        let u = ui.as_weak();
        ui.on_mod_batch(move |kind| {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                toast(&u, &msg);
                return;
            }
            let sel: Vec<usize> = {
                let guard = lock();
                guard.as_ref().map(|st| st.sel.clone()).unwrap_or_default()
            };
            if sel.is_empty() {
                return;
            }
            if kind == 2 {
                u.set_mod_del_idx(-1);
                u.set_mod_del_tip(SharedString::from(format!(
                    "将删除选中的 {} 个 Mod 文件，不可恢复。",
                    sel.len()
                )));
                u.set_show_mod_del(true);
                return;
            }
            let disabled = kind == 1;
            let (mut ok, mut fail) = (0usize, 0usize);
            for idx in sel {
                if let Some(e) = entry_at(idx as i32) {
                    if e.disabled == disabled {
                        ok += 1;
                        continue;
                    }
                    match jar::set_disabled(&e, disabled) {
                        Ok(to) => {
                            mark_toggled(idx, &to, disabled);
                            ok += 1;
                        }
                        Err(_) => fail += 1,
                    }
                }
            }
            invalidate_batch_preview(&u);
            // 就地刷行，别整表重扫把列表滚回顶部
            if !sync_rows(&u) {
                rebuild(&u);
            }
            let verb = if disabled { "禁用" } else { "启用" };
            if fail == 0 {
                toast(&u, &format!("已{verb} {ok} 个 Mod"));
            } else {
                toast(&u, &format!("已{verb} {ok} 个，{fail} 个失败"));
            }
        });
    }
    // 确认卸载
    {
        let u = ui.as_weak();
        ui.on_mod_del_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = current_mods_busy_msg(&u) {
                u.set_show_mod_del(false);
                toast(&u, &msg);
                return;
            }
            let idx = u.get_mod_del_idx();
            let targets: Vec<jar::ModEntry> = if idx >= 0 {
                entry_at(idx).into_iter().collect()
            } else {
                let sel = {
                    let guard = lock();
                    guard.as_ref().map(|st| st.sel.clone()).unwrap_or_default()
                };
                sel.iter().filter_map(|&i| entry_at(i as i32)).collect()
            };
            if targets.is_empty() {
                u.set_show_mod_del(false);
                return;
            }
            for e in &targets {
                if let Some(msg) = e.path.parent().and_then(mods_dir_is_busy) {
                    u.set_show_mod_del(false);
                    toast(&u, &msg);
                    return;
                }
            }
            let (mut ok, mut fail) = (0usize, 0usize);
            for e in &targets {
                match jar::remove(e) {
                    Ok(_) => ok += 1,
                    Err(_) => fail += 1,
                }
            }
            u.set_show_mod_del(false);
            if fail == 0 {
                if targets.len() == 1 {
                    toast(&u, &format!("已卸载 {}", targets[0].name));
                } else {
                    toast(&u, &format!("已卸载 {ok} 个 Mod"));
                }
            } else {
                toast(&u, &format!("已卸载 {ok} 个，{fail} 个失败"));
            }
            rescan(&u);
        });
    }
    // 批量更新：复用 ModsState.sel，仅提取 G06 Available 且 project 明确、未锁定的项，后台生成预览
    {
        let u = ui.as_weak();
        ui.on_mod_batch_update(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::version::health::busy_message_if_busy(&u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u)) {
                toast(&u, &msg);
                return;
            }
            if batch_is_busy() || u.get_mod_batch_busy() {
                toast(&u, "正在执行 Mod 批量更新或回滚，请稍候");
                return;
            }
            if u.get_res_dl_busy()
                || res_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            {
                toast(&u, "正在执行其他资源下载任务，请等待完成后再批量更新");
                return;
            }

            let snap = {
                let guard = lock();
                let Some(st) = guard.as_ref() else {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                };
                if !st.has_ver {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                }
                if st.scanning {
                    drop(guard);
                    toast(&u, "正在读取 mods，请稍候");
                    return;
                }
                if st.checking {
                    drop(guard);
                    toast(&u, "正在检查更新，请等待检查完成后再批量更新");
                    return;
                }
                if st.recover_pending {
                    drop(guard);
                    toast(&u, "存在待检查的批量更新恢复状态，请先刷新列表");
                    return;
                }
                if let Some(err) = st.lock_load_err.clone() {
                    drop(guard);
                    show_error_brief(&u, format!("读取 Mod 锁定状态失败，禁止执行批量更新：{err}"));
                    return;
                }
                if !target_matches_ui(st, &u) {
                    drop(guard);
                    toast(&u, "当前版本或游戏目录已变更，请先刷新 Mod 列表");
                    return;
                }
                if st.results.is_none() {
                    drop(guard);
                    toast(&u, "请先点击「检查更新」获取兼容更新列表");
                    return;
                }
                if has_mods_drift(st) {
                    let ver = st.version_name.clone();
                    drop(guard);
                    toast(&u, "检测到 mods 目录已变化，正在重新扫描…");
                    scan(&u, &ver);
                    return;
                }
                let mc = st.mc_version.trim().to_string();
                let loader = st.loader.trim().to_string();
                if mc.is_empty() || loader.is_empty() {
                    drop(guard);
                    toast(&u, "无法识别当前实例的 MC 版本或加载器，禁止批量更新");
                    return;
                }
                let picks = extract_eligible_picks(st);
                if picks.is_empty() {
                    drop(guard);
                    toast(&u, "所选 Mod 中没有未锁定的可更新项");
                    return;
                }
                let isolated = settings::Settings::load().version_isolation;
                BatchSnapshot {
                    scan_gen: st.gen,
                    check_gen: st.check_gen,
                    game_root: st.game_root.clone(),
                    version_name: st.version_name.clone(),
                    isolated,
                    target: jar::batch::Target {
                        instance_dir: st.instance_dir.clone(),
                        mods_dir: st.mods_dir.clone(),
                        mc,
                        loader,
                    },
                    files: st.snaps.clone(),
                    selected_indices: selected_indices_sorted(st),
                    locks: st.locks.clone(),
                    picks,
                }
            };

            if let Some(msg) =
                cross_module_conflict(&u, &snap.game_root, &snap.version_name, &snap.target.mods_dir)
            {
                toast(&u, &msg);
                return;
            }

            let preview_gen = PREVIEW_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            PENDING_BATCH.take();
            let op_gen = BATCH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let (prog, _emitter) = DownloadSlot::Resource.start(
                &u,
                &snap.version_name,
                "Mod 批量更新",
                "正在解析批量更新计划",
            );
            let own_cancel = Arc::clone(&prog.cancel);
            set_active_batch(ActiveBatchOp {
                op_gen,
                phase: BatchPhase::Preview,
                game_root: snap.game_root.clone(),
                version_name: snap.version_name.clone(),
                instance_dir: snap.target.instance_dir.clone(),
                mods_dir: snap.target.mods_dir.clone(),
                cancel: Arc::clone(&own_cancel),
            });

            reset_batch_dialog_ui(&u);
            u.set_mod_batch_busy(true);
            u.set_mod_batch_uncancellable(false);
            u.set_mod_batch_phase(SharedString::from("preview"));
            u.set_mod_batch_can_cancel(true);
            u.set_mod_batch_can_confirm(false);
            u.set_mod_batch_target(SharedString::from(format_batch_target(
                &snap.version_name,
                &snap.target.mc,
                &snap.target.loader,
                snap.isolated,
                &snap.target.mods_dir,
            )));
            u.set_mod_batch_status(SharedString::from(format!(
                "正在解析 {} 个未锁定 Mod 的更新与依赖，请稍候…",
                snap.picks.len()
            )));
            u.set_show_mod_batch(true);

            let ua = modrinth_ua(&settings::Settings::load());
            let weak = u.as_weak();
            let own_cancel_err = Arc::clone(&own_cancel);
            let target_bg = snap.target.clone();
            let picks_bg = snap.picks.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut worker_guard =
                    BatchWorkerGuard::new(weak.clone(), op_gen, Some(Arc::clone(&own_cancel)));
                let res = run_batch_preview(target_bg, picks_bg, ua, &prog);
                let cancelled = prog.cancelled();
                let _ = slint::invoke_from_event_loop(move || {
                    worker_guard.disarm();
                    clear_active_batch(op_gen);
                    let Some(u) = weak.upgrade() else { return };
                    release_own_resource_slot(&u, &own_cancel);
                    u.set_mod_batch_busy(false);
                    u.set_mod_batch_uncancellable(false);
                    u.set_mod_batch_can_cancel(false);

                    let current_gen = PREVIEW_GEN.load(Ordering::Relaxed);
                    let still_valid = current_gen == preview_gen && {
                        let guard = lock();
                        guard
                            .as_ref()
                            .is_some_and(|st| snapshot_matches_state(&snap, st, &u))
                    };
                    if !still_valid {
                        drop(res);
                        if u.get_mod_batch_phase().as_str() == "preview" {
                            reset_batch_dialog_ui(&u);
                        }
                        return;
                    }

                    match res {
                        Ok(preview) if !cancelled => {
                            let has_conflicts = !preview.conflicts.is_empty();
                            let plan = if has_conflicts { None } else { preview.plan };
                            let can_confirm = !has_conflicts && plan.is_some();
                            let status = if has_conflicts {
                                "检测到依赖或文件冲突，无法确认更新，请先处理冲突后重试。".to_string()
                            } else if !can_confirm {
                                "未生成可执行的批量更新计划，无法确认。".to_string()
                            } else {
                                format!(
                                    "共新增 {} 项，替换 {} 项；确认后将自动备份旧文件并支持撤销。",
                                    preview.added.len(),
                                    preview.replaced.len()
                                )
                            };
                            u.set_mod_batch_added(set_string_list(&preview.added));
                            u.set_mod_batch_replaced(set_string_list(&preview.replaced));
                            u.set_mod_batch_conflicts(set_string_list(&preview.conflicts));
                            u.set_mod_batch_can_confirm(can_confirm);
                            u.set_mod_batch_can_cancel(false);
                            u.set_mod_batch_phase(SharedString::from("ready"));
                            u.set_mod_batch_status(SharedString::from(status));
                            u.set_show_mod_batch(true);
                            PENDING_BATCH.set(Some(PendingBatchPreview {
                                preview_gen,
                                snapshot: snap,
                                plan,
                                has_conflicts,
                            }));
                        }
                        Ok(_) => {
                            reset_batch_dialog_ui(&u);
                            toast(&u, "已取消批量更新预览");
                        }
                        Err(e) if cancelled && is_pure_cancel(&e) => {
                            reset_batch_dialog_ui(&u);
                            toast(&u, "已取消批量更新预览");
                        }
                        Err(e) => {
                            reset_batch_dialog_ui(&u);
                            show_error_brief(&u, format!("生成批量更新预览失败：{e}"));
                        }
                    }
                });
            });
            if let Err(e) = spawned {
                clear_active_batch(op_gen);
                release_own_resource_slot(&u, &own_cancel_err);
                u.set_mod_batch_busy(false);
                u.set_mod_batch_uncancellable(false);
                reset_batch_dialog_ui(&u);
                show_error_brief(&u, format!("启动批量更新预览失败：{e}"));
            }
        });
    }
    // 确认批量更新：一次消费 BatchPlan，再次核验目标/快照/冲突，后台 apply
    {
        let u = ui.as_weak();
        ui.on_mod_batch_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::version::health::busy_message_if_busy(&u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u)) {
                toast(&u, &msg);
                return;
            }
            if batch_is_busy() || u.get_mod_batch_busy() {
                toast(&u, "正在执行 Mod 批量更新或回滚，请稍候");
                return;
            }
            let Some(pending) = PENDING_BATCH.take() else {
                reset_batch_dialog_ui(&u);
                toast(&u, "预览计划已失效或已执行，请重新生成预览");
                return;
            };
            if pending.has_conflicts {
                drop(pending.plan);
                u.set_mod_batch_can_confirm(false);
                toast(&u, "当前预览存在冲突，不可确认更新");
                return;
            }
            let Some(plan) = pending.plan else {
                u.set_mod_batch_can_confirm(false);
                toast(&u, "未生成可执行的批量更新计划，无法确认");
                return;
            };
            let current_gen = PREVIEW_GEN.load(Ordering::Relaxed);
            let snap = pending.snapshot;
            let still_valid = current_gen == pending.preview_gen && {
                let guard = lock();
                guard
                    .as_ref()
                    .is_some_and(|st| snapshot_matches_state(&snap, st, &u))
            };
            if !still_valid {
                drop(plan);
                reset_batch_dialog_ui(&u);
                toast(&u, "目标实例、目录、隔离设置、选择或 Mod 文件已变更，旧预览已失效");
                return;
            }
            if let Some(msg) =
                cross_module_conflict(&u, &snap.game_root, &snap.version_name, &snap.target.mods_dir)
            {
                drop(plan);
                reset_batch_dialog_ui(&u);
                toast(&u, &msg);
                return;
            }
            if u.get_res_dl_busy()
                || res_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            {
                drop(plan);
                reset_batch_dialog_ui(&u);
                toast(&u, "正在执行其他资源下载任务，请等待完成后重新生成预览");
                return;
            }

            let op_gen = BATCH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let (prog, emitter) = DownloadSlot::Resource.start(
                &u,
                &snap.version_name,
                "Mod 批量更新",
                "正在下载并应用 Mod 批量更新",
            );
            let own_cancel = Arc::clone(&prog.cancel);
            set_active_batch(ActiveBatchOp {
                op_gen,
                phase: BatchPhase::Applying,
                game_root: snap.game_root.clone(),
                version_name: snap.version_name.clone(),
                instance_dir: snap.target.instance_dir.clone(),
                mods_dir: snap.target.mods_dir.clone(),
                cancel: Arc::clone(&own_cancel),
            });

            u.set_mod_batch_busy(true);
            u.set_mod_batch_uncancellable(false);
            u.set_mod_batch_phase(SharedString::from("applying"));
            u.set_mod_batch_can_confirm(false);
            u.set_mod_batch_can_cancel(true);
            u.set_mod_batch_status(SharedString::from("正在下载并应用批量更新，可随时取消…"));
            push_log(
                &u,
                &format!(
                    "[Glaze] 开始批量更新 {} 的 {} 个 Mod",
                    snap.version_name,
                    snap.picks.len()
                ),
            );

            let weak = u.as_weak();
            let own_cancel_err = Arc::clone(&own_cancel);
            let target_bg = snap.target.clone();
            let version_name = snap.version_name.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut worker_guard =
                    BatchWorkerGuard::new(weak.clone(), op_gen, Some(Arc::clone(&own_cancel)));
                let res = run_batch_apply(plan, &prog, &emitter);
                let cancelled = prog.cancelled();
                let can_undo_res = run_batch_can_undo(&target_bg);
                let _ = slint::invoke_from_event_loop(move || {
                    worker_guard.disarm();
                    clear_active_batch(op_gen);
                    let Some(u) = weak.upgrade() else { return };
                    release_own_resource_slot(&u, &own_cancel);
                    u.set_mod_batch_busy(false);
                    u.set_mod_batch_uncancellable(false);
                    reset_batch_dialog_ui(&u);

                    let (same_instance, same_mods_dir) = {
                        let guard = lock();
                        match guard.as_ref() {
                            Some(st) if st.has_ver && target_matches_ui(st, &u) => (
                                path_eq(&st.instance_dir, &target_bg.instance_dir),
                                path_eq(&st.mods_dir, &target_bg.mods_dir),
                            ),
                            _ => (false, false),
                        }
                    };

                    match res {
                        Ok(()) => {
                            clear_batch_notice(&target_bg.instance_dir);
                            if let Err(ce) = &can_undo_res {
                                let msg = format!("读取批量更新回滚记录失败：{ce}");
                                set_batch_notice(
                                    &target_bg.instance_dir,
                                    NoticeKind::BatchError,
                                    msg,
                                );
                            }
                            if same_instance {
                                if let Ok(v) = can_undo_res {
                                    u.set_mod_can_undo(v);
                                }
                                u.set_mod_batch_notice(SharedString::from(
                                    get_batch_notice(&target_bg.instance_dir).as_str(),
                                ));
                            }
                            push_log(&u, &format!("[Glaze] {} Mod 批量更新完成", version_name));
                            toast(&u, "Mod 批量更新完成");
                            if same_mods_dir {
                                rescan(&u);
                            }
                        }
                        Err(e) if cancelled && is_pure_cancel(&e) => {
                            push_log(&u, &format!("[Glaze] 已取消 {} 的 Mod 批量更新", version_name));
                            toast(&u, "已取消批量更新");
                            if same_mods_dir {
                                rescan(&u);
                            }
                        }
                        Err(e) => {
                            let msg = format!("批量更新失败（如已生成备份请保留并核对）：{e}");
                            set_batch_notice(
                                &target_bg.instance_dir,
                                NoticeKind::BatchError,
                                msg.clone(),
                            );
                            if same_instance {
                                if let Ok(v) = can_undo_res {
                                    u.set_mod_can_undo(v);
                                }
                                u.set_mod_batch_notice(SharedString::from(msg.as_str()));
                            }
                            push_log(&u, &format!("[Glaze] {} 批量更新失败：{e}", version_name));
                            show_error_brief(&u, msg);
                            if same_mods_dir {
                                rescan(&u);
                            }
                        }
                    }
                });
            });
            if let Err(e) = spawned {
                clear_active_batch(op_gen);
                release_own_resource_slot(&u, &own_cancel_err);
                u.set_mod_batch_busy(false);
                u.set_mod_batch_uncancellable(false);
                reset_batch_dialog_ui(&u);
                show_error_brief(&u, format!("启动批量更新任务失败：{e}"));
            }
        });
    }
    // 取消批量更新预览或执行：严格验证归属，不取消无关任务，且回滚/恢复过程不可取消
    {
        let u = ui.as_weak();
        ui.on_mod_batch_cancel(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_mod_batch_uncancellable()
                || active_batch().is_some_and(|op| op.phase.is_uncancellable())
            {
                toast(&u, "正在执行回滚或恢复，请等待完成，不可取消");
                return;
            }
            if let Some(op) = active_batch()
                .filter(|op| matches!(op.phase, BatchPhase::Preview | BatchPhase::Applying))
            {
                op.cancel.store(true, Ordering::Relaxed);
                let owns_slot = {
                    let slot = res_slot().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(prog) = slot
                        .as_ref()
                        .filter(|p| Arc::ptr_eq(&p.cancel, &op.cancel))
                    {
                        prog.cancel.store(true, Ordering::Relaxed);
                        prog.set_label("正在取消…");
                        true
                    } else {
                        false
                    }
                };
                if owns_slot {
                    let mut task = u.get_resource_task();
                    task.cancelling = true;
                    task.stage = "正在取消…".into();
                    task.speed = SharedString::default();
                    u.set_resource_task(task);
                }
                if op.phase == BatchPhase::Preview {
                    PREVIEW_GEN.fetch_add(1, Ordering::Relaxed);
                }
                u.set_mod_batch_can_cancel(false);
                u.set_mod_batch_status(SharedString::from("正在取消…"));
                toast(&u, "正在取消批量更新…");
                return;
            }
            // 未在后台运行：仅关闭预览弹窗并丢弃计划，绝不触碰无关的资源下载任务
            invalidate_batch_preview(&u);
            reset_batch_dialog_ui(&u);
        });
    }
    // 撤销上次批量更新：后台执行、不可取消、完成后刷新列表；回滚失败时保留错误与备份提醒
    {
        let u = ui.as_weak();
        ui.on_mod_batch_undo(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::version::health::busy_message_if_busy(&u).or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u)) {
                toast(&u, &msg);
                return;
            }
            if batch_is_busy() || u.get_mod_batch_busy() {
                toast(&u, "正在执行 Mod 批量更新或回滚，请稍候");
                return;
            }
            if u.get_res_dl_busy()
                || res_slot()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            {
                toast(&u, "正在执行其他资源下载任务，请等待完成后再撤销");
                return;
            }

            let prep = {
                let guard = lock();
                let Some(st) = guard.as_ref() else {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                };
                if !st.has_ver {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                }
                if st.scanning || st.checking {
                    drop(guard);
                    toast(&u, "正在扫描或检查更新，请稍候");
                    return;
                }
                if st.recover_pending {
                    drop(guard);
                    toast(&u, "存在待检查的批量更新恢复状态，请先刷新列表");
                    return;
                }
                if !target_matches_ui(st, &u) {
                    drop(guard);
                    toast(&u, "当前版本或游戏目录已变更，请先刷新 Mod 列表");
                    return;
                }
                if !st.can_undo {
                    drop(guard);
                    toast(&u, "当前实例没有可撤销的批量更新记录");
                    return;
                }
                let isolated = settings::Settings::load().version_isolation;
                (
                    st.game_root.clone(),
                    st.version_name.clone(),
                    isolated,
                    jar::batch::Target {
                        instance_dir: st.instance_dir.clone(),
                        mods_dir: st.mods_dir.clone(),
                        mc: st.mc_version.clone(),
                        loader: st.loader.clone(),
                    },
                )
            };
            let (game_root, version_name, isolated, target) = prep;
            if let Some(msg) =
                cross_module_conflict(&u, &game_root, &version_name, &target.mods_dir)
            {
                toast(&u, &msg);
                return;
            }

            invalidate_batch_preview(&u);
            let op_gen = BATCH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
            let (prog, _emitter) = DownloadSlot::Resource.start(
                &u,
                &version_name,
                "Mod 批量撤销",
                "正在撤销上次批量更新，不可取消",
            );
            let own_cancel = Arc::clone(&prog.cancel);
            set_active_batch(ActiveBatchOp {
                op_gen,
                phase: BatchPhase::Undoing,
                game_root: game_root.clone(),
                version_name: version_name.clone(),
                instance_dir: target.instance_dir.clone(),
                mods_dir: target.mods_dir.clone(),
                cancel: Arc::clone(&own_cancel),
            });

            reset_batch_dialog_ui(&u);
            u.set_mod_batch_busy(true);
            u.set_mod_batch_uncancellable(true);
            u.set_mod_batch_phase(SharedString::from("undoing"));
            u.set_mod_batch_can_cancel(false);
            u.set_mod_batch_can_confirm(false);
            u.set_mod_batch_target(SharedString::from(format_batch_target(
                &version_name,
                &target.mc,
                &target.loader,
                isolated,
                &target.mods_dir,
            )));
            u.set_mod_batch_status(SharedString::from(
                "正在撤销上次批量更新并恢复旧文件与启用状态，回滚过程不可取消…",
            ));
            u.set_show_mod_batch(true);
            push_log(&u, &format!("[Glaze] 开始撤销 {} 的上次 Mod 批量更新", version_name));

            let weak = u.as_weak();
            let own_cancel_err = Arc::clone(&own_cancel);
            let target_bg = target.clone();
            let version_bg = version_name.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut worker_guard =
                    BatchWorkerGuard::new(weak.clone(), op_gen, Some(Arc::clone(&own_cancel)));
                let res = run_batch_undo(&target_bg);
                let can_undo_res = run_batch_can_undo(&target_bg);
                let _ = slint::invoke_from_event_loop(move || {
                    worker_guard.disarm();
                    clear_active_batch(op_gen);
                    let Some(u) = weak.upgrade() else { return };
                    release_own_resource_slot(&u, &own_cancel);
                    u.set_mod_batch_busy(false);
                    u.set_mod_batch_uncancellable(false);
                    reset_batch_dialog_ui(&u);

                    let (same_instance, same_mods_dir) = {
                        let guard = lock();
                        match guard.as_ref() {
                            Some(st) if st.has_ver && target_matches_ui(st, &u) => (
                                path_eq(&st.instance_dir, &target_bg.instance_dir),
                                path_eq(&st.mods_dir, &target_bg.mods_dir),
                            ),
                            _ => (false, false),
                        }
                    };

                    match res {
                        Ok(()) => {
                            clear_batch_notice(&target_bg.instance_dir);
                            if same_instance {
                                u.set_mod_can_undo(can_undo_res.unwrap_or(false));
                                u.set_mod_batch_notice(SharedString::default());
                            }
                            push_log(
                                &u,
                                &format!("[Glaze] 已撤销 {} 的上次 Mod 批量更新", version_bg),
                            );
                            toast(&u, "已撤销上次批量更新");
                            if same_mods_dir {
                                rescan(&u);
                            }
                        }
                        Err(e) => {
                            let msg = format!(
                                "撤销上次批量更新失败（备份已保留，请勿删除备份目录）：{e}"
                            );
                            set_batch_notice(
                                &target_bg.instance_dir,
                                NoticeKind::BatchError,
                                msg.clone(),
                            );
                            if same_instance {
                                if let Ok(v) = can_undo_res {
                                    u.set_mod_can_undo(v);
                                }
                                u.set_mod_batch_notice(SharedString::from(msg.as_str()));
                            }
                            push_log(
                                &u,
                                &format!("[Glaze] 撤销 {} 上次批量更新失败：{e}", version_bg),
                            );
                            show_error_brief(&u, msg);
                            if same_mods_dir {
                                rescan(&u);
                            }
                        }
                    }
                });
            });
            if let Err(e) = spawned {
                clear_active_batch(op_gen);
                release_own_resource_slot(&u, &own_cancel_err);
                u.set_mod_batch_busy(false);
                u.set_mod_batch_uncancellable(false);
                reset_batch_dialog_ui(&u);
                show_error_brief(&u, format!("启动撤销任务失败：{e}"));
            }
        });
    }
}

#[cfg(test)]
pub(crate) struct TestCheckHookGuard;

#[cfg(test)]
impl Drop for TestCheckHookGuard {
    fn drop(&mut self) {
        *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
pub(crate) fn set_test_check_hook(
    f: impl Fn(String, String, String, Vec<jar::updates::Input>) -> Vec<jar::updates::Row>
        + Send
        + Sync
        + 'static,
) -> TestCheckHookGuard {
    *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    TestCheckHookGuard
}

#[cfg(test)]
pub(crate) struct TestRecoverHookGuard;

#[cfg(test)]
impl Drop for TestRecoverHookGuard {
    fn drop(&mut self) {
        *TEST_BATCH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
pub(crate) fn set_test_recover_hook(
    f: impl Fn(&jar::batch::Target) -> Result<(), String> + Send + Sync + 'static,
) -> TestRecoverHookGuard {
    *TEST_BATCH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(TestBatchHooks {
        preview: Arc::new(|_, _, _, _| Err("unexpected preview".into())),
        apply: Arc::new(|_, _, _| Err("unexpected apply".into())),
        can_undo: Arc::new(|_| Ok(false)),
        undo: Arc::new(|_| Ok(())),
        recover: Arc::new(f),
    });
    TestRecoverHookGuard
}

#[cfg(test)]
pub(crate) fn test_is_scanning() -> bool {
    lock().as_ref().is_some_and(|st| st.scanning)
}

#[cfg(test)]
pub(crate) fn test_recover_pending() -> bool {
    lock().as_ref().is_some_and(|st| st.recover_pending)
}

#[cfg(test)]
pub(crate) fn begin_batch_for_test(
    game_root: &Path,
    version_name: &str,
    mods_dir: &Path,
    phase: u8,
) -> u64 {
    let op_gen = BATCH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let phase = match phase {
        1 => BatchPhase::Undoing,
        2 => BatchPhase::Recovering,
        _ => BatchPhase::Applying,
    };
    set_active_batch(ActiveBatchOp {
        op_gen,
        phase,
        game_root: game_root.to_path_buf(),
        version_name: version_name.to_owned(),
        instance_dir: game_root.join("versions").join(version_name),
        mods_dir: mods_dir.to_path_buf(),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    op_gen
}

#[cfg(test)]
pub(crate) fn end_batch_for_test(op_gen: u64) {
    clear_active_batch(op_gen);
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    *lock() = None;
    *ACTIVE_BATCH.lock().unwrap_or_else(|e| e.into_inner()) = None;
    PENDING_BATCH.take();
    batch_notices()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *TEST_BATCH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *res_slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
    crate::ui::version::missing::reset_test_state();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Instant;

    struct HookGuard;

    impl HookGuard {
        fn set(
            f: impl Fn(String, String, String, Vec<jar::updates::Input>) -> Vec<jar::updates::Row>
                + Send
                + Sync
                + 'static,
        ) -> Self {
            *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
            Self
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    struct BatchHookGuard;

    impl BatchHookGuard {
        fn set(hooks: TestBatchHooks) -> Self {
            *TEST_BATCH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(hooks);
            Self
        }
    }

    impl Drop for BatchHookGuard {
        fn drop(&mut self) {
            *TEST_BATCH_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    fn reset_mods_state() {
        reset_test_state();
        crate::ui::version::cloning::reset_test_state();
        crate::ui::version::saves::reset_test_state();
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

    fn create_test_instance(game_root: &Path, id: &str, mc: &str, loader_lib: Option<&str>) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(&vdir).unwrap();
        let libs = match loader_lib {
            Some(coord) => format!(r#"[{{"name":"{coord}"}}]"#),
            None => "[]".to_string(),
        };
        let json = format!(
            r#"{{"id":"{id}","inheritsFrom":"{mc}","type":"release","libraries":{libs}}}"#
        );
        std::fs::write(vdir.join(format!("{id}.json")), json).unwrap();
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

    fn pump_events(ms: u64) {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, Duration::from_millis(ms), || {
            let _ = slint::quit_event_loop();
        });
        slint::run_event_loop_until_quit().unwrap();
    }

    fn wait_scan_done(ui: &AppWindow, message: &str) {
        wait_until(
            ui,
            |u| {
                u.get_mod_state().as_str() != "正在读取 mods…"
                    && lock().as_ref().is_none_or(|st| !st.scanning)
            },
            Duration::from_secs(10),
            message,
        );
    }

    fn wait_flag(flag: &Arc<AtomicBool>, timeout: Duration, message: &str) {
        let deadline = Instant::now() + timeout;
        while !flag.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(10));
        }
        pump_events(80);
    }

    fn mod_rows(ui: &AppWindow) -> Vec<ModItem> {
        let model = ui.get_mod_items();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn find_row(ui: &AppWindow, id: &str) -> ModItem {
        mod_rows(ui)
            .into_iter()
            .find(|it| it.id.as_str() == id)
            .unwrap_or_else(|| panic!("未找到 mod 行：{id}"))
    }

    fn sample_rows(inputs: &[jar::updates::Input]) -> Vec<jar::updates::Row> {
        inputs
            .iter()
            .map(|inp| {
                let name = inp
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if name.starts_with("alpha") {
                    jar::updates::Row {
                        project_id: Some("proj-alpha".into()),
                        current: "1.0.0".into(),
                        status: jar::updates::Status::Available {
                            version_id: "ver-alpha-2".into(),
                            version: "1.2.0".into(),
                        },
                    }
                } else if name.starts_with("beta") {
                    jar::updates::Row {
                        project_id: Some("proj-beta".into()),
                        current: "2.0.0".into(),
                        status: jar::updates::Status::Current,
                    }
                } else if name.starts_with("gamma") {
                    jar::updates::Row {
                        project_id: Some("proj-gamma".into()),
                        current: "0.5.0".into(),
                        status: jar::updates::Status::Available {
                            version_id: "ver-gamma-2".into(),
                            version: "0.9.0".into(),
                        },
                    }
                } else {
                    jar::updates::Row {
                        project_id: None,
                        current: "0.1.0".into(),
                        status: jar::updates::Status::Unknown("未在 Modrinth 收录".into()),
                    }
                }
            })
            .collect()
    }

    fn find_all_files(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
        let mut out = std::collections::BTreeSet::new();
        let Ok(rd) = std::fs::read_dir(dir) else {
            return out;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(find_all_files(&p));
            } else if p.is_file() {
                out.insert(p);
            }
        }
        out
    }

    #[test]
    fn update_stats_and_item_mapping_separate_locks_from_results() {
        let e1 = jar::ModEntry {
            name: "Alpha".into(),
            id: "alpha".into(),
            version: "1.0.0".into(),
            file: "alpha.jar".into(),
            path: PathBuf::from("alpha.jar"),
            ..Default::default()
        };
        let e2 = jar::ModEntry {
            name: "Local".into(),
            id: "local".into(),
            version: "0.1.0".into(),
            file: "local.jar".into(),
            path: PathBuf::from("local.jar"),
            ..Default::default()
        };
        let r1 = jar::updates::Row {
            project_id: Some("proj-alpha".into()),
            current: "1.0.0".into(),
            status: jar::updates::Status::Available {
                version_id: "v2".into(),
                version: "1.2.0".into(),
            },
        };
        let r2 = jar::updates::Row {
            project_id: None,
            current: String::new(),
            status: jar::updates::Status::Unknown("本地自制".into()),
        };

        let mut st = ModsState::empty(1, 1, true);
        st.mc_version = "1.21.1".into();
        st.loader = "fabric".into();
        st.entries = vec![e1.clone(), e2.clone()];
        st.results = Some(vec![r1.clone(), r2.clone()]);

        let s0 = update_stats(&st);
        assert_eq!(s0.updatable, 1);
        assert_eq!(s0.locked, 0);
        assert!(s0.summary.contains("可更新 1"));

        let row_unlocked = item_of(0, &e1, false, false, false, Some(&r1));
        assert_eq!(row_unlocked.source_label.as_str(), "Modrinth");
        assert_eq!(row_unlocked.update_kind, 1);
        assert_eq!(row_unlocked.candidate_ver.as_str(), "1.2.0");
        assert!(row_unlocked.update_text.contains("1.2.0"));

        let row_unknown = item_of(1, &e2, false, false, false, Some(&r2));
        assert_eq!(row_unknown.source_label.as_str(), "未知");
        assert_eq!(row_unknown.ver.as_str(), "0.1.0");
        assert_eq!(row_unknown.update_kind, 4);
        assert!(row_unknown.update_text.contains("本地自制"));

        // 切锁后结果不变，Available && !locked 计数立即减少
        st.locks.insert(jar::updates::lock_key(&e1));
        let s1 = update_stats(&st);
        assert_eq!(s1.updatable, 0);
        assert_eq!(s1.locked, 1);
        assert!(s1.summary.contains("已锁定跳过 1"));
        let row_locked = item_of(0, &e1, false, true, false, Some(&r1));
        assert!(row_locked.locked);
        assert!(row_locked.update_text.contains("已锁定"));
    }

    #[test]
    fn lock_load_error_pauses_updatable_count_until_recovered() {
        let e1 = jar::ModEntry {
            name: "Alpha".into(),
            id: "alpha".into(),
            version: "1.0.0".into(),
            file: "alpha.jar".into(),
            path: PathBuf::from("alpha.jar"),
            ..Default::default()
        };
        let e2 = jar::ModEntry {
            name: "Gamma".into(),
            id: "gamma".into(),
            version: "0.5.0".into(),
            file: "gamma.jar".into(),
            path: PathBuf::from("gamma.jar"),
            ..Default::default()
        };
        let r1 = jar::updates::Row {
            project_id: Some("proj-alpha".into()),
            current: "1.0.0".into(),
            status: jar::updates::Status::Available {
                version_id: "v2".into(),
                version: "1.2.0".into(),
            },
        };
        let r2 = jar::updates::Row {
            project_id: Some("proj-gamma".into()),
            current: "0.5.0".into(),
            status: jar::updates::Status::Available {
                version_id: "v3".into(),
                version: "0.9.0".into(),
            },
        };

        let mut st = ModsState::empty(1, 1, true);
        st.mc_version = "1.21.1".into();
        st.loader = "fabric".into();
        st.entries = vec![e1.clone(), e2];
        st.results = Some(vec![r1.clone(), r2]);
        st.lock_load_err = Some("锁文件 JSON 损坏".into());

        let paused = update_stats(&st);
        assert_eq!(paused.updatable, 0, "锁读取失败时必须暂停可更新计数");
        assert_eq!(paused.locked, 0);
        assert!(paused.summary.contains("读取锁定失败：锁文件 JSON 损坏"));
        assert!(paused.summary.contains("已暂停可更新计数"));

        let row_uncertain = item_of(0, &e1, false, false, true, Some(&r1));
        assert!(!row_uncertain.locked);
        assert_eq!(row_uncertain.update_kind, 1);
        assert!(
            row_uncertain.update_text.contains("锁定读取失败"),
            "锁读取失败时不得按未锁定展示可更新"
        );

        // 重读恢复成功后，立即按真实锁集恢复计数并清除报错
        st.lock_load_err = None;
        st.locks.insert(jar::updates::lock_key(&e1));
        let recovered = update_stats(&st);
        assert_eq!(recovered.updatable, 1);
        assert_eq!(recovered.locked, 1);
        assert!(recovered.summary.contains("可更新 1"));
        assert!(recovered.summary.contains("已锁定跳过 1"));
        assert!(!recovered.summary.contains("读取锁定失败"));
    }

    #[test]
    fn same_path_jar_replacement_triggers_drift_detection() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-drift-{}", uuid::Uuid::new_v4()));
        let mods_dir = dir.join("mods");
        let jar_path = mods_dir.join("slot.jar");
        write_test_jar(&jar_path, "aaaa", "ModA", "1.0.0");

        let entries = jar::scan(&mods_dir);
        let snaps: Vec<FileSnap> = entries.iter().map(file_snap).collect();
        let mut st = ModsState::empty(1, 1, true);
        st.mods_dir = mods_dir.clone();
        st.entries = entries;
        st.snaps = snaps;
        assert!(!has_mods_drift(&st));

        // 同路径替换为等长不同内容的 JAR（即使同字节大小、同一时间戳内也必须检出漂移）
        write_test_jar(&jar_path, "bbbb", "ModB", "1.0.0");
        assert!(
            has_mods_drift(&st),
            "同路径替换不同 JAR 必须被扫描快照检出漂移"
        );

        // 重扫后恢复无漂移，再新增一个 JAR 同样检出漂移
        let entries2 = jar::scan(&mods_dir);
        st.snaps = entries2.iter().map(file_snap).collect();
        st.entries = entries2;
        assert!(!has_mods_drift(&st));
        write_test_jar(&mods_dir.join("extra.jar"), "extra", "ExtraMod", "1.0.0");
        assert!(has_mods_drift(&st), "mods 目录新增 JAR 必须检出漂移");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证 G06 Mod 检查更新与锁定"]
    fn mod_update_callbacks() {
        reset_mods_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-updates-{}", uuid::Uuid::new_v4()));
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        paths::set_game_root(&game_root_a.to_string_lossy());
        paths::ensure_dirs().unwrap();

        // 共享 mods 模式：验证两个实例共享同一 mods 目录但锁定相互独立
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = false;
        cfg.save().unwrap();

        create_test_instance(
            &game_root_a,
            "FabricA",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(
            &game_root_a,
            "FabricB",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(
            &game_root_a,
            "FabricFailSave",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(&game_root_a, "VanillaOnly", "1.21.1", None);
        create_test_instance(
            &game_root_b,
            "FabricA",
            "1.20.4",
            Some("net.minecraftforge:forge:1.20.4-49.0.30"),
        );

        let shared_mods = game_root_a.join("mods");
        let alpha_path = shared_mods.join("alpha.jar");
        let beta_path = shared_mods.join("beta.jar");
        let gamma_path = shared_mods.join("gamma.jar.disabled");
        let local_path = shared_mods.join("local.jar");
        write_test_jar(&alpha_path, "alpha", "AlphaMod", "1.0.0");
        write_test_jar(&beta_path, "beta", "BetaMod", "2.0.0");
        write_test_jar(&gamma_path, "gamma", "GammaMod", "0.5.0");
        write_test_jar(&local_path, "localonly", "LocalMod", "0.1.0");

        let ui = AppWindow::new().unwrap();
        // 故意在资源页放不同 MC/加载器，验证检查更新绝不取资源页筛选
        ui.set_res_mc_label(SharedString::from("1.18.2"));
        ui.set_res_loader_label(SharedString::from("加载器：Quilt"));
        bind(&ui);

        // 1. 缺加载器的原版实例：禁止宽松查询
        {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&calls);
            let _hook = HookGuard::set(move |_, _, _, _| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            });
            ui.set_sel_name(SharedString::from("VanillaOnly"));
            enter(&ui);
            wait_scan_done(&ui, "VanillaOnly 扫描超时");
            ui.invoke_mod_check_updates();
            assert_eq!(calls.load(Ordering::SeqCst), 0, "缺加载器时不得发起查询");
            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0);
            assert!(ui.get_mod_update_summary().contains("加载器"));
        }

        // 2. 手动全表检查（含 .disabled），校验只读不改 JAR，验证来源/候选/未知原因与计数
        let before_bytes: Vec<(PathBuf, Vec<u8>)> = [&alpha_path, &beta_path, &gamma_path, &local_path]
            .iter()
            .map(|p| ((*p).clone(), std::fs::read(p).unwrap()))
            .collect();
        let before_snaps: Vec<FileSnap> = [&alpha_path, &beta_path, &gamma_path, &local_path]
            .iter()
            .map(|p| disk_snap(p, 0))
            .collect();

        ui.set_sel_name(SharedString::from("FabricA"));
        enter(&ui);
        wait_scan_done(&ui, "FabricA 扫描超时");
        assert_eq!(ui.get_mod_count(), 4);
        assert_eq!(ui.get_mod_update_count(), 0, "进入页面不应自动联网检查");
        assert_eq!(find_row(&ui, "alpha").update_kind, 0);

        {
            let seen_meta = Arc::new(Mutex::new(None::<(String, String, usize)>));
            let seen_bg = Arc::clone(&seen_meta);
            let _hook = HookGuard::set(move |_, mc, loader, inputs| {
                *seen_bg.lock().unwrap() = Some((mc, loader, inputs.len()));
                sample_rows(&inputs)
            });
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "FabricA 检查更新超时",
            );
            let got = seen_meta.lock().unwrap().clone().expect("应调用一次 check");
            assert_eq!(got, ("1.21.1".into(), "fabric".into(), 4));
        }

        // 只读检查不得改动任何 JAR 内容或时间
        for (p, orig) in &before_bytes {
            assert_eq!(std::fs::read(p).unwrap(), *orig, "检查更新不得修改 JAR");
        }
        for (p, orig) in [&alpha_path, &beta_path, &gamma_path, &local_path]
            .iter()
            .zip(&before_snaps)
        {
            assert_eq!(disk_snap(p, 0), *orig, "检查更新不得改动 JAR 快照");
        }

        let alpha = find_row(&ui, "alpha");
        let beta = find_row(&ui, "beta");
        let gamma = find_row(&ui, "gamma");
        let local = find_row(&ui, "localonly");
        assert_eq!(alpha.source_label.as_str(), "Modrinth");
        assert_eq!(alpha.update_kind, 1);
        assert_eq!(alpha.candidate_ver.as_str(), "1.2.0");
        assert!(!alpha.locked);
        assert_eq!(beta.source_label.as_str(), "Modrinth");
        assert_eq!(beta.update_kind, 2);
        assert!(gamma.disabled);
        assert_eq!(gamma.source_label.as_str(), "Modrinth");
        assert_eq!(gamma.update_kind, 1);
        assert_eq!(gamma.candidate_ver.as_str(), "0.9.0");
        assert_eq!(local.source_label.as_str(), "未知");
        assert_eq!(local.update_kind, 4);
        assert!(local.update_text.contains("未在 Modrinth 收录"));
        assert_eq!(ui.get_mod_update_count(), 2);

        // 3. 行级切锁：Available && !locked 计数即时生效，筛选与搜索交互正常
        ui.invoke_mod_toggle_lock(alpha.idx);
        assert_eq!(ui.get_mod_locked_count(), 1);
        assert_eq!(ui.get_mod_update_count(), 1, "锁定后应立即从可更新计数排除");
        assert!(find_row(&ui, "alpha").locked);
        assert!(ui.get_mod_update_summary().contains("已锁定跳过 1"));

        // 筛选到「已禁用」后切锁 gamma，计数归零且仍保留结果
        ui.invoke_mod_filter_set(2);
        assert_eq!(ui.get_mod_vis_count(), 1);
        let gamma_filtered = find_row(&ui, "gamma");
        ui.invoke_mod_toggle_lock(gamma_filtered.idx);
        assert_eq!(ui.get_mod_locked_count(), 2);
        assert_eq!(ui.get_mod_update_count(), 0);
        // 解锁 gamma，保留 alpha 锁定
        ui.invoke_mod_toggle_lock(gamma_filtered.idx);
        assert_eq!(ui.get_mod_locked_count(), 1);
        assert_eq!(ui.get_mod_update_count(), 1);
        ui.invoke_mod_filter_set(0);

        // 搜索过滤保持锁定与检查结果
        ui.invoke_mod_search(SharedString::from("alpha"));
        assert_eq!(ui.get_mod_vis_count(), 1);
        assert!(find_row(&ui, "alpha").locked);
        assert_eq!(find_row(&ui, "alpha").update_kind, 1);
        ui.invoke_mod_search(SharedString::from(""));

        // 4. 启禁用与重启后锁定均保留
        let alpha_idx = find_row(&ui, "alpha").idx;
        ui.invoke_mod_toggle(alpha_idx);
        let alpha_off = find_row(&ui, "alpha");
        assert!(alpha_off.disabled);
        assert!(alpha_off.locked, "禁用后锁必须保留");
        assert_eq!(ui.get_mod_locked_count(), 1);

        // 模拟重启（清空进程内存状态并重新 enter）
        *lock() = None;
        enter(&ui);
        wait_scan_done(&ui, "重启重扫超时");
        let alpha_after_restart = find_row(&ui, "alpha");
        assert!(alpha_after_restart.disabled);
        assert!(alpha_after_restart.locked, "重启后锁必须从实例目录恢复");
        assert_eq!(ui.get_mod_locked_count(), 1);

        // 恢复启用，锁依然保留
        ui.invoke_mod_toggle(alpha_after_restart.idx);
        assert!(!find_row(&ui, "alpha").disabled);
        assert!(find_row(&ui, "alpha").locked, "重新启用后锁必须保留");

        // 5. 共享 mods 两实例锁互相独立
        ui.set_sel_name(SharedString::from("FabricB"));
        enter(&ui);
        wait_scan_done(&ui, "FabricB 扫描超时");
        assert_eq!(ui.get_mod_count(), 4);
        assert_eq!(ui.get_mod_locked_count(), 0, "FabricB 不应继承 FabricA 的锁");
        assert!(!find_row(&ui, "alpha").locked);
        let beta_b_idx = find_row(&ui, "beta").idx;
        ui.invoke_mod_toggle_lock(beta_b_idx);
        assert!(find_row(&ui, "beta").locked);
        assert_eq!(ui.get_mod_locked_count(), 1);

        ui.set_sel_name(SharedString::from("FabricA"));
        enter(&ui);
        wait_scan_done(&ui, "切回 FabricA 扫描超时");
        assert!(find_row(&ui, "alpha").locked);
        assert!(!find_row(&ui, "beta").locked, "FabricA 锁不应被 FabricB 污染");

        // 6. 保存锁失败不假成功（把目标实例目录替换为普通文件，保证 save_locks 失败）
        ui.set_sel_name(SharedString::from("FabricFailSave"));
        enter(&ui);
        wait_scan_done(&ui, "FabricFailSave 扫描超时");
        {
            let _hook = HookGuard::set(move |_, _, _, inputs| sample_rows(&inputs));
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "FabricFailSave 检查更新超时",
            );
        }
        let fail_vdir = game_root_a.join("versions").join("FabricFailSave");
        std::fs::remove_dir_all(&fail_vdir).unwrap();
        std::fs::write(&fail_vdir, b"not-a-directory").unwrap();
        ui.set_show_error(false);
        ui.set_error_brief(SharedString::default());
        let fail_alpha_idx = find_row(&ui, "alpha").idx;
        ui.invoke_mod_toggle_lock(fail_alpha_idx);
        assert!(ui.get_show_error(), "保存锁失败必须弹出错误提示");
        assert!(!find_row(&ui, "alpha").locked, "保存失败不得假成功更新行锁状态");
        assert_eq!(ui.get_mod_locked_count(), 0);
        assert_eq!(ui.get_mod_update_count(), 2, "保存失败不得改写可更新计数");
        ui.set_show_error(false);

        // 7. 扫描开始清空旧条目与检查结果，扫描期间搜索不重建陈旧列表
        ui.set_sel_name(SharedString::from("FabricA"));
        scan(&ui, "FabricA");
        assert_eq!(ui.get_mod_items().row_count(), 0);
        assert_eq!(ui.get_mod_count(), 0);
        assert_eq!(ui.get_mod_update_count(), 0);
        assert_eq!(ui.get_mod_state().as_str(), "正在读取 mods…");
        ui.invoke_mod_search(SharedString::from("alpha"));
        assert_eq!(
            ui.get_mod_items().row_count(),
            0,
            "扫描中搜索不得重建陈旧列表"
        );
        assert_eq!(ui.get_mod_state().as_str(), "正在读取 mods…");
        ui.invoke_mod_search(SharedString::from(""));
        wait_scan_done(&ui, "FabricA 扫描完成超时");

        // 8a. 迟到回调丢弃：检查进行中切换实例
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8a check 未启动");
            assert!(ui.get_mod_checking());

            ui.set_sel_name(SharedString::from("FabricB"));
            enter(&ui);
            wait_scan_done(&ui, "8a 切实例扫描超时");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8a 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "切实例后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 8b. 迟到回调丢弃：检查进行中切换游戏根（同名实例 FabricA）
        ui.set_sel_name(SharedString::from("FabricA"));
        enter(&ui);
        wait_scan_done(&ui, "8b 准备 FabricA 超时");
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8b check 未启动");

            paths::set_game_root(&game_root_b.to_string_lossy());
            // 切根后未重扫直接切锁也必须拒绝，不写入错误根
            let before_locked = ui.get_mod_locked_count();
            ui.invoke_mod_toggle_lock(find_row(&ui, "beta").idx);
            assert_eq!(ui.get_mod_locked_count(), before_locked);
            assert!(
                jar::updates::load_locks(&game_root_b.join("versions").join("FabricA"))
                    .unwrap()
                    .is_empty(),
                "切根后拒绝切锁不得写入新根"
            );

            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8b 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "切游戏根后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
            paths::set_game_root(&game_root_a.to_string_lossy());
        }

        // 8c. 迟到回调丢弃：检查进行中重扫
        enter(&ui);
        wait_scan_done(&ui, "8c 准备 FabricA 超时");
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8c check 未启动");

            ui.invoke_mod_refresh();
            wait_scan_done(&ui, "8c 重扫超时");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8c 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "重扫后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 8d. 迟到回调丢弃：检查进行中启禁用变化
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8d check 未启动");
            assert!(ui.get_mod_checking());

            let beta_idx = find_row(&ui, "beta").idx;
            ui.invoke_mod_toggle(beta_idx);
            assert!(!ui.get_mod_checking(), "启禁用后应立即作废在途检查");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8d 迟到回调未返回");

            assert_eq!(ui.get_mod_update_count(), 0, "启禁用后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 8e. 迟到回调丢弃：检查进行中磁盘文件发生变化（size/mtime/摘要快照不匹配）
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8e check 未启动");

            write_test_jar(&local_path, "localonly", "LocalModChanged", "0.1.1-extra");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8e 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "文件快照变化后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 9. 锁读取失败：检查完成后保留明确错误提示、暂停 Available && !locked 计数，重读成功后恢复
        {
            create_test_instance(
                &game_root_a,
                "FabricBadLock",
                "1.21.1",
                Some("net.fabricmc:fabric-loader:0.16.14"),
            );
            let bad_vdir = game_root_a.join("versions").join("FabricBadLock");
            let before_files = find_all_files(&bad_vdir);
            let mut valid_locks = jar::updates::Locks::new();
            let alpha_entry = jar::scan(&shared_mods)
                .into_iter()
                .find(|e| e.id == "alpha")
                .expect("应扫描到 alpha");
            valid_locks.insert(jar::updates::lock_key(&alpha_entry));
            jar::updates::save_locks(&bad_vdir, &valid_locks).unwrap();

            let lock_files: Vec<(PathBuf, Vec<u8>)> = find_all_files(&bad_vdir)
                .difference(&before_files)
                .map(|p| (p.clone(), std::fs::read(p).unwrap()))
                .collect();
            assert!(!lock_files.is_empty(), "save_locks 应在实例目录写入锁文件");
            for (p, _) in &lock_files {
                std::fs::write(p, b"{corrupted-lock-json").unwrap();
            }
            assert!(
                jar::updates::load_locks(&bad_vdir).is_err(),
                "损坏后的锁文件应触发 load_locks 错误"
            );

            ui.set_sel_name(SharedString::from("FabricBadLock"));
            enter(&ui);
            wait_scan_done(&ui, "FabricBadLock 扫描超时");
            assert!(
                ui.get_mod_update_summary().contains("读取锁定失败"),
                "扫描读锁失败时应展示明确提示"
            );

            let _hook = HookGuard::set(move |_, _, _, inputs| sample_rows(&inputs));
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && find_row(u, "alpha").update_kind == 1,
                Duration::from_secs(10),
                "FabricBadLock 检查更新超时",
            );
            assert_eq!(
                ui.get_mod_update_count(),
                0,
                "锁读取失败时不得将候选误按未锁定计入可更新数"
            );
            assert_eq!(ui.get_mod_locked_count(), 0);
            assert!(
                ui.get_mod_update_summary().contains("读取锁定失败"),
                "检查完成后读取锁定失败提示不得消失"
            );
            assert!(ui.get_mod_update_summary().contains("已暂停可更新计数"));
            assert!(find_row(&ui, "alpha").update_text.contains("锁定读取失败"));

            // 损坏状态下点锁切换必须报错，且不得覆盖磁盘损坏文件
            ui.set_show_error(false);
            ui.invoke_mod_toggle_lock(find_row(&ui, "alpha").idx);
            assert!(ui.get_show_error());
            assert_eq!(ui.get_mod_update_count(), 0);
            ui.set_show_error(false);

            // 修复锁文件后再次检查：重读锁成功，自动恢复锁定排除与可更新计数
            for (p, orig) in &lock_files {
                std::fs::write(p, orig).unwrap();
            }
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 1,
                Duration::from_secs(10),
                "FabricBadLock 恢复读锁后重查超时",
            );
            assert_eq!(ui.get_mod_locked_count(), 1);
            assert!(find_row(&ui, "alpha").locked, "重读成功后 alpha 锁定必须恢复");
            assert_eq!(ui.get_mod_update_count(), 1, "恢复后应排除已锁定项，仅计未锁候选");
            assert!(!ui.get_mod_update_summary().contains("读取锁定失败"));
        }

        // 10. 扫描后检查前同路径替换 JAR：检出漂移、终止本次检查（不调 check）、清空旧结果并立即重扫
        {
            ui.set_sel_name(SharedString::from("FabricA"));
            enter(&ui);
            wait_scan_done(&ui, "10 准备 FabricA 扫描超时");
            {
                let _hook = HookGuard::set(move |_, _, _, inputs| sample_rows(&inputs));
                ui.invoke_mod_check_updates();
                wait_until(
                    &ui,
                    |u| !u.get_mod_checking() && u.get_mod_update_count() == 1,
                    Duration::from_secs(10),
                    "10 初始检查超时",
                );
            }
            assert_eq!(ui.get_mod_update_count(), 1);

            // 同路径把 local.jar 替换成全新 Mod，随后直接点「检查更新」
            write_test_jar(&local_path, "replacedmod", "ReplacedMod", "9.9.9");
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&calls);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                sample_rows(&inputs)
            });

            ui.invoke_mod_check_updates();
            assert_eq!(calls.load(Ordering::SeqCst), 0, "发现文件漂移不得启动本次检查");
            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "漂移后旧检查结果必须立即作废");
            assert_eq!(ui.get_mod_state().as_str(), "正在读取 mods…");

            wait_scan_done(&ui, "10 漂移触发的重扫超时");
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            let replaced = find_row(&ui, "replacedmod");
            assert_eq!(replaced.name.as_str(), "ReplacedMod");
            assert_eq!(replaced.ver.as_str(), "9.9.9");
            assert_eq!(replaced.update_kind, 0, "重扫后不得复用旧检查结果");
            assert_eq!(ui.get_mod_update_count(), 0);
        }

        reset_mods_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eligible_picks_filter_available_explicit_project_unlocked_and_block_on_lock_error() {
        let e_locked = jar::ModEntry {
            name: "Alpha".into(),
            id: "alpha".into(),
            version: "1.0.0".into(),
            file: "alpha.jar".into(),
            path: PathBuf::from("mods/alpha.jar"),
            ..Default::default()
        };
        let e_current = jar::ModEntry {
            name: "Beta".into(),
            id: "beta".into(),
            version: "2.0.0".into(),
            file: "beta.jar".into(),
            path: PathBuf::from("mods/beta.jar"),
            ..Default::default()
        };
        let e_disabled_ok = jar::ModEntry {
            name: "Gamma".into(),
            id: "gamma".into(),
            version: "0.5.0".into(),
            file: "gamma.jar.disabled".into(),
            path: PathBuf::from("mods/gamma.jar.disabled"),
            disabled: true,
            ..Default::default()
        };
        let e_no_proj = jar::ModEntry {
            name: "NoProj".into(),
            id: "noproj".into(),
            version: "1.0.0".into(),
            file: "noproj.jar".into(),
            path: PathBuf::from("mods/noproj.jar"),
            ..Default::default()
        };
        let e_enabled_ok = jar::ModEntry {
            name: "Delta".into(),
            id: "delta".into(),
            version: "1.0.0".into(),
            file: "delta.jar".into(),
            path: PathBuf::from("mods/delta.jar"),
            ..Default::default()
        };

        let mut st = ModsState::empty(1, 1, true);
        st.entries = vec![
            e_locked.clone(),
            e_current,
            e_disabled_ok.clone(),
            e_no_proj,
            e_enabled_ok.clone(),
        ];
        st.results = Some(vec![
            jar::updates::Row {
                project_id: Some("proj-alpha".into()),
                current: "1.0.0".into(),
                status: jar::updates::Status::Available {
                    version_id: "ver-alpha-2".into(),
                    version: "1.2.0".into(),
                },
            },
            jar::updates::Row {
                project_id: Some("proj-beta".into()),
                current: "2.0.0".into(),
                status: jar::updates::Status::Current,
            },
            jar::updates::Row {
                project_id: Some("proj-gamma".into()),
                current: "0.5.0".into(),
                status: jar::updates::Status::Available {
                    version_id: "ver-gamma-2".into(),
                    version: "0.9.0".into(),
                },
            },
            jar::updates::Row {
                project_id: None,
                current: "1.0.0".into(),
                status: jar::updates::Status::Available {
                    version_id: "ver-orphan".into(),
                    version: "2.0.0".into(),
                },
            },
            jar::updates::Row {
                project_id: Some("proj-delta".into()),
                current: "1.0.0".into(),
                status: jar::updates::Status::Available {
                    version_id: "ver-delta-2".into(),
                    version: "1.5.0".into(),
                },
            },
        ]);
        st.locks.insert(jar::updates::lock_key(&e_locked));
        st.sel = vec![4, 0, 1, 2, 3, 2];

        let picks = extract_eligible_picks(&st);
        assert_eq!(picks.len(), 2, "仅未锁定且有明确 project_id 的 Available 项可进入批量计划");
        assert_eq!(picks[0].project_id, "proj-gamma");
        assert_eq!(picks[0].version_id, "ver-gamma-2");
        assert_eq!(picks[0].path, PathBuf::from("mods/gamma.jar.disabled"));
        assert_eq!(picks[0].lock_key, jar::updates::lock_key(&e_disabled_ok));
        assert_eq!(picks[1].project_id, "proj-delta");
        assert_eq!(picks[1].version_id, "ver-delta-2");
        assert_eq!(picks[1].lock_key, jar::updates::lock_key(&e_enabled_ok));

        // 锁读取失败时必须禁止提取任何待更新项
        st.lock_load_err = Some("锁文件损坏".into());
        assert!(
            extract_eligible_picks(&st).is_empty(),
            "锁读取失败时禁止执行批量更新"
        );
    }

    #[test]
    fn pure_cancel_detection_preserves_rollback_and_backup_errors() {
        assert!(is_pure_cancel("已取消"));
        assert!(is_pure_cancel("用户取消操作"));
        assert!(!is_pure_cancel("已取消，但回滚失败，备份保留在 glaze/backup"));
        assert!(!is_pure_cancel("校验失败，已保留备份"));
        assert!(!is_pure_cancel("恢复备份失败"));
    }

    #[test]
    fn shared_mods_conflict_detection_blocks_sibling_instances() {
        let root_a = PathBuf::from("Temp/conflict-root-a");
        let root_b = PathBuf::from("Temp/conflict-root-b");
        let op_gen = BATCH_OP_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        set_active_batch(ActiveBatchOp {
            op_gen,
            phase: BatchPhase::Applying,
            game_root: root_a.clone(),
            version_name: "FabricA".into(),
            instance_dir: root_a.join("versions").join("FabricA"),
            mods_dir: root_a.join("mods"),
            cancel: Arc::new(AtomicBool::new(false)),
        });

        assert!(busy_conflict_for_mods(&root_a, "FabricA", false).is_some());
        assert!(busy_conflict_for_mods(&root_a, "FabricA", true).is_some());
        assert!(
            busy_conflict_for_mods(&root_a, "FabricB", false).is_some(),
            "共享 mods 目录下同根其他实例必须被阻止冲突"
        );
        assert!(busy_conflict_for_mods(&root_a, "FabricB", true).is_none());
        assert!(busy_conflict_for_mods(&root_b, "FabricA", false).is_none());

        clear_active_batch(op_gen);
        assert!(busy_conflict_for_mods(&root_a, "FabricA", false).is_none());
    }

    fn string_model(model: ModelRc<SharedString>) -> Vec<String> {
        (0..model.row_count())
            .filter_map(|i| model.row_data(i).map(|s| s.to_string()))
            .collect()
    }

    fn sample_batch_rows(inputs: &[jar::updates::Input]) -> Vec<jar::updates::Row> {
        inputs
            .iter()
            .map(|inp| {
                let name = inp
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if name.starts_with("delta") {
                    jar::updates::Row {
                        project_id: Some("proj-delta".into()),
                        current: "1.0.0".into(),
                        status: jar::updates::Status::Available {
                            version_id: "ver-delta-2".into(),
                            version: "1.5.0".into(),
                        },
                    }
                } else {
                    sample_rows(std::slice::from_ref(inp))
                        .into_iter()
                        .next()
                        .unwrap()
                }
            })
            .collect()
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 与可注入假核心验证 G07 批量更新、撤销、恢复与防冲突"]
    fn mod_batch_callbacks() {
        reset_mods_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-batch-{}", uuid::Uuid::new_v4()));
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        paths::set_game_root(&game_root_a.to_string_lossy());
        paths::ensure_dirs().unwrap();

        // 共享 mods 模式：验证同根 sibling 实例冲突阻断与版本隔离切换失效
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = false;
        cfg.save().unwrap();

        create_test_instance(
            &game_root_a,
            "FabricA",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(
            &game_root_a,
            "FabricB",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(
            &game_root_b,
            "FabricA",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );

        let shared_mods = game_root_a.join("mods");
        let alpha_path = shared_mods.join("alpha.jar");
        let beta_path = shared_mods.join("beta.jar");
        let gamma_path = shared_mods.join("gamma.jar.disabled");
        let delta_path = shared_mods.join("delta.jar");
        let local_path = shared_mods.join("local.jar");
        write_test_jar(&alpha_path, "alpha", "AlphaMod", "1.0.0");
        write_test_jar(&beta_path, "beta", "BetaMod", "2.0.0");
        write_test_jar(&gamma_path, "gamma", "GammaMod", "0.5.0");
        write_test_jar(&delta_path, "delta", "DeltaMod", "1.0.0");
        write_test_jar(&local_path, "localonly", "LocalMod", "0.1.0");

        let ui = AppWindow::new().unwrap();
        let app_state = Rc::new(RefCell::new(AppState {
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
            let mut s = app_state.borrow_mut();
            rescan_into(&ui, &mut s);
        }
        bind(&ui);
        crate::ui::downloads::bind(&ui);
        crate::ui::shell::bind(&ui, app_state.clone());
        crate::ui::version::bind(&ui, app_state.clone());

        let select_inst = |name: &str| {
            let mut s = app_state.borrow_mut();
            s.sel = s.versions.iter().position(|v| v.name == name);
            drop(s);
            ui.set_sel_name(SharedString::from(name));
        };

        // 1a. 重开进页先执行未完成事务安全恢复：不可取消，阻塞启动/退出/删改/开关，结束后释放槽位
        {
            let (rec_started_tx, rec_started_rx) = mpsc::channel();
            let rec_started_tx = Mutex::new(rec_started_tx);
            let (rec_release_tx, rec_release_rx) = mpsc::channel();
            let rec_release_rx = Mutex::new(rec_release_rx);
            let can_undo_flag = Arc::new(AtomicBool::new(false));
            let can_undo_bg = Arc::clone(&can_undo_flag);
            let _batch_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| Err("unused".into())),
                apply: Arc::new(|_, _, _| Err("unused".into())),
                can_undo: Arc::new(move |_| Ok(can_undo_bg.load(Ordering::SeqCst))),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(move |_| {
                    let _ = rec_started_tx.lock().unwrap().send(());
                    let _ = rec_release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    Ok(())
                }),
            });

            select_inst("FabricA");
            enter(&ui);
            rec_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("1a recover 未启动");
            assert!(ui.get_mod_batch_busy(), "恢复期间必须标记全局忙碌");
            assert!(ui.get_mod_batch_uncancellable(), "恢复过程不可取消");
            assert!(ui.get_res_dl_busy(), "恢复期间占用资源槽防止并发资源下载");

            // 尝试取消恢复：必须拒绝
            ui.invoke_mod_batch_cancel();
            assert!(ui.get_mod_batch_busy());
            // 尝试退出：必须拒绝
            assert_eq!(
                crate::window_state::handle_close_request(&ui),
                slint::CloseRequestResponse::KeepWindowShown
            );
            // 尝试启动当前实例及共享 mods 的同根实例 FabricB：均须阻止
            ui.invoke_launch();
            assert!(!ui.get_launching(), "恢复期间不得启动当前实例");
            select_inst("FabricB");
            ui.invoke_launch();
            assert!(!ui.get_launching(), "恢复期间不得启动共享 mods 的同根其他实例");
            select_inst("FabricA");

            let _ = rec_release_tx.send(());
            wait_scan_done(&ui, "1a 恢复与扫描超时");
            assert!(!ui.get_mod_batch_busy());
            assert!(!ui.get_mod_batch_uncancellable());
            assert!(!ui.get_res_dl_busy());
            assert!(res_slot().lock().unwrap().is_none());
        }

        // 1b. 恢复失败不得隐藏错误和备份提醒；后续成功恢复后清除恢复错误提醒
        {
            let fail_once = Arc::new(AtomicBool::new(true));
            let fail_bg = Arc::clone(&fail_once);
            let _batch_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| Err("unused".into())),
                apply: Arc::new(|_, _, _| Err("unused".into())),
                can_undo: Arc::new(|_| Ok(false)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(move |_| {
                    if fail_bg.swap(false, Ordering::SeqCst) {
                        Err("残留事务无法回滚，备份保留在 glaze/batch-backup".into())
                    } else {
                        Ok(())
                    }
                }),
            });
            ui.set_show_error(false);
            enter(&ui);
            wait_scan_done(&ui, "1b 恢复失败扫描超时");
            assert!(ui.get_show_error(), "恢复失败必须弹窗报错");
            assert!(
                ui.get_mod_batch_notice().contains("备份保留"),
                "恢复失败必须在页面保留提醒与备份信息"
            );
            ui.set_show_error(false);

            // 重新检查后恢复成功，恢复失败提醒应清除
            ui.invoke_mod_refresh();
            wait_scan_done(&ui, "1b 再次恢复扫描超时");
            assert!(ui.get_mod_batch_notice().is_empty());
        }

        // 1c. 跨模块冲突（共享 mods 游戏运行中 / 删除占用）阻止自动恢复并保持 recover_pending，
        // 待恢复状态下禁止撤销；冲突解除后刷新即可重试并完成恢复
        {
            let recover_calls = Arc::new(AtomicUsize::new(0));
            let recover_calls_bg = Arc::clone(&recover_calls);
            let undo_calls = Arc::new(AtomicUsize::new(0));
            let undo_calls_bg = Arc::clone(&undo_calls);
            let _batch_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| Err("unused".into())),
                apply: Arc::new(|_, _, _| Err("unused".into())),
                can_undo: Arc::new(|_| Ok(true)),
                undo: Arc::new(move |_| {
                    undo_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                recover: Arc::new(move |_| {
                    recover_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            });

            // 共享 mods 兄弟实例运行中：进页不得自动 recover，且待恢复状态拒绝撤销
            ui.set_game_ver(SharedString::from("FabricB"));
            ui.set_game_running(true);
            enter(&ui);
            wait_scan_done(&ui, "1c 游戏运行冲突扫描超时");
            assert_eq!(recover_calls.load(Ordering::SeqCst), 0, "游戏运行时不得自动执行 recover");
            assert!(
                lock().as_ref().is_some_and(|st| st.recover_pending),
                "冲突跳过恢复必须保持 recover_pending"
            );
            ui.invoke_mod_batch_undo();
            assert_eq!(undo_calls.load(Ordering::SeqCst), 0, "待恢复状态下禁止执行撤销");

            // 结束游戏后点击刷新：自动补跑 recover 并清除 recover_pending
            ui.set_game_running(false);
            ui.set_game_ver(SharedString::default());
            ui.invoke_mod_refresh();
            wait_scan_done(&ui, "1c 冲突解除后刷新恢复超时");
            assert_eq!(recover_calls.load(Ordering::SeqCst), 1, "冲突解除后刷新应执行 recover");
            assert!(lock().as_ref().is_some_and(|st| !st.recover_pending));

            // 同实例删除占用期间同样跳过自动 recover、保持 recover_pending 并拒绝撤销
            let del_gen =
                crate::ui::version::missing::try_begin_delete(&game_root_a, "FabricA").unwrap();
            enter(&ui);
            wait_scan_done(&ui, "1c 删除冲突扫描超时");
            assert_eq!(recover_calls.load(Ordering::SeqCst), 1, "删除占用期间不得自动执行 recover");
            assert!(lock().as_ref().is_some_and(|st| st.recover_pending));
            ui.invoke_mod_batch_undo();
            assert_eq!(undo_calls.load(Ordering::SeqCst), 0, "删除占用后的待恢复状态禁止撤销");
            crate::ui::version::missing::end_delete(Some(&ui), &game_root_a, "FabricA", del_gen);

            ui.invoke_mod_refresh();
            wait_scan_done(&ui, "1c 释放删除后刷新恢复超时");
            assert_eq!(recover_calls.load(Ordering::SeqCst), 2, "删除释放后刷新应执行 recover");
            assert!(lock().as_ref().is_some_and(|st| !st.recover_pending));
        }

        // 2. 筛选多选仅未锁且有明确 project_id 的 Available 项 + 锁读失败禁执行
        {
            let _check_hook = HookGuard::set(|_, _, _, inputs| sample_batch_rows(&inputs));
            let noop_batch = TestBatchHooks {
                preview: Arc::new(|_, _, _, _| {
                    Ok(BatchPreviewData {
                        added: Vec::new(),
                        replaced: Vec::new(),
                        conflicts: Vec::new(),
                        plan: Some(BatchPlanHandle::Fake(1)),
                    })
                }),
                apply: Arc::new(|_, _, _| Ok(())),
                can_undo: Arc::new(|_| Ok(false)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            };
            let _batch_hook = BatchHookGuard::set(noop_batch);

            // 锁定 alpha
            let alpha_idx = find_row(&ui, "alpha").idx;
            ui.invoke_mod_toggle_lock(alpha_idx);
            assert!(find_row(&ui, "alpha").locked);

            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "2 检查更新超时",
            );

            // 全选 5 个：alpha(锁定)/beta(Current)/gamma(未锁禁用可更新)/delta(未锁启用可更新)/local(未知)
            ui.invoke_mod_select_all();
            assert_eq!(ui.get_mod_sel_count(), 5);
            assert_eq!(ui.get_mod_batch_pick_count(), 2, "仅未锁可更新项计入可批量更新数");

            let seen_picks = Arc::new(Mutex::new(None::<(jar::batch::Target, Vec<jar::batch::Pick>)>));
            let seen_bg = Arc::clone(&seen_picks);
            let _preview_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(move |target, picks, _, _| {
                    *seen_bg.lock().unwrap() = Some((target, picks));
                    Ok(BatchPreviewData {
                        added: vec!["dep-api-1.0.jar".into()],
                        replaced: vec![
                            "gamma.jar.disabled -> gamma-0.9.jar.disabled".into(),
                            "delta.jar -> delta-1.5.jar".into(),
                        ],
                        conflicts: Vec::new(),
                        plan: Some(BatchPlanHandle::Fake(10)),
                    })
                }),
                apply: Arc::new(|_, _, _| Ok(())),
                can_undo: Arc::new(|_| Ok(false)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });

            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "2 生成预览超时",
            );
            let (got_target, got_picks) = seen_picks.lock().unwrap().clone().expect("应调用 preview");
            assert_eq!(got_target.instance_dir, game_root_a.join("versions").join("FabricA"));
            assert_eq!(got_target.mods_dir, shared_mods);
            assert_eq!(got_target.mc, "1.21.1");
            assert_eq!(got_target.loader, "fabric");
            assert_eq!(got_picks.len(), 2, "已锁定/Current/Unknown 不得进入 picks");
            assert!(got_picks.iter().any(|p| p.project_id == "proj-gamma"));
            assert!(got_picks.iter().any(|p| p.project_id == "proj-delta"));
            assert!(!got_picks.iter().any(|p| p.project_id == "proj-alpha"));
            assert_eq!(string_model(ui.get_mod_batch_added()), vec!["dep-api-1.0.jar"]);
            assert_eq!(string_model(ui.get_mod_batch_replaced()).len(), 2);
            assert!(ui.get_mod_batch_can_confirm());
            assert!(!ui.get_res_dl_busy());
            assert!(res_slot().lock().unwrap().is_none());

            // 关闭预览，再验证锁读取失败时禁止执行批量更新
            ui.invoke_mod_batch_cancel();
            assert!(!ui.get_show_mod_batch());

            let lock_file = game_root_a
                .join("versions")
                .join("FabricA")
                .join("glaze")
                .join("mod-locks.json");
            let orig_lock = std::fs::read(&lock_file).unwrap();
            std::fs::write(&lock_file, b"{broken-lock").unwrap();
            let preview_calls = Arc::new(AtomicUsize::new(0));
            let preview_calls_bg = Arc::clone(&preview_calls);
            let _bad_lock_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(move |_, _, _, _| {
                    preview_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Err("should not run".into())
                }),
                apply: Arc::new(|_, _, _| Ok(())),
                can_undo: Arc::new(|_| Ok(false)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });
            enter(&ui);
            wait_scan_done(&ui, "2 坏锁重扫超时");
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && find_row(u, "delta").update_kind == 1,
                Duration::from_secs(10),
                "2 坏锁检查更新超时",
            );
            ui.invoke_mod_select_all();
            assert_eq!(ui.get_mod_batch_pick_count(), 0, "锁读失败时可批量更新数必须为 0");
            ui.set_show_error(false);
            ui.invoke_mod_batch_update();
            assert_eq!(preview_calls.load(Ordering::SeqCst), 0, "锁读失败时禁止调用 preview");
            assert!(ui.get_show_error());
            ui.set_show_error(false);

            // 恢复锁文件并重新准备状态
            std::fs::write(&lock_file, orig_lock).unwrap();
            enter(&ui);
            wait_scan_done(&ui, "2 恢复锁重扫超时");
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "2 恢复锁检查更新超时",
            );
            ui.invoke_mod_select_all();
            assert_eq!(ui.get_mod_batch_pick_count(), 2);
        }

        // 3. 冲突禁确认：preview 返回 conflicts 且 plan=None，确认按钮禁用且直接回调不调 apply
        {
            let apply_calls = Arc::new(AtomicUsize::new(0));
            let apply_calls_bg = Arc::clone(&apply_calls);
            let _hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| {
                    Ok(BatchPreviewData {
                        added: vec!["dep-x.jar".into()],
                        replaced: vec!["delta.jar -> delta-1.5.jar".into()],
                        conflicts: vec!["冲突：delta 与现有插件要求不兼容的 API 版本".into()],
                        plan: None,
                    })
                }),
                apply: Arc::new(move |_, _, _| {
                    apply_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                can_undo: Arc::new(|_| Ok(false)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });

            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "3 冲突预览超时",
            );
            assert!(ui.get_show_mod_batch());
            assert_eq!(string_model(ui.get_mod_batch_conflicts()).len(), 1);
            assert!(!ui.get_mod_batch_can_confirm(), "存在冲突时不可确认");
            ui.invoke_mod_batch_confirm();
            assert_eq!(apply_calls.load(Ordering::SeqCst), 0, "冲突状态确认不得执行 apply");
            ui.invoke_mod_batch_cancel();
            assert!(!ui.get_show_mod_batch());
        }

        // 4. 双击防重入 + 一次消费 + 共享 mods 并发阻断（修改/启动/删除/改名/退出） + 成功后刷新与 can_undo
        let can_undo_state = Arc::new(AtomicBool::new(false));
        {
            let (apply_started_tx, apply_started_rx) = mpsc::channel();
            let apply_started_tx = Mutex::new(apply_started_tx);
            let (apply_release_tx, apply_release_rx) = mpsc::channel();
            let apply_release_rx = Mutex::new(apply_release_rx);
            let apply_calls = Arc::new(AtomicUsize::new(0));
            let apply_calls_bg = Arc::clone(&apply_calls);
            let delta_path_bg = delta_path.clone();
            let can_undo_apply = Arc::clone(&can_undo_state);
            let can_undo_read = Arc::clone(&can_undo_state);

            let _hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| {
                    Ok(BatchPreviewData {
                        added: Vec::new(),
                        replaced: vec!["delta.jar -> delta-1.5.jar".into()],
                        conflicts: Vec::new(),
                        plan: Some(BatchPlanHandle::Fake(42)),
                    })
                }),
                apply: Arc::new(move |token, _, _| {
                    assert_eq!(token, 42);
                    apply_calls_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = apply_started_tx.lock().unwrap().send(());
                    let _ = apply_release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    write_test_jar(&delta_path_bg, "delta", "DeltaMod", "1.5.0");
                    can_undo_apply.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                can_undo: Arc::new(move |_| Ok(can_undo_read.load(Ordering::SeqCst))),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });

            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "4 预览超时",
            );
            assert!(ui.get_mod_batch_can_confirm());

            // 连续双击确认：只触发一次 apply
            ui.invoke_mod_batch_confirm();
            ui.invoke_mod_batch_confirm();
            apply_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("4 apply 未启动");
            assert_eq!(apply_calls.load(Ordering::SeqCst), 1, "双击确认不得重入");
            assert!(ui.get_mod_batch_busy());
            assert!(ui.get_res_dl_busy());

            // 执行期间：阻止启禁用、切锁、卸载、退出、启动（含共享 mods 兄弟实例）、删除、改名
            let beta_idx = find_row(&ui, "beta").idx;
            let beta_before_disabled = find_row(&ui, "beta").disabled;
            ui.invoke_mod_toggle(beta_idx);
            assert_eq!(find_row(&ui, "beta").disabled, beta_before_disabled, "批次期间禁止启禁用");
            ui.invoke_mod_toggle_lock(beta_idx);
            assert!(!find_row(&ui, "beta").locked, "批次期间禁止改锁");
            ui.invoke_mod_uninstall(beta_idx);
            assert!(!ui.get_show_mod_del(), "批次期间禁止卸载");
            assert_eq!(
                crate::window_state::handle_close_request(&ui),
                slint::CloseRequestResponse::KeepWindowShown,
                "批次期间禁止关闭窗口"
            );
            ui.invoke_launch();
            assert!(!ui.get_launching(), "批次期间禁止启动本实例");
            select_inst("FabricB");
            ui.invoke_launch();
            assert!(!ui.get_launching(), "批次期间禁止启动共享 mods 同根实例");
            ui.invoke_prepare_delete();
            assert!(!ui.get_show_del(), "批次期间禁止删除共享 mods 实例");
            ui.set_edit_note(false);
            ui.set_edit_value(SharedString::from("FabricB-Renamed"));
            ui.set_show_edit(true);
            ui.invoke_edit_confirm();
            assert!(
                game_root_a.join("versions").join("FabricB").is_dir(),
                "批次期间禁止重命名共享 mods 实例"
            );
            select_inst("FabricA");

            let _ = apply_release_tx.send(());
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && !u.get_res_dl_busy() && u.get_mod_can_undo(),
                Duration::from_secs(10),
                "4 apply 完成超时",
            );
            wait_scan_done(&ui, "4 完成后重扫超时");
            assert!(res_slot().lock().unwrap().is_none());
            assert_eq!(find_row(&ui, "delta").ver.as_str(), "1.5.0");
            assert!(ui.get_mod_can_undo());
        }

        // 5. 目标快照核验与失效（选择/启禁用/隔离/切根/磁盘漂移）+ 迟到旧预览不污染新状态
        {
            let _check_hook = HookGuard::set(|_, _, _, inputs| sample_batch_rows(&inputs));
            let apply_calls = Arc::new(AtomicUsize::new(0));
            let apply_calls_bg = Arc::clone(&apply_calls);
            let _batch_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| {
                    Ok(BatchPreviewData {
                        added: Vec::new(),
                        replaced: vec!["delta.jar -> delta-1.5.jar".into()],
                        conflicts: Vec::new(),
                        plan: Some(BatchPlanHandle::Fake(55)),
                    })
                }),
                apply: Arc::new(move |_, _, _| {
                    apply_calls_bg.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
                can_undo: Arc::new(|_| Ok(true)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });

            // 先检查更新并勾选
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "5 检查更新超时",
            );
            ui.invoke_mod_select_all();

            // 5a. 改选择使旧预览失效
            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "5a 预览超时",
            );
            let beta_idx = find_row(&ui, "beta").idx;
            ui.invoke_mod_select(beta_idx);
            assert!(!ui.get_show_mod_batch(), "改选择必须立即使旧预览失效");
            ui.invoke_mod_batch_confirm();
            assert_eq!(apply_calls.load(Ordering::SeqCst), 0);

            // 5b. 切换版本隔离设置后未重扫直接确认：确认再核验必须拦截
            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "5b 预览超时",
            );
            let mut cfg_iso = settings::Settings::load();
            cfg_iso.version_isolation = true;
            cfg_iso.save().unwrap();
            ui.invoke_mod_batch_confirm();
            assert_eq!(apply_calls.load(Ordering::SeqCst), 0, "切隔离后确认必须拒绝旧计划");
            assert!(!ui.get_show_mod_batch());
            cfg_iso.version_isolation = false;
            cfg_iso.save().unwrap();

            // 5c. 切游戏根后直接确认：确认再核验必须拦截
            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "5c 预览超时",
            );
            paths::set_game_root(&game_root_b.to_string_lossy());
            ui.invoke_mod_batch_confirm();
            assert_eq!(apply_calls.load(Ordering::SeqCst), 0, "切游戏根后确认必须拒绝旧计划");
            assert!(!ui.get_show_mod_batch());
            paths::set_game_root(&game_root_a.to_string_lossy());

            // 5d. 预览后磁盘文件发生漂移再确认：确认再核验必须拦截
            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "5d 预览超时",
            );
            write_test_jar(&local_path, "localonly", "LocalDrift", "0.2.0");
            ui.invoke_mod_batch_confirm();
            assert_eq!(apply_calls.load(Ordering::SeqCst), 0, "文件漂移后确认必须拒绝旧计划");
            assert!(!ui.get_show_mod_batch());

            // 5e. 旧预览迟到回调在切实例后返回：不得污染新实例状态
            enter(&ui);
            wait_scan_done(&ui, "5e 重扫超时");
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "5e 检查更新超时",
            );
            ui.invoke_mod_select_all();

            let (p_started_tx, p_started_rx) = mpsc::channel();
            let p_started_tx = Mutex::new(p_started_tx);
            let (p_release_tx, p_release_rx) = mpsc::channel();
            let p_release_rx = Mutex::new(p_release_rx);
            let p_finished = Arc::new(AtomicBool::new(false));
            let p_finished_bg = Arc::clone(&p_finished);
            let _stale_hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(move |_, _, _, _| {
                    let _ = p_started_tx.lock().unwrap().send(());
                    let _ = p_release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                    p_finished_bg.store(true, Ordering::SeqCst);
                    Ok(BatchPreviewData {
                        added: vec!["stale.jar".into()],
                        replaced: Vec::new(),
                        conflicts: Vec::new(),
                        plan: Some(BatchPlanHandle::Fake(99)),
                    })
                }),
                apply: Arc::new(|_, _, _| Ok(())),
                can_undo: Arc::new(|_| Ok(false)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });

            ui.invoke_mod_batch_update();
            p_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("5e preview 未启动");
            select_inst("FabricB");
            enter(&ui);
            wait_scan_done(&ui, "5e 切到 FabricB 扫描超时");
            let _ = p_release_tx.send(());
            wait_flag(&p_finished, Duration::from_secs(5), "5e 迟到预览未结束");
            assert!(!ui.get_show_mod_batch(), "旧实例迟到预览不得弹出覆盖新实例");
            assert!(!ui.get_mod_batch_can_confirm());
            assert!(!ui.get_res_dl_busy());
            assert!(res_slot().lock().unwrap().is_none());
        }

        // 6. 取消归属校验与槽位释放（不能取消无关资源任务，取消本任务完整释放）
        {
            select_inst("FabricA");
            let _check_hook = HookGuard::set(|_, _, _, inputs| sample_batch_rows(&inputs));
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let cancel_observed = Arc::new(AtomicBool::new(false));
            let cancel_observed_bg = Arc::clone(&cancel_observed);
            let _hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| {
                    Ok(BatchPreviewData {
                        added: Vec::new(),
                        replaced: vec!["delta.jar -> delta-1.5.jar".into()],
                        conflicts: Vec::new(),
                        plan: Some(BatchPlanHandle::Fake(66)),
                    })
                }),
                apply: Arc::new(move |_, prog, _| {
                    let _ = started_tx.lock().unwrap().send(());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !prog.cancelled() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    cancel_observed_bg.store(prog.cancelled(), Ordering::SeqCst);
                    Err("已取消".into())
                }),
                can_undo: Arc::new(|_| Ok(true)),
                undo: Arc::new(|_| Ok(())),
                recover: Arc::new(|_| Ok(())),
            });

            enter(&ui);
            wait_scan_done(&ui, "6 准备 FabricA 超时");
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "6 检查更新超时",
            );
            ui.invoke_mod_select_all();

            // 6a. 无关资源任务占位时，批量更新/撤销/取消均不得取消或覆写它
            let (unrelated, _) =
                DownloadSlot::Resource.start(&ui, "unrelated-pack", "资源下载", "下载中");
            ui.invoke_mod_batch_update();
            ui.invoke_mod_batch_undo();
            ui.invoke_mod_batch_cancel();
            assert!(!unrelated.cancelled(), "不得取消无关资源任务");
            assert!(
                res_slot()
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(&p.cancel, &unrelated.cancel)),
                "不得抢占或清空无关资源任务槽位"
            );
            DownloadSlot::Resource.finish(&ui);

            // 6b. 正常进入 apply 后点击取消：置位本次 Progress.cancel 并释放资源槽
            ui.invoke_mod_batch_update();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && u.get_mod_batch_phase().as_str() == "ready",
                Duration::from_secs(10),
                "6b 预览超时",
            );
            ui.invoke_mod_batch_confirm();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("6b apply 未启动");
            ui.invoke_mod_batch_cancel();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && !u.get_res_dl_busy(),
                Duration::from_secs(10),
                "6b 取消释放超时",
            );
            wait_scan_done(&ui, "6b 取消后重扫超时");
            assert!(cancel_observed.load(Ordering::SeqCst), "取消必须传达到本次 Progress.cancel");
            assert!(res_slot().lock().unwrap().is_none(), "取消退出必须释放资源槽");
        }

        // 7. 撤销过程不可取消 + 回滚失败保留错误与备份提醒 + 撤销成功后刷新列表
        {
            let (undo_started_tx, undo_started_rx) = mpsc::channel();
            let undo_started_tx = Mutex::new(undo_started_tx);
            let (undo_release_tx, undo_release_rx) = mpsc::channel();
            let undo_release_rx = Mutex::new(undo_release_rx);
            let fail_first = Arc::new(AtomicBool::new(true));
            let fail_first_bg = Arc::clone(&fail_first);
            let can_undo_7 = Arc::new(AtomicBool::new(true));
            let can_undo_7_undo = Arc::clone(&can_undo_7);
            let can_undo_7_read = Arc::clone(&can_undo_7);
            let delta_path_bg = delta_path.clone();

            let _hook = BatchHookGuard::set(TestBatchHooks {
                preview: Arc::new(|_, _, _, _| Err("unused".into())),
                apply: Arc::new(|_, _, _| Err("unused".into())),
                can_undo: Arc::new(move |_| Ok(can_undo_7_read.load(Ordering::SeqCst))),
                undo: Arc::new(move |_| {
                    if fail_first_bg.swap(false, Ordering::SeqCst) {
                        let _ = undo_started_tx.lock().unwrap().send(());
                        let _ = undo_release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5));
                        Err("delta.jar 被占用，备份目录保留在 glaze/batch-undo-backup".into())
                    } else {
                        write_test_jar(&delta_path_bg, "delta", "DeltaMod", "1.0.0");
                        can_undo_7_undo.store(false, Ordering::SeqCst);
                        Ok(())
                    }
                }),
                recover: Arc::new(|_| Ok(())),
            });

            enter(&ui);
            wait_scan_done(&ui, "7 扫描超时");
            assert!(ui.get_mod_can_undo());

            // 7a. 首次撤销：进行中不可取消；失败后弹窗且重扫后仍保留页面错误与备份提醒
            ui.set_show_error(false);
            ui.invoke_mod_batch_undo();
            undo_started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("7a undo 未启动");
            assert!(ui.get_mod_batch_busy());
            assert!(ui.get_mod_batch_uncancellable(), "回滚过程不可取消");
            ui.invoke_mod_batch_cancel();
            assert!(ui.get_mod_batch_busy(), "回滚期间取消必须被忽略");

            let _ = undo_release_tx.send(());
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && !u.get_res_dl_busy() && u.get_show_error(),
                Duration::from_secs(10),
                "7a 撤销失败返回超时",
            );
            wait_scan_done(&ui, "7a 撤销失败后重扫超时");
            assert!(
                ui.get_mod_batch_notice().contains("备份"),
                "回滚失败后即使重扫也必须保留备份与错误提醒"
            );
            assert!(ui.get_mod_can_undo(), "回滚失败保留备份时仍应可再次尝试撤销");
            assert!(res_slot().lock().unwrap().is_none());
            ui.set_show_error(false);

            // 7b. 再次撤销成功：恢复旧文件、刷新列表、清除提醒、重置 can_undo 并释放资源槽
            ui.invoke_mod_batch_undo();
            wait_until(
                &ui,
                |u| !u.get_mod_batch_busy() && !u.get_res_dl_busy() && !u.get_mod_can_undo(),
                Duration::from_secs(10),
                "7b 撤销成功超时",
            );
            wait_scan_done(&ui, "7b 撤销成功后重扫超时");
            assert!(ui.get_mod_batch_notice().is_empty(), "撤销成功后清除旧失败提醒");
            assert!(!ui.get_mod_can_undo());
            assert_eq!(
                find_row(&ui, "delta").ver.as_str(),
                "1.0.0",
                "撤销成功后列表必须刷新显示恢复后的旧版本"
            );
            assert!(res_slot().lock().unwrap().is_none());
        }

        reset_mods_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
