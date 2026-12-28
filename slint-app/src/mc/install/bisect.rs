//! G12：辅助二分排错核心。
//!
//! 只读预览依赖分组；用户确认原始问题后建立独立持久事务；每轮只临时禁用
//! 已启用 JAR 的后缀 `.disabled` 并在反馈后恢复；原先已禁用文件只校验、
//! 永不纳入改名计划。日志位于启动器根目录 `glaze/bisect/<UUID>/NNNNNNNN.json`，
//! 不进入缓存、临时目录或实例内部。不调用启动、Java、安装、联网或进程终止。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs as std_fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::mc::install::cloning;
use crate::mc::install::health::{self, BisectLoaderEvidence, HealthError, HealthTarget};
use crate::net::Progress;

mod fs;
mod group;
mod journal;
#[cfg(test)]
mod tests;

use journal::{
    JournalAlgo, JournalChain, JournalFile, JournalLoader, JournalOp, JournalOrigin,
    JournalPendingFeedback, JournalRecord, JournalRound, JournalTarget,
};
use fs::{DirId, JournalBase};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Cancelled,
    PlanStale(String),
    UnsafePath(String),
    MetadataUnknown(String),
    Busy(String),
    RecoveryRequired(String),
    InvalidState(String),
    Finished(String),
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cancelled => write!(f, "已取消"),
            Error::PlanStale(m) => write!(f, "计划已失效：{m}"),
            Error::UnsafePath(m) => write!(f, "路径或文件不安全：{m}"),
            Error::MetadataUnknown(m) => write!(f, "元数据未知：{m}"),
            Error::Busy(m) => write!(f, "当前忙碌：{m}"),
            Error::RecoveryRequired(m) => write!(f, "需要恢复：{m}"),
            Error::InvalidState(m) => write!(f, "当前状态不允许该操作：{m}"),
            Error::Finished(m) => write!(f, "排错已结束：{m}"),
            Error::Failed(m) => write!(f, "操作失败：{m}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) game_root: PathBuf,
    pub(crate) version: String,
    pub(crate) isolated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feedback {
    Reproduced,
    NotReproduced,
    Inconclusive,
}

impl Feedback {
    fn as_str(self) -> &'static str {
        match self {
            Feedback::Reproduced => "reproduced",
            Feedback::NotReproduced => "not_reproduced",
            Feedback::Inconclusive => "inconclusive",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Ready,
    Applying,
    AwaitingFeedback,
    Restoring,
    RecoveryRequired,
    Finished,
}

impl Phase {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "Ready" => Some(Phase::Ready),
            "Applying" => Some(Phase::Applying),
            "AwaitingFeedback" => Some(Phase::AwaitingFeedback),
            "Restoring" => Some(Phase::Restoring),
            "RecoveryRequired" => Some(Phase::RecoveryRequired),
            "Finished" => Some(Phase::Finished),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct View {
    pub(crate) phase: Phase,
    pub(crate) target_label: String,
    pub(crate) status: String,
    pub(crate) groups: Vec<GroupView>,
    pub(crate) candidates: Vec<String>,
    pub(crate) history: Vec<String>,
    pub(crate) changed_files: Vec<String>,
    pub(crate) warnings: Vec<String>,
    pub(crate) recovery_detail: String,
    pub(crate) round_id: u64,
    pub(crate) can_execute: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupView {
    pub(crate) label: String,
    pub(crate) files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoundView {
    pub(crate) round_id: u64,
    pub(crate) keep: Vec<String>,
    pub(crate) disable: Vec<String>,
    pub(crate) changed_files: Vec<String>,
    pub(crate) warning: String,
}

#[derive(Debug)]
pub(crate) struct Plan {
    record: JournalRecord,
    blockers: Vec<String>,
    plan_digest: String,
    view: View,
}

impl Plan {
    pub(crate) fn view(&self) -> View {
        self.view.clone()
    }
}

pub(crate) struct Session {
    id: String,
    record: JournalRecord,
    chain: JournalChain,
    base: JournalBase,
    plan_digest: String,
}

impl Session {
    pub(crate) fn view(&self) -> View {
        base_view(&self.record)
    }

    fn mark_recovery(&mut self, detail: String) {
        if self.record.phase == "Finished" {
            return;
        }
        let mut next = self.record.clone();
        next.phase = "RecoveryRequired".into();
        next.status = "恢复前校验失败或操作中断，需要人工核对并恢复原始状态".into();
        next.recovery_detail = detail.clone();
        let progress = Progress::default();
        match journal::write_new(&mut self.chain, &mut next, &progress) {
            Ok(()) => {
                self.record = next;
            }
            Err(_) => {
                self.record.phase = "RecoveryRequired".into();
                self.record.status = "恢复前校验失败或操作中断，需要人工核对并恢复原始状态"
                    .into();
                self.record.recovery_detail = detail;
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        release_active(&self.id);
    }
}

#[derive(Debug)]
pub(crate) struct RoundPreview {
    session_id: String,
    journal_digest: String,
    plan_digest: String,
    round: JournalRound,
}

impl RoundPreview {
    pub(crate) fn view(&self) -> RoundView {
        RoundView {
            round_id: self.round.round_id,
            keep: self.round.keep.clone(),
            disable: self.round.disable.clone(),
            changed_files: self.round.changed_files.clone(),
            warning: self.round.warning.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecoveryId {
    id: String,
    digest: String,
}

#[derive(Debug)]
pub(crate) struct RecoveryInfo {
    pub(crate) id: RecoveryId,
    pub(crate) view: View,
}

static ACTIVE_BISECT: Mutex<Option<String>> = Mutex::new(None);

fn active_guard() -> std::sync::MutexGuard<'static, Option<String>> {
    ACTIVE_BISECT.lock().unwrap_or_else(|e| e.into_inner())
}

fn acquire_active(id: &str) -> Result<(), Error> {
    let mut guard = active_guard();
    if guard.is_some() {
        return Err(Error::Busy("已有进行中的 G12 排错会话".into()));
    }
    *guard = Some(id.to_string());
    Ok(())
}

fn release_active(id: &str) {
    let mut guard = active_guard();
    if guard.as_deref() == Some(id) {
        *guard = None;
    }
}

fn active_is_id(id: &str) -> bool {
    active_guard().as_deref() == Some(id)
}

fn active_is_none() -> bool {
    active_guard().is_none()
}

#[cfg(test)]
pub(crate) fn crash_point(name: &str) {
    if let Ok(value) = std::env::var("G12_CRASH_AT") {
        if value == name {
            std::process::exit(86);
        }
    }
}

#[cfg(not(test))]
fn crash_point(_name: &str) {}

#[cfg(test)]
thread_local! {
    static TEST_CANCEL_AFTER_FIRST_APPLIED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn test_arm_cancel_after_first_applied() {
    TEST_CANCEL_AFTER_FIRST_APPLIED.with(|c| c.set(true));
}

#[cfg(test)]
fn test_take_cancel_after_first_applied() -> bool {
    TEST_CANCEL_AFTER_FIRST_APPLIED.with(|c| {
        let armed = c.get();
        c.set(false);
        armed
    })
}

#[cfg(not(test))]
fn test_take_cancel_after_first_applied() -> bool {
    false
}

fn sanitize_short(text: &str, max: usize) -> String {
    health::sanitize_text(text, max)
}

fn map_health_error(err: HealthError) -> Error {
    match err {
        HealthError::Cancelled => Error::Cancelled,
        HealthError::InvalidTarget(m) => Error::InvalidState(format!("实例目标无效：{m}")),
        HealthError::InvalidSelection(m) => Error::InvalidState(m),
        HealthError::Changed(m) => Error::PlanStale(m),
        HealthError::Busy(m) => Error::Busy(m),
        HealthError::Unsafe(m) => Error::UnsafePath(m),
        HealthError::Failed(m) => Error::Failed(m),
    }
}

fn current_loader_evidence(
    game_root: &Path,
    version: &str,
    isolated: bool,
    progress: &Progress,
) -> Result<BisectLoaderEvidence, Error> {
    let target = HealthTarget {
        game_root: game_root.to_path_buf(),
        version: version.to_string(),
        isolated,
        java_path: String::new(),
        window_mode: "window".into(),
        width: 1280,
        height: 720,
    };
    health::bisect_loader_evidence(&target, progress).map_err(map_health_error)
}

fn target_label(record: &JournalRecord) -> String {
    let mode = if record.target.isolated {
        "隔离实例"
    } else {
        "共享目录"
    };
    format!(
        "{}（{}）· {}",
        sanitize_short(&record.target.version, 80),
        mode,
        record.target.game_root
    )
}

fn current_changed_files(record: &JournalRecord) -> Vec<String> {
    let mut out = Vec::new();
    for file in &record.files {
        if file.current_name != file.original_name {
            let rel = format!("{}/{}", record.target.mods_rel, file.current_name);
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    if let Some(op) = &record.pending_intent {
        let rel = format!("{}/{}", record.target.mods_rel, op.to);
        if !out.contains(&rel) {
            out.push(rel);
        }
    }
    out
}

fn round_id_for(record: &JournalRecord) -> u64 {
    if let Some(round) = &record.current_round {
        round.round_id
    } else if record.algo.next_round_id > 1 {
        record.algo.next_round_id - 1
    } else {
        0
    }
}

fn session_can_execute(record: &JournalRecord) -> bool {
    match record.phase.as_str() {
        "Ready" => record.algo.halted.is_none() && record.algo.candidate_groups.len() >= 2,
        "AwaitingFeedback" => true,
        _ => false,
    }
}

fn base_view(record: &JournalRecord) -> View {
    let phase = Phase::parse(&record.phase).unwrap_or(Phase::RecoveryRequired);
    let mut warnings = record.warnings.clone();
    for issue in &record.loader.evidence {
        if !warnings.contains(issue) {
            warnings.push(issue.clone());
        }
    }
    if !record.recovery_detail.is_empty()
        && !warnings.contains(&record.recovery_detail)
    {
        warnings.push(record.recovery_detail.clone());
    }
    let candidates = record
        .algo
        .candidate_groups
        .iter()
        .filter_map(|&idx| record.groups.get(idx).map(|g| g.label.clone()))
        .collect();
    View {
        phase,
        target_label: target_label(record),
        status: record.status.clone(),
        groups: record
            .groups
            .iter()
            .map(|g| GroupView {
                label: g.label.clone(),
                files: g.files.clone(),
            })
            .collect(),
        candidates,
        history: record.history.clone(),
        changed_files: current_changed_files(record),
        warnings,
        recovery_detail: record.recovery_detail.clone(),
        round_id: round_id_for(record),
        can_execute: session_can_execute(record),
    }
}

fn compute_plan_digest(record: &JournalRecord) -> Result<String, Error> {
    let bytes = serde_json::to_vec(&(
        &record.target,
        &record.origin,
        record.config_present,
        &record.config_digest,
        &record.loader,
        &record.files,
        &record.groups,
    ))
    .map_err(|e| Error::Failed(format!("无法计算计划摘要：{e}")))?;
    Ok(fs::sha256_hex(&bytes))
}

fn safe_mod_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.chars().any(|c| c.is_control())
        && !name.ends_with(' ')
        && !name.ends_with('.')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModKind {
    Enabled,
    Disabled,
    Other,
}

fn classify_mod_file(name: &str) -> Result<ModKind, Error> {
    if !safe_mod_file_name(name) {
        return Err(Error::UnsafePath(format!(
            "Mod 文件名不安全：{}",
            sanitize_short(name, 80)
        )));
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".jar.disabled") {
        if name.len() <= ".jar.disabled".len() {
            return Err(Error::UnsafePath("Mod 文件名为空占位".into()));
        }
        return Ok(ModKind::Disabled);
    }
    if lower.ends_with(".jar") {
        if name.len() <= 4 {
            return Err(Error::UnsafePath("Mod 文件名缺少主体".into()));
        }
        return Ok(ModKind::Enabled);
    }
    if lower.ends_with(".disabled") {
        return Err(Error::UnsafePath(format!(
            "不支持的双后缀或异常禁用占位文件：{}",
            sanitize_short(name, 80)
        )));
    }
    Ok(ModKind::Other)
}

fn verify_origin(record: &JournalRecord) -> Result<PathBuf, Error> {
    let root_path = PathBuf::from(&record.origin.root_path);
    if !root_path.is_absolute() {
        return Err(Error::UnsafePath("事务记录的游戏根路径不是绝对路径".into()));
    }
    let _pins = fs::pin_local(&root_path)?;
    let (root_handle, root_id, root_canon) =
        fs::open_dir_locked(&root_path, "游戏根目录")?;
    drop(root_handle);
    if root_id != record.origin.root_id
        || !fs::same_path(&root_canon, &PathBuf::from(&record.origin.root_canonical))
    {
        return Err(Error::UnsafePath("游戏根目录身份或解析路径已变化".into()));
    }
    let versions_path = root_path.join("versions");
    let (vh, versions_id, versions_canon) =
        fs::open_dir_locked(&versions_path, "版本目录")?;
    drop(vh);
    if versions_id != record.origin.versions_id
        || !fs::same_path(&versions_canon, &PathBuf::from(&record.origin.versions_canonical))
        || !fs::same_path(
            &versions_canon,
            &fs::canonical_child(&root_canon, "versions"),
        )
    {
        return Err(Error::UnsafePath("版本目录身份或解析路径已变化".into()));
    }
    crate::mc::modpack::missing::validate_segment(&record.target.version)
        .map_err(|e| Error::UnsafePath(format!("记录中的版本名无效：{e}")))?;
    crate::mc::install::validate_name(&record.target.version)
        .map_err(|e| Error::UnsafePath(format!("记录中的版本名无效：{e}")))?;
    let instance_path = versions_path.join(&record.target.version);
    let (ih, instance_id, instance_canon) =
        fs::open_dir_locked(&instance_path, "实例目录")?;
    drop(ih);
    if instance_id != record.origin.instance_id
        || !fs::same_path(
            &instance_canon,
            &PathBuf::from(&record.origin.instance_canonical),
        )
        || !fs::same_path(
            &instance_canon,
            &fs::canonical_child(
                &root_canon,
                &format!("versions/{}", record.target.version),
            ),
        )
    {
        return Err(Error::UnsafePath("实例目录身份或解析路径已变化".into()));
    }
    let game_path = crate::paths::instance_dir_at(
        &root_path,
        &record.target.version,
        record.target.isolated,
    );
    let (gh, game_id, game_canon) = fs::open_dir_locked(&game_path, "实例游戏目录")?;
    drop(gh);
    let expected_game_canon = if record.target.isolated {
        &instance_canon
    } else {
        &root_canon
    };
    if game_id != record.origin.game_id
        || !fs::same_path(&game_canon, &PathBuf::from(&record.origin.game_canonical))
        || !fs::same_path(&game_canon, expected_game_canon)
    {
        return Err(Error::UnsafePath("实例游戏目录身份或解析路径已变化".into()));
    }
    let expected_mods_rel = if record.target.isolated {
        format!("versions/{}/mods", record.target.version)
    } else {
        "mods".to_string()
    };
    if record.target.mods_rel != expected_mods_rel {
        return Err(Error::UnsafePath("记录中的 mods 路径类别不一致".into()));
    }
    let mods_path = game_path.join("mods");
    let (mh, mods_id, mods_canon) = fs::open_dir_locked(&mods_path, "mods 目录")?;
    drop(mh);
    if mods_id != record.origin.mods_id
        || !fs::same_path(&mods_canon, &PathBuf::from(&record.origin.mods_canonical))
        || !fs::same_path(
            &mods_canon,
            &fs::canonical_child(&root_canon, &record.target.mods_rel),
        )
    {
        return Err(Error::UnsafePath("mods 目录身份或解析路径已变化".into()));
    }
    if record.origin.root_id.volume != record.origin.versions_id.volume
        || record.origin.root_id.volume != record.origin.instance_id.volume
        || record.origin.root_id.volume != record.origin.game_id.volume
        || record.origin.root_id.volume != record.origin.mods_id.volume
        || record.origin.mods_id.volume != mods_id.volume
    {
        return Err(Error::UnsafePath("目标文件与目录不在同一本地卷".into()));
    }
    Ok(mods_path)
}

fn read_mods_entries(mods_path: &Path) -> Result<Vec<String>, Error> {
    let rd = std_fs::read_dir(mods_path)
        .map_err(|e| Error::Failed(format!("读取 mods 目录失败：{e}")))?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| Error::Failed(format!("读取 mods 目录失败：{e}")))?;
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| Error::UnsafePath("mods 目录包含非 UTF-8 文件名".into()))?;
        let meta = std_fs::symlink_metadata(entry.path())
            .map_err(|e| Error::Failed(format!("检查 mods 条目失败：{e}")))?;
        if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::UnsafePath(format!(
                "mods 目录条目不是普通文件：{}",
                sanitize_short(&name, 80)
            )));
        }
        if !safe_mod_file_name(&name) {
            return Err(Error::UnsafePath("mods 目录包含非法文件名".into()));
        }
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn verify_names_set(record: &JournalRecord, original: bool) -> Result<PathBuf, Error> {
    let mods_path = verify_origin(record)?;
    let mut expected = BTreeMap::new();
    for file in &record.files {
        let name = if original {
            if file.current_name != file.original_name {
                return Err(Error::PlanStale(format!(
                    "文件 {} 尚未恢复到原始名称",
                    file.original_name
                )));
            }
            file.original_name.clone()
        } else {
            file.current_name.clone()
        };
        if expected.insert(name.clone(), ()).is_some() {
            return Err(Error::UnsafePath("文件当前名称存在冲突".into()));
        }
    }
    let actual = read_mods_entries(&mods_path)?;
    if actual.len() != expected.len() {
        return Err(Error::PlanStale("mods 目录文件集合已变化".into()));
    }
    for name in &actual {
        if !expected.contains_key(name) {
            return Err(Error::PlanStale(format!(
                "mods 目录出现外来文件：{}",
                sanitize_short(name, 80)
            )));
        }
    }
    Ok(mods_path)
}

fn verify_state(
    record: &JournalRecord,
    original: bool,
    progress: &Progress,
) -> Result<(), Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    let mods_path = verify_names_set(record, original)?;
    for file in &record.files {
        if progress.cancelled() {
            return Err(Error::Cancelled);
        }
        let name = if original {
            &file.original_name
        } else {
            &file.current_name
        };
        fs::verify_file_identity(&mods_path.join(name), file, Some(progress))?;
    }
    let _ = verify_origin(record)?;
    Ok(())
}

fn verify_context(record: &JournalRecord, progress: &Progress) -> Result<(), Error> {
    let root_path = PathBuf::from(&record.origin.root_path);
    let (present, digest) =
        health::bisect_config_snapshot(&root_path, &record.target.version).map_err(|e| {
            Error::MetadataUnknown(format!(
                "实例配置无法安全读取：{}",
                sanitize_short(&e, 180)
            ))
        })?;
    if present != record.config_present || digest != record.config_digest {
        return Err(Error::PlanStale("实例配置快照已变化".into()));
    }
    let evidence = current_loader_evidence(
        &root_path,
        &record.target.version,
        record.target.isolated,
        progress,
    )?;
    if evidence.mc != record.loader.mc
        || evidence.loader != record.loader.loader
        || evidence.loader_version != record.loader.loader_version
        || evidence.reliable != record.loader.reliable
    {
        return Err(Error::PlanStale("实例加载器证据已变化".into()));
    }
    Ok(())
}

pub(crate) fn preview(target: Target, progress: &Progress) -> Result<Plan, Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    if target.game_root.as_os_str().is_empty() {
        return Err(Error::InvalidState("游戏根目录为空".into()));
    }
    crate::mc::modpack::missing::validate_segment(&target.version)
        .map_err(|e| Error::InvalidState(format!("版本名不安全：{e}")))?;
    crate::mc::install::validate_name(&target.version)
        .map_err(|e| Error::InvalidState(format!("版本名无效：{e}")))?;
    let root_path = fs::absolutize(&target.game_root)?;
    let _pins = fs::pin_local(&root_path)?;
    let (root_handle, root_id, root_canon) = fs::open_dir_locked(&root_path, "游戏根目录")?;
    drop(root_handle);
    let versions_path = root_path.join("versions");
    let (vh, versions_id, versions_canon) = fs::open_dir_locked(&versions_path, "版本目录")?;
    drop(vh);
    if !fs::same_path(
        &versions_canon,
        &fs::canonical_child(&root_canon, "versions"),
    ) {
        return Err(Error::UnsafePath("版本目录解析路径异常".into()));
    }
    let instance_path = versions_path.join(&target.version);
    let (ih, instance_id, instance_canon) = fs::open_dir_locked(&instance_path, "实例目录")?;
    drop(ih);
    if !fs::same_path(
        &instance_canon,
        &fs::canonical_child(&root_canon, &format!("versions/{}", target.version)),
    ) {
        return Err(Error::UnsafePath("实例目录解析路径异常".into()));
    }
    let game_path =
        crate::paths::instance_dir_at(&root_path, &target.version, target.isolated);
    let (gh, game_id, game_canon) = fs::open_dir_locked(&game_path, "实例游戏目录")?;
    drop(gh);
    let expected_game_canon = if target.isolated {
        &instance_canon
    } else {
        &root_canon
    };
    if !fs::same_path(&game_canon, expected_game_canon) {
        return Err(Error::UnsafePath("实例游戏目录解析路径异常".into()));
    }
    if versions_id.volume != root_id.volume
        || instance_id.volume != root_id.volume
        || game_id.volume != root_id.volume
    {
        return Err(Error::UnsafePath("游戏目录与版本目录不在同一本地卷".into()));
    }
    let mods_rel = if target.isolated {
        format!("versions/{}/mods", target.version)
    } else {
        "mods".to_string()
    };
    let mods_path = game_path.join("mods");
    let mods_exists = match std_fs::symlink_metadata(&mods_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(Error::Failed(format!("检查 mods 目录失败：{e}"))),
        Ok(meta) => {
            if cloning::is_reparse(&meta)
                || meta.file_type().is_symlink()
                || !meta.is_dir()
            {
                return Err(Error::UnsafePath("mods 路径不是安全普通目录".into()));
            }
            true
        }
    };
    let (mods_id, mods_canon) = if mods_exists {
        let (mh, id, canon) = fs::open_dir_locked(&mods_path, "mods 目录")?;
        drop(mh);
        if !fs::same_path(
            &canon,
            &fs::canonical_child(&root_canon, &mods_rel),
        ) {
            return Err(Error::UnsafePath("mods 目录解析路径超出游戏根或存在别名".into()));
        }
        if id.volume != root_id.volume {
            return Err(Error::UnsafePath("mods 目录与游戏根不在同一本地卷".into()));
        }
        (id, canon)
    } else {
        (game_id, game_canon.clone())
    };

    let (config_present, config_digest) =
        health::bisect_config_snapshot(&root_path, &target.version).map_err(|e| {
            Error::MetadataUnknown(format!(
                "实例配置不可信或损坏：{}",
                sanitize_short(&e, 180)
            ))
        })?;
    let loader = current_loader_evidence(
        &root_path,
        &target.version,
        target.isolated,
        progress,
    )?;

    let mut blockers: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut files: Vec<JournalFile> = Vec::new();
    let mut mod_inputs: Vec<group::ModInput> = Vec::new();

    if !target.isolated {
        blockers.push("共享目录仅支持只读预览，禁止执行 Mod 改名".into());
    }
    if !mods_exists {
        blockers.push("mods 目录不存在，没有可测试的已启用 Mod".into());
    } else {
        let rd = std_fs::read_dir(&mods_path)
            .map_err(|e| Error::Failed(format!("读取 mods 目录失败：{e}")))?;
        let mut raw_entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in rd {
            if progress.cancelled() {
                return Err(Error::Cancelled);
            }
            let entry =
                entry.map_err(|e| Error::Failed(format!("读取 mods 目录失败：{e}")))?;
            let name = entry
                .file_name()
                .to_str()
                .map(str::to_string)
                .ok_or_else(|| Error::UnsafePath("mods 目录包含非 UTF-8 文件名".into()))?;
            raw_entries.push((name, entry.path()));
        }
        raw_entries.sort_by_key(|e| e.0.clone());
        if raw_entries.len() > fs::MAX_MOD_FILES {
            return Err(Error::UnsafePath(format!(
                "mods 目录文件数超过 {} 上限",
                fs::MAX_MOD_FILES
            )));
        }
        let mut lower_names: BTreeMap<String, String> = BTreeMap::new();
        let mut classifications: Vec<(String, ModKind)> = Vec::new();
        for (name, path) in &raw_entries {
            if progress.cancelled() {
                return Err(Error::Cancelled);
            }
            if !safe_mod_file_name(name) {
                return Err(Error::UnsafePath(format!(
                    "Mod 文件名不安全：{}",
                    sanitize_short(name, 80)
                )));
            }
            let lower = name.to_ascii_lowercase();
            if let Some(prev) = lower_names.insert(lower, name.clone()) {
                return Err(Error::UnsafePath(format!(
                    "Mod 文件名存在大小写冲突：{} 与 {}",
                    sanitize_short(&prev, 80),
                    sanitize_short(name, 80)
                )));
            }
            let kind = classify_mod_file(name)?;
            let meta = std_fs::symlink_metadata(path)
                .map_err(|e| Error::Failed(format!("检查 Mod 文件失败：{e}")))?;
            if cloning::is_reparse(&meta)
                || meta.file_type().is_symlink()
                || !meta.is_file()
            {
                return Err(Error::UnsafePath(format!(
                    "Mod 条目不是普通文件：{}",
                    sanitize_short(name, 80)
                )));
            }
            let mut locked =
                fs::open_locked_file_progress(path, "Mod 文件", true, progress)?;
            if locked.links != 1 {
                return Err(Error::UnsafePath(format!(
                    "Mod 文件 {} 链接数不是 1，拒绝操作硬链接",
                    sanitize_short(name, 80)
                )));
            }
            if locked.identity.volume != mods_id.volume {
                return Err(Error::UnsafePath(format!(
                    "Mod 文件 {} 与 mods 目录不在同一本地卷",
                    sanitize_short(name, 80)
                )));
            }
            if kind == ModKind::Enabled {
                let loader_arg = if loader.reliable {
                    loader.loader.as_deref()
                } else {
                    None
                };
                let metadata =
                    health::bisect_metadata_file(path, name, progress, loader_arg);
                if progress.cancelled() {
                    return Err(Error::Cancelled);
                }
                let (total, sha) = fs::hash_handle(&mut locked.file, "Mod 文件", Some(progress))?;
                if total != locked.size || sha != locked.sha256 {
                    return Err(Error::PlanStale(format!(
                        "Mod 文件 {} 在读取元数据期间发生变化",
                        sanitize_short(name, 80)
                    )));
                }
                mod_inputs.push(group::ModInput {
                    name: name.clone(),
                    meta: metadata,
                });
            }
            files.push(JournalFile {
                original_name: name.clone(),
                original_enabled: kind == ModKind::Enabled,
                modifiable: kind == ModKind::Enabled,
                volume: locked.identity.volume,
                index: locked.identity.index,
                size: locked.size,
                sha256: locked.sha256,
                current_name: name.clone(),
            });
            classifications.push((name.clone(), kind));
        }
        let all_lower: BTreeSet<String> = lower_names.keys().cloned().collect();
        for (name, kind) in &classifications {
            if *kind == ModKind::Enabled {
                let disabled_lower = format!("{name}.disabled").to_ascii_lowercase();
                if all_lower.contains(&disabled_lower) {
                    blockers.push(format!(
                        "文件名冲突：{} 的禁用目标已存在，拒绝执行",
                        sanitize_short(name, 80)
                    ));
                }
            }
        }
        let enabled_count = classifications
            .iter()
            .filter(|(_, k)| *k == ModKind::Enabled)
            .count();
        if enabled_count == 0 {
            blockers.push("没有已启用的 Mod JAR 可供排错".into());
        }
    }

    let outcome = group::build_groups(&loader, &mod_inputs);
    blockers.extend(outcome.blockers);
    warnings.extend(outcome.warnings);
    warnings.push(
        "排错不会自动启动或终止游戏；每次应用、反馈、结束或恢复前请确认外部游戏已完全结束。"
            .into(),
    );
    let groups = outcome.groups;
    let group_count = groups.len();
    let can_execute = blockers.is_empty() && target.isolated && !groups.is_empty();
    let mut record = JournalRecord {
        schema: journal::SCHEMA,
        id: String::new(),
        seq: 0,
        prev_hash: String::new(),
        phase: "Ready".into(),
        plan_digest: String::new(),
        target: JournalTarget {
            game_root: fs::path_to_string(&root_path, "游戏根目录")?,
            version: target.version.clone(),
            isolated: target.isolated,
            mods_rel,
        },
        origin: JournalOrigin {
            root_path: fs::path_to_string(&root_path, "游戏根目录")?,
            root_canonical: fs::path_to_string(&root_canon, "游戏根目录")?,
            versions_canonical: fs::path_to_string(&versions_canon, "版本目录")?,
            instance_canonical: fs::path_to_string(&instance_canon, "实例目录")?,
            game_canonical: fs::path_to_string(&game_canon, "实例游戏目录")?,
            mods_canonical: fs::path_to_string(&mods_canon, "mods 目录")?,
            root_id,
            versions_id,
            instance_id,
            game_id,
            mods_id,
        },
        config_present,
        config_digest,
        loader: JournalLoader {
            mc: loader.mc.clone(),
            loader: loader.loader.clone(),
            loader_version: loader.loader_version.clone(),
            reliable: loader.reliable,
            evidence: loader.issues.clone(),
        },
        files,
        groups,
        warnings,
        algo: JournalAlgo {
            candidate_groups: (0..group_count).collect(),
            granularity: 2,
            chunk_index: 0,
            next_round_id: 1,
            tested: Vec::new(),
            halted: None,
        },
        history: Vec::new(),
        current_round: None,
        pending_restore: Vec::new(),
        pending_intent: None,
        pending_feedback: None,
        status: String::new(),
        recovery_detail: String::new(),
    };
    let digest = compute_plan_digest(&record)?;
    record.plan_digest = digest.clone();
    record.status = if can_execute {
        "已生成只读排错计划；请先确认原始问题可复现，再开始会话".into()
    } else {
        "当前实例不满足安全执行条件，仅可查看分组与风险".into()
    };
    let mut view = base_view(&record);
    view.phase = Phase::Ready;
    view.can_execute = can_execute;
    view.status = record.status.clone();
    let mut final_warnings = Vec::new();
    for b in &blockers {
        final_warnings.push(format!("阻止执行：{b}"));
    }
    for w in &record.warnings {
        final_warnings.push(w.clone());
    }
    view.warnings = final_warnings;
    view.history.clear();
    view.changed_files.clear();
    view.recovery_detail.clear();
    view.round_id = 0;
    Ok(Plan {
        record,
        blockers,
        plan_digest: digest,
        view,
    })
}

pub(crate) fn begin(plan: Plan, progress: &Progress) -> Result<Session, Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    if !plan.view.can_execute {
        let reason = if plan.blockers.is_empty() {
            "当前实例不满足安全执行条件".to_string()
        } else {
            plan.blockers.join("；")
        };
        return Err(Error::InvalidState(reason));
    }
    if compute_plan_digest(&plan.record)? != plan.plan_digest {
        return Err(Error::PlanStale("计划摘要不一致".into()));
    }
    verify_state(&plan.record, true, progress)?;
    verify_context(&plan.record, progress)?;
    let base = fs::ensure_journal_base()?;
    let existing = journal::list_txn_ids(&base)?;
    for old_id in existing {
        let loaded = journal::load_txn_optional(&base, &old_id)?;
        if loaded.is_some_and(|old| old.record.phase != "Finished") {
            return Err(Error::Busy(
                "存在未完成的 G12 事务，请先恢复原始状态后再开始新会话".into(),
            ));
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    acquire_active(&id)?;
    let txn = match fs::create_txn_dir(&base, &id) {
        Ok(v) => v,
        Err(e) => {
            release_active(&id);
            return Err(e);
        }
    };
    let mut record = plan.record;
    record.id = id.clone();
    record.schema = journal::SCHEMA;
    record.phase = "Ready".into();
    record.plan_digest = plan.plan_digest.clone();
    record.current_round = None;
    record.pending_restore.clear();
    record.pending_intent = None;
    record.pending_feedback = None;
    record.history.clear();
    record.recovery_detail.clear();
    record.status = if record.algo.candidate_groups.len() <= 1 && !record.groups.is_empty() {
        "只有一个候选分组，无需继续二分；请查看候选后结束会话".into()
    } else {
        "排错会话已创建，原始状态已记录；尚未修改任何文件".into()
    };
    let mut chain = JournalChain {
        txn,
        last_seq: 0,
        last_hash: journal::GENESIS_HASH.to_string(),
    };
    if let Err(e) = journal::write_new(&mut chain, &mut record, progress) {
        fs::cleanup_empty_txn_dir(&chain.txn);
        release_active(&id);
        return Err(e);
    }
    crash_point("after_begin_journal");
    Ok(Session {
        id,
        record,
        chain,
        base,
        plan_digest: plan.plan_digest,
    })
}

pub(crate) fn next_round(session: &Session) -> Result<RoundPreview, Error> {
    match session.record.phase.as_str() {
        "Ready" => {}
        "Finished" => return Err(Error::Finished("排错已结束".into())),
        "RecoveryRequired" => {
            return Err(Error::RecoveryRequired(
                session.record.recovery_detail.clone(),
            ))
        }
        _ => {
            return Err(Error::InvalidState(
                "当前阶段不可预览下一轮，请先完成反馈或恢复".into(),
            ))
        }
    }
    if !active_is_id(&session.id) {
        return Err(Error::InvalidState("排错会话未持有有效操作权".into()));
    }
    let round = group::compute_round(&session.record)?;
    Ok(RoundPreview {
        session_id: session.id.clone(),
        journal_digest: session.chain.last_hash.clone(),
        plan_digest: session.plan_digest.clone(),
        round,
    })
}

fn recovery_context_text(record: &JournalRecord) -> String {
    let mods_base = format!(
        "{}/{}",
        record
            .target
            .game_root
            .trim_end_matches(|c| c == '/' || c == '\\'),
        record.target.mods_rel
    );
    if let Some(op) = &record.pending_intent {
        return format!(
            "原路径={}/{}；现路径={}/{}；预期身份=卷{} 索引{} 大小{} SHA-256 {}",
            mods_base, op.from, mods_base, op.to, op.volume, op.index, op.size, op.sha256
        );
    }
    if let Some(orig) = record.pending_restore.last() {
        if let Some(file) = record.files.iter().find(|f| &f.original_name == orig) {
            return format!(
                "原路径={}/{}；现路径={}/{}；预期身份=卷{} 索引{} 大小{} SHA-256 {}",
                mods_base,
                file.original_name,
                mods_base,
                file.current_name,
                file.volume,
                file.index,
                file.size,
                file.sha256
            );
        }
    }
    String::new()
}

fn recovery_detail_with_log(chain: &JournalChain, record: &JournalRecord, text: &str) -> String {
    let context = recovery_context_text(record);
    let log_dir = chain.txn.path.display();
    if context.is_empty() {
        format!(
            "{text}；日志目录：{log_dir}。请按事务日志核对原路径、现路径与预期身份；手动核对文件后再重试恢复，禁止覆盖外来文件或删除日志。"
        )
    } else {
        format!(
            "{text}；{context}；日志目录：{log_dir}。请按上述路径与预期身份手动核对后再重试恢复，禁止覆盖外来文件或删除日志。"
        )
    }
}

fn persist_recovery_required(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    detail: &str,
) {
    if record.phase == "Finished" {
        return;
    }
    let mut next = record.clone();
    next.phase = "RecoveryRequired".into();
    next.status = "恢复失败或发现异常，已停止自动操作并保留事务及文件".into();
    next.recovery_detail = detail.to_string();
    let progress = Progress::default();
    if journal::write_new(chain, &mut next, &progress).is_ok() {
        *record = next;
    }
}

enum PathCheck {
    Missing,
    Match,
    Mismatch(String),
}

fn check_op_path(path: &Path, op: &JournalOp, what: &str) -> Result<PathCheck, Error> {
    match std_fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PathCheck::Missing),
        Err(e) => Err(Error::RecoveryRequired(format!(
            "无法检查{what} {}：{e}",
            path.display()
        ))),
        Ok(meta) => {
            if cloning::is_reparse(&meta)
                || meta.file_type().is_symlink()
                || !meta.is_file()
            {
                return Err(Error::RecoveryRequired(format!(
                    "{what} {} 不是普通文件或为链接/重解析点",
                    path.display()
                )));
            }
            let locked = fs::open_locked_file(path, what, true)
                .map_err(|e| Error::RecoveryRequired(format!("检查{what}失败：{e}")))?;
            let expected_id = DirId {
                volume: op.volume,
                index: op.index,
            };
            if locked.links != 1
                || locked.identity != expected_id
                || locked.size != op.size
                || locked.sha256 != op.sha256
            {
                Ok(PathCheck::Mismatch(format!(
                    "{what} {} 同名不同身份、大小或摘要",
                    path.display()
                )))
            } else {
                Ok(PathCheck::Match)
            }
        }
    }
}

fn resolve_pending_intent(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    progress: &Progress,
) -> Result<(), Error> {
    let Some(op) = record.pending_intent.clone() else {
        return Ok(());
    };
    let mods_path = verify_origin(record)
        .map_err(|e| Error::RecoveryRequired(format!("复核游戏目录失败：{e}")))?;
    let from_abs = mods_path.join(&op.from);
    let to_abs = mods_path.join(&op.to);
    let from_state = check_op_path(&from_abs, &op, "待改名原位置")?;
    let to_state = check_op_path(&to_abs, &op, "改名目标位置")?;
    let file_idx = record
        .files
        .iter()
        .position(|f| f.current_name == op.from)
        .ok_or_else(|| {
            Error::RecoveryRequired(format!(
                "事务意图引用的文件 {} 不在记录中",
                sanitize_short(&op.from, 80)
            ))
        })?;
    let mut next = record.clone();
    match (from_state, to_state) {
        (PathCheck::Missing, PathCheck::Missing) => {
            Err(Error::RecoveryRequired(format!(
                "文件 {} 在原位置与目标位置均不存在",
                sanitize_short(&op.from, 80)
            )))
        }
        (PathCheck::Mismatch(m), _) | (_, PathCheck::Mismatch(m)) => {
            Err(Error::RecoveryRequired(m))
        }
        (PathCheck::Match, PathCheck::Match) => Err(Error::RecoveryRequired(format!(
            "文件 {} 的原位置与目标位置同时存在，已停止并保留双方",
            sanitize_short(&op.from, 80)
        ))),
        (PathCheck::Match, PathCheck::Missing) => {
            // 改名尚未发生（或已回到原位置）；保留 current_name = from。
            next.files[file_idx].current_name = op.from.clone();
            if op.kind == "restore" && !next.pending_restore.contains(&op.to) {
                next.pending_restore.push(op.to.clone());
            }
            if op.kind == "disable" && next.pending_restore.contains(&op.from) {
                return Err(Error::RecoveryRequired(
                    "事务记录中禁用意图与已应用列表矛盾".into(),
                ));
            }
            next.pending_intent = None;
            next.phase = "Restoring".into();
            next.status = "已核对未完成的改名意图，正在恢复原始状态".into();
            journal::write_new(chain, &mut next, progress).map_err(|e| {
                Error::RecoveryRequired(format!("无法记录改名意图核对结果：{e}"))
            })?;
            *record = next;
            Ok(())
        }
        (PathCheck::Missing, PathCheck::Match) => {
            // 改名已发生；按合法意图记录其结果。
            next.files[file_idx].current_name = op.to.clone();
            if op.kind == "disable" {
                if !next.pending_restore.contains(&op.from) {
                    next.pending_restore.push(op.from.clone());
                }
            } else {
                next.pending_restore.retain(|f| f != &op.to);
            }
            next.pending_intent = None;
            next.phase = "Restoring".into();
            next.status = "已核对已完成的改名意图，正在恢复原始状态".into();
            journal::write_new(chain, &mut next, progress).map_err(|e| {
                Error::RecoveryRequired(format!("无法记录改名意图核对结果：{e}"))
            })?;
            *record = next;
            Ok(())
        }
    }
}

fn restore_original(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    progress: &Progress,
) -> Result<(), Error> {
    if record.pending_intent.is_some() {
        resolve_pending_intent(chain, record, progress)?;
    }
    if record.phase != "Restoring" {
        let mut next = record.clone();
        next.phase = "Restoring".into();
        next.status = "正在恢复原始状态".into();
        journal::write_new(chain, &mut next, progress).map_err(|e| {
            Error::RecoveryRequired(format!("无法进入恢复阶段：{e}"))
        })?;
        *record = next;
    }
    while let Some(orig) = record.pending_restore.last().cloned() {
        if progress.cancelled() {
            return Err(Error::Cancelled);
        }
        let file_idx = record
            .files
            .iter()
            .position(|f| f.original_name == orig)
            .ok_or_else(|| {
                Error::RecoveryRequired(format!(
                    "待恢复文件 {} 不在事务记录中",
                    sanitize_short(&orig, 80)
                ))
            })?;
        let file = record.files[file_idx].clone();
        if !file.original_enabled || !file.modifiable {
            return Err(Error::RecoveryRequired(format!(
                "文件 {} 不应被改名",
                sanitize_short(&orig, 80)
            )));
        }
        if file.current_name != file.disabled_name() {
            return Err(Error::RecoveryRequired(format!(
                "文件 {} 当前记录名称异常（{}）",
                sanitize_short(&orig, 80),
                sanitize_short(&file.current_name, 80)
            )));
        }
        let mods_path = verify_names_set(record, false)
            .map_err(|e| Error::RecoveryRequired(format!("恢复前复核文件集合失败：{e}")))?;
        let from_abs = mods_path.join(&file.current_name);
        let to_abs = mods_path.join(&file.original_name);
        fs::ensure_target_absent(&to_abs, "原始位置")
            .map_err(|e| Error::RecoveryRequired(format!("无法恢复 {}：{e}", sanitize_short(&orig, 80))))?;
        fs::verify_file_identity(&from_abs, &file, Some(progress)).map_err(|e| match e {
            Error::Cancelled => Error::Cancelled,
            other => Error::RecoveryRequired(format!(
                "恢复前校验 {} 失败：{other}",
                sanitize_short(&orig, 80)
            )),
        })?;
        let op = JournalOp {
            from: file.current_name.clone(),
            to: file.original_name.clone(),
            volume: file.volume,
            index: file.index,
            size: file.size,
            sha256: file.sha256.clone(),
            kind: "restore".into(),
        };
        let mut next = record.clone();
        next.phase = "Restoring".into();
        next.pending_intent = Some(op);
        next.status = "正在恢复原始状态".into();
        journal::write_new(chain, &mut next, progress).map_err(|e| {
            Error::RecoveryRequired(format!("写入恢复意图失败：{e}"))
        })?;
        *record = next;
        crash_point("after_restore_intent_persist");
        if let Err(e) = fs::rename_verified(
            &from_abs,
            &to_abs,
            file.volume,
            file.index,
            file.size,
            &file.sha256,
            "恢复 Mod 文件",
            Some(progress),
        ) {
            return Err(match e {
                Error::Cancelled => Error::Cancelled,
                other => Error::RecoveryRequired(format!(
                    "恢复文件 {} 失败：{other}",
                    sanitize_short(&orig, 80)
                )),
            });
        }
        crash_point("after_restore_rename_before_applied");
        let mut next = record.clone();
        next.pending_intent = None;
        if let Some(slot) = next
            .files
            .iter_mut()
            .find(|f| f.original_name == file.original_name)
        {
            slot.current_name = file.original_name.clone();
        }
        if next.pending_restore.last().map(String::as_str) != Some(orig.as_str()) {
            return Err(Error::RecoveryRequired(
                "恢复顺序记录不一致，已停止".into(),
            ));
        }
        next.pending_restore.pop();
        next.status = "正在恢复原始状态".into();
        journal::write_new(chain, &mut next, progress).map_err(|e| {
            Error::RecoveryRequired(format!("写入恢复结果失败：{e}"))
        })?;
        *record = next;
        crash_point("after_restore_applied_journal");
    }
    verify_state(record, true, progress).map_err(|e| match e {
        Error::Cancelled => Error::Cancelled,
        other => Error::RecoveryRequired(format!("恢复后复核原始状态失败：{other}")),
    })
}

pub(crate) fn apply_round(
    session: &mut Session,
    round: RoundPreview,
    progress: &Progress,
) -> Result<View, Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    if session.record.phase == "Finished" {
        return Err(Error::Finished("排错已结束".into()));
    }
    if session.record.phase != "Ready" {
        return Err(Error::InvalidState(
            "仅 Ready 阶段可以应用下一轮".into(),
        ));
    }
    if !active_is_id(&session.id) {
        return Err(Error::InvalidState("排错会话未持有有效操作权".into()));
    }
    if round.session_id != session.id
        || round.plan_digest != session.plan_digest
        || round.journal_digest != session.chain.last_hash
    {
        return Err(Error::PlanStale("轮次确认已过期或被重放".into()));
    }
    let expected = group::compute_round(&session.record)?;
    if expected != round.round {
        return Err(Error::PlanStale("轮次内容与当前计划不一致".into()));
    }
    if round.round.disable.is_empty() {
        return Err(Error::InvalidState("本轮禁用集合为空".into()));
    }
    verify_state(&session.record, true, progress)?;
    verify_context(&session.record, progress)?;

    let mut file_indices: Vec<usize> = Vec::new();
    for name in &round.round.disable {
        let Some(idx) = session
            .record
            .files
            .iter()
            .position(|f| &f.original_name == name)
        else {
            return Err(Error::PlanStale("轮次引用的文件不在事务中".into()));
        };
        let file = &session.record.files[idx];
        if !file.original_enabled || !file.modifiable {
            return Err(Error::InvalidState("轮次包含不可改名的文件".into()));
        }
        if file.current_name != file.original_name {
            return Err(Error::PlanStale("文件当前不在原始名称".into()));
        }
        file_indices.push(idx);
    }

    let mut applied_any = false;
    for (pos, &file_idx) in file_indices.iter().enumerate() {
        if progress.cancelled() {
            if applied_any {
                session.mark_recovery(
                    "已取消：本轮已有文件被临时禁用，需要恢复原始状态".into(),
                );
                return Err(Error::Cancelled);
            }
            return Err(Error::Cancelled);
        }
        if applied_any {
            if let Err(e) = verify_names_set(&session.record, false) {
                let detail = format!("应用下一项前复核文件集合失败：{e}");
                session.mark_recovery(detail.clone());
                return Err(Error::RecoveryRequired(detail));
            }
            if let Err(e) = verify_origin(&session.record) {
                let detail = format!("应用下一项前复核目录失败：{e}");
                session.mark_recovery(detail.clone());
                return Err(Error::RecoveryRequired(detail));
            }
        }
        let file = session.record.files[file_idx].clone();
        let op = JournalOp {
            from: file.original_name.clone(),
            to: file.disabled_name(),
            volume: file.volume,
            index: file.index,
            size: file.size,
            sha256: file.sha256.clone(),
            kind: "disable".into(),
        };
        let mut intent_record = session.record.clone();
        intent_record.phase = "Applying".into();
        intent_record.current_round = Some(round.round.clone());
        intent_record.pending_intent = Some(op.clone());
        intent_record.status = format!(
            "正在应用本轮（{} / {}）",
            pos + 1,
            file_indices.len()
        );
        // 第一项意图持久化失败且未发布日志时保持 Ready 不变。
        if let Err(e) = journal::write_new(&mut session.chain, &mut intent_record, progress) {
            match e {
                Error::RecoveryRequired(detail) => {
                    session.mark_recovery(format!("应用意图日志发布后校验失败：{detail}"));
                    return Err(Error::RecoveryRequired(detail));
                }
                Error::Cancelled => {
                    if applied_any {
                        session.mark_recovery(
                            "写入应用意图时被取消，需要恢复原始状态".into(),
                        );
                        return Err(Error::Cancelled);
                    }
                    return Err(Error::Cancelled);
                }
                other => return Err(other),
            }
        }
        session.record = intent_record;
        crash_point("after_intent_persist");
        if progress.cancelled() {
            session.mark_recovery(
                "应用意图已记录后取消，需要恢复原始状态".into(),
            );
            return Err(Error::Cancelled);
        }
        let mods_path_now = match verify_origin(&session.record) {
            Ok(p) => p,
            Err(e) => {
                let detail = format!("改名意图记录后复核目录失败：{e}");
                session.mark_recovery(detail.clone());
                return Err(Error::RecoveryRequired(detail));
            }
        };
        let from_abs = mods_path_now.join(&file.original_name);
        let to_abs = mods_path_now.join(file.disabled_name());
        if let Err(e) = fs::rename_verified(
            &from_abs,
            &to_abs,
            file.volume,
            file.index,
            file.size,
            &file.sha256,
            "Mod 文件",
            Some(progress),
        ) {
            let detail = format!(
                "临时禁用 {} 失败：{e}",
                sanitize_short(&file.original_name, 80)
            );
            session.mark_recovery(detail.clone());
            return Err(match e {
                Error::Cancelled => Error::Cancelled,
                _ => Error::RecoveryRequired(detail),
            });
        }
        crash_point("after_rename_before_applied");
        let mut applied = session.record.clone();
        applied.pending_intent = None;
        if let Some(slot) = applied.files.get_mut(file_idx) {
            slot.current_name = file.disabled_name();
        }
        if !applied.pending_restore.contains(&file.original_name) {
            applied.pending_restore.push(file.original_name.clone());
        }
        if let Err(e) = journal::write_new(&mut session.chain, &mut applied, progress) {
            let detail = format!("文件改名已生效但应用记录写入失败：{e}");
            session.mark_recovery(detail.clone());
            return Err(Error::RecoveryRequired(detail));
        }
        session.record = applied;
        crash_point("after_applied_journal");
        applied_any = true;
        if test_take_cancel_after_first_applied() {
            progress
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    if let Err(e) = verify_state(&session.record, false, progress) {
        let detail = format!("应用本轮后复核文件状态失败：{e}");
        session.mark_recovery(detail.clone());
        return Err(Error::RecoveryRequired(detail));
    }
    let mut awaiting = session.record.clone();
    awaiting.phase = "AwaitingFeedback".into();
    awaiting.pending_intent = None;
    awaiting.status = "本轮已临时禁用文件，等待外部游戏测试反馈".into();
    if let Err(e) = journal::write_new(&mut session.chain, &mut awaiting, progress) {
        let detail = format!("进入等待反馈阶段失败：{e}");
        session.mark_recovery(detail.clone());
        return Err(Error::RecoveryRequired(detail));
    }
    session.record = awaiting;
    Ok(session.view())
}

pub(crate) fn feedback(
    session: &mut Session,
    round_id: u64,
    answer: Feedback,
) -> Result<View, Error> {
    if session.record.phase == "Finished" {
        return Err(Error::Finished("排错已结束".into()));
    }
    if session.record.phase != "AwaitingFeedback" {
        return Err(Error::InvalidState("当前不在等待反馈阶段".into()));
    }
    if !active_is_id(&session.id) {
        return Err(Error::InvalidState("排错会话未持有有效操作权".into()));
    }
    let Some(current_round) = session.record.current_round.clone() else {
        return Err(Error::InvalidState("当前缺少待反馈轮次".into()));
    };
    if current_round.round_id != round_id {
        return Err(Error::PlanStale("反馈绑定的轮次已过期".into()));
    }
    if session.record.pending_feedback.is_some() {
        return Err(Error::RecoveryRequired(
            "存在未处理完的反馈记录，请先恢复或结束".into(),
        ));
    }
    let progress = Progress::default();
    if let Err(e) = verify_state(&session.record, false, &progress) {
        let detail = format!("反馈前复核文件状态失败：{e}");
        session.mark_recovery(detail.clone());
        return Err(Error::RecoveryRequired(detail));
    }
    let answer_str = answer.as_str();
    let mut with_feedback = session.record.clone();
    with_feedback.pending_feedback = Some(JournalPendingFeedback {
        round_id,
        answer: answer_str.to_string(),
    });
    with_feedback.status = "反馈已记录，准备恢复原始状态".into();
    if let Err(e) = journal::write_new(&mut session.chain, &mut with_feedback, &progress) {
        match e {
            Error::RecoveryRequired(detail) => {
                session.mark_recovery(format!("反馈日志发布后校验失败：{detail}"));
                return Err(Error::RecoveryRequired(detail));
            }
            other => return Err(other),
        }
    }
    session.record = with_feedback;
    crash_point("after_feedback_persist");
    let mut restoring = session.record.clone();
    restoring.phase = "Restoring".into();
    restoring.status = "正在恢复原始状态".into();
    if let Err(e) = journal::write_new(&mut session.chain, &mut restoring, &progress) {
        let detail = format!("反馈已落盘但无法进入恢复阶段：{e}");
        session.mark_recovery(detail.clone());
        return Err(Error::RecoveryRequired(detail));
    }
    session.record = restoring;
    if let Err(e) = restore_original(&mut session.chain, &mut session.record, &progress) {
        let detail = match e {
            Error::RecoveryRequired(d) => {
                recovery_detail_with_log(&session.chain, &session.record, &d)
            }
            other => recovery_detail_with_log(
                &session.chain,
                &session.record,
                &other.to_string(),
            ),
        };
        session.mark_recovery(detail.clone());
        return Err(Error::RecoveryRequired(detail));
    }
    let mut next = session.record.clone();
    let outcome = match group::commit_feedback(&mut next, round_id, answer_str) {
        Ok(v) => v,
        Err(e) => {
            let detail = format!("恢复原始状态后提交推理结果失败：{e}");
            session.mark_recovery(detail.clone());
            return Err(Error::RecoveryRequired(detail));
        }
    };
    next.current_round = None;
    next.pending_feedback = None;
    next.pending_intent = None;
    next.pending_restore.clear();
    next.history.push(outcome.history_line.clone());
    next.recovery_detail.clear();
    next.phase = if outcome.terminal {
        "Finished".into()
    } else {
        "Ready".into()
    };
    next.status = if outcome.terminal {
        "排错已完成，原始状态已核验；结果仅为可疑组合与依据，不代表唯一根因".into()
    } else {
        "已恢复原始状态并记录反馈，可查看下一轮或结束".into()
    };
    if let Err(e) = journal::write_new(&mut session.chain, &mut next, &progress) {
        let detail = format!("恢复与复核已完成但提交结果失败：{e}");
        session.mark_recovery(detail.clone());
        return Err(Error::RecoveryRequired(detail));
    }
    session.record = next;
    if outcome.terminal {
        release_active(&session.id);
    }
    Ok(session.view())
}

pub(crate) fn finish(session: &mut Session) -> Result<View, Error> {
    match session.record.phase.as_str() {
        "Finished" => {
            release_active(&session.id);
            return Ok(session.view());
        }
        "Ready" => {
            let progress = Progress::default();
            if let Err(e) = verify_state(&session.record, true, &progress) {
                let detail = recovery_detail_with_log(
                    &session.chain,
                    &session.record,
                    &format!("结束前复核原始状态失败：{e}"),
                );
                session.mark_recovery(detail.clone());
                return Err(Error::RecoveryRequired(detail));
            }
            let mut next = session.record.clone();
            next.phase = "Finished".into();
            next.current_round = None;
            next.pending_intent = None;
            next.pending_feedback = None;
            next.pending_restore.clear();
            next.recovery_detail.clear();
            next.history
                .push("用户结束排错；已核验全部原始文件状态".into());
            next.status = "排错已结束，已核验原始状态".into();
            if let Err(e) = journal::write_new(&mut session.chain, &mut next, &progress) {
                match e {
                    Error::RecoveryRequired(detail) => {
                        session.mark_recovery(format!("结束日志发布后校验失败：{detail}"));
                        return Err(Error::RecoveryRequired(detail));
                    }
                    other => return Err(other),
                }
            }
            session.record = next;
            release_active(&session.id);
            Ok(session.view())
        }
        "AwaitingFeedback" => {
            let progress = Progress::default();
            let mut restoring = session.record.clone();
            restoring.phase = "Restoring".into();
            restoring.pending_feedback = None;
            restoring.pending_intent = None;
            restoring.status = "用户结束排错，正在恢复原始状态".into();
            if let Err(e) = journal::write_new(&mut session.chain, &mut restoring, &progress) {
                match e {
                    Error::RecoveryRequired(detail) => {
                        session.mark_recovery(format!("结束恢复日志发布后校验失败：{detail}"));
                        return Err(Error::RecoveryRequired(detail));
                    }
                    other => return Err(other),
                }
            }
            session.record = restoring;
            if let Err(e) = restore_original(&mut session.chain, &mut session.record, &progress) {
                let detail = match e {
                    Error::RecoveryRequired(d) => {
                        recovery_detail_with_log(&session.chain, &session.record, &d)
                    }
                    other => recovery_detail_with_log(
                        &session.chain,
                        &session.record,
                        &other.to_string(),
                    ),
                };
                session.mark_recovery(detail.clone());
                return Err(Error::RecoveryRequired(detail));
            }
            let mut next = session.record.clone();
            next.phase = "Finished".into();
            next.current_round = None;
            next.pending_feedback = None;
            next.pending_intent = None;
            next.pending_restore.clear();
            next.recovery_detail.clear();
            next.history
                .push("用户结束排错；已恢复并核验全部原始文件状态".into());
            next.status = "排错已结束，已恢复并核验原始状态".into();
            if let Err(e) = journal::write_new(&mut session.chain, &mut next, &progress) {
                let detail = format!("已恢复原始状态但结束记录失败：{e}");
                session.mark_recovery(detail.clone());
                return Err(Error::RecoveryRequired(detail));
            }
            session.record = next;
            release_active(&session.id);
            Ok(session.view())
        }
        _ => {
            // RecoveryRequired / Applying / Restoring：以磁盘日志为准恢复后结束。
            let loaded = match journal::load_txn(&session.base, &session.id) {
                Ok(v) => v,
                Err(e) => {
                    let detail = recovery_detail_with_log(
                        &session.chain,
                        &session.record,
                        &format!("读取事务日志失败：{e}"),
                    );
                    session.record.phase = "RecoveryRequired".into();
                    session.record.status = "需要人工恢复".into();
                    session.record.recovery_detail = detail.clone();
                    return Err(Error::RecoveryRequired(detail));
                }
            };
            session.record = loaded.record;
            session.chain = JournalChain {
                txn: loaded.txn,
                last_seq: loaded.last_seq,
                last_hash: loaded.last_hash,
            };
            if session.record.phase == "Finished" {
                release_active(&session.id);
                return Ok(session.view());
            }
            match recover_record_to_finished(&mut session.chain, &mut session.record) {
                Ok(()) => {
                    release_active(&session.id);
                    Ok(session.view())
                }
                Err(Error::RecoveryRequired(detail)) => {
                    if session.record.phase != "RecoveryRequired" {
                        session.record.phase = "RecoveryRequired".into();
                        session.record.status = "需要人工恢复".into();
                        session.record.recovery_detail = detail.clone();
                    }
                    Err(Error::RecoveryRequired(detail))
                }
                Err(other) => Err(other),
            }
        }
    }
}

fn recover_record_to_finished(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
) -> Result<(), Error> {
    let progress = Progress::default();
    if record.phase == "Finished" {
        return Ok(());
    }
    if record.phase == "Ready" {
        if let Err(e) = verify_state(record, true, &progress) {
            let detail = recovery_detail_with_log(
                chain,
                record,
                &format!("恢复前校验原始状态失败：{e}"),
            );
            persist_recovery_required(chain, record, &detail);
            return Err(Error::RecoveryRequired(detail));
        }
        let mut next = record.clone();
        next.phase = "Finished".into();
        next.current_round = None;
        next.pending_intent = None;
        next.pending_feedback = None;
        next.pending_restore.clear();
        next.recovery_detail.clear();
        next.history
            .push("重启恢复：未修改任何文件，原始状态已核验".into());
        next.status = "重启恢复完成：已核验原始状态，不继续未完成轮次".into();
        if let Err(e) = journal::write_new(chain, &mut next, &progress) {
            let detail = recovery_detail_with_log(
                chain,
                record,
                &format!("无法记录恢复完成：{e}"),
            );
            return Err(Error::RecoveryRequired(detail));
        }
        *record = next;
        return Ok(());
    }
    if record.phase != "Restoring" {
        let mut next = record.clone();
        next.phase = "Restoring".into();
        next.status = "正在恢复原始状态（重启恢复）".into();
        next.recovery_detail.clear();
        if let Err(e) = journal::write_new(chain, &mut next, &progress) {
            let detail = recovery_detail_with_log(
                chain,
                record,
                &format!("无法进入恢复阶段：{e}"),
            );
            persist_recovery_required(chain, record, &detail);
            return Err(Error::RecoveryRequired(detail));
        }
        *record = next;
    }
    match restore_original(chain, record, &progress) {
        Ok(()) => {
            let mut next = record.clone();
            next.phase = "Finished".into();
            next.current_round = None;
            next.pending_intent = None;
            next.pending_feedback = None;
            next.pending_restore.clear();
            next.recovery_detail.clear();
            next.history.push(format!(
                "重启恢复：已恢复并核验 {} 个原始文件，不继续未完成轮次",
                next.files.len()
            ));
            next.status = "重启恢复完成：已恢复并核验原始状态，不继续未完成轮次".into();
            if let Err(e) = journal::write_new(chain, &mut next, &progress) {
                let detail = recovery_detail_with_log(
                    chain,
                    record,
                    &format!("已恢复原始文件但无法记录恢复完成：{e}"),
                );
                return Err(Error::RecoveryRequired(detail));
            }
            *record = next;
            Ok(())
        }
        Err(Error::RecoveryRequired(d)) => {
            let detail = recovery_detail_with_log(chain, record, &d);
            persist_recovery_required(chain, record, &detail);
            Err(Error::RecoveryRequired(detail))
        }
        Err(other) => {
            let detail = recovery_detail_with_log(chain, record, &other.to_string());
            persist_recovery_required(chain, record, &detail);
            Err(Error::RecoveryRequired(detail))
        }
    }
}

pub(crate) fn discover() -> Result<Vec<RecoveryInfo>, Error> {
    let Some(base) = fs::open_journal_base_readonly()? else {
        return Ok(Vec::new());
    };
    let ids = journal::list_txn_ids(&base)?;
    let mut out = Vec::new();
    for id in ids {
        let Some(loaded) = journal::load_txn_optional(&base, &id)? else {
            continue;
        };
        if loaded.record.phase == "Finished" {
            continue;
        }
        let mut view = base_view(&loaded.record);
        view.phase = Phase::RecoveryRequired;
        view.can_execute = false;
        view.status = "发现未完成的 G12 事务；重启后不继续测试轮次，只提供恢复原始状态".into();
        match verify_origin(&loaded.record) {
            Ok(_) => {
                view.warnings.push(
                    "发现未完成的 G12 事务；重启后不会继续测试轮次，只提供恢复原始状态。"
                        .into(),
                );
            }
            Err(e) => {
                let detail = format!(
                    "恢复前目录/路径校验失败：{e}；日志目录：{}；请核对原始位置与身份，禁止覆盖外来文件",
                    loaded.txn.path.display()
                );
                view.phase = Phase::RecoveryRequired;
                view.status = "恢复前校验失败，已停止自动操作".into();
                view.recovery_detail = detail.clone();
                if !view.warnings.contains(&detail) {
                    view.warnings.push(detail);
                }
            }
        }
        out.push(RecoveryInfo {
            id: RecoveryId {
                id,
                digest: loaded.last_hash.clone(),
            },
            view,
        });
    }
    Ok(out)
}

pub(crate) fn recover(id: &RecoveryId) -> Result<View, Error> {
    if !active_is_none() {
        return Err(Error::Busy("有进行中的 G12 排错会话".into()));
    }
    let Some(base) = fs::open_journal_base_readonly()? else {
        return Err(Error::PlanStale("没有可恢复的 G12 事务目录".into()));
    };
    if !journal::is_valid_id(&id.id) {
        return Err(Error::UnsafePath("恢复记录 ID 无效".into()));
    }
    let loaded = journal::load_txn(&base, &id.id)?;
    if !loaded.record_hashes.contains(&id.digest) {
        return Err(Error::PlanStale("恢复记录不属于该已验证事务".into()));
    }
    let mut chain = JournalChain {
        txn: loaded.txn,
        last_seq: loaded.last_seq,
        last_hash: loaded.last_hash,
    };
    let mut record = loaded.record;
    if record.phase != "Finished" {
        recover_record_to_finished(&mut chain, &mut record)?;
    }
    let mut view = base_view(&record);
    view.can_execute = false;
    Ok(view)
}
