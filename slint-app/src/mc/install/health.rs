//! G11：实例健康检查、计划快照与定向修复核心。
//!
//! 扫描阶段严格只读、离线，不执行 Java，不写任何文件；修复阶段只补全用户明确
//! 选择的、具有可靠声明与摘要的缺失游戏文件，先写入同一游戏根下的独立暂存目录，
//! 校验通过后再以不覆盖语义逐项发布。

use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::cloning::{self, DirErr, FileId, FileSnap};
use crate::net::Progress;

mod config;
mod files;
mod java;
mod mods;
mod repair;
#[cfg(test)]
mod tests;

pub(crate) use config::read_instance_override;
pub(crate) use files::bisect_loader_evidence;
pub(crate) use mods::{bisect_eval_range, bisect_metadata_file};
pub(crate) use repair::rename_handle_noreplace;

/// G12 只读适配：逐文件声明、依赖与不确定原因，不经过健康报告文案或展示元数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BisectProvideDecl {
    pub(crate) id: String,
    pub(crate) version: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BisectCmpOp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BisectRange {
    Any,
    Preds(Vec<(BisectCmpOp, Vec<u64>)>),
    Maven {
        low: Option<(Vec<u64>, bool)>,
        high: Option<(Vec<u64>, bool)>,
    },
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BisectDepDecl {
    pub(crate) id: String,
    pub(crate) range: BisectRange,
    pub(crate) conditional: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BisectModDecl {
    pub(crate) id: String,
    pub(crate) version: Option<String>,
    pub(crate) provides: Vec<BisectProvideDecl>,
    pub(crate) depends: Vec<BisectDepDecl>,
    pub(crate) nested: bool,
    pub(crate) uncertain: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BisectFileMeta {
    pub(crate) decls: Vec<BisectModDecl>,
    pub(crate) cross_format_issue: Option<String>,
    /// 实际选用的元数据来源格式（例如 Fabric / Forge / mcmod.info）。
    pub(crate) formats: Vec<String>,
    /// 仅由旧版 mcmod.info 提供元数据：依赖声明不完整，G12 拒绝执行。
    pub(crate) legacy_mcmod: bool,
}

/// 实际启动会使用的有效窗口配置（全局配置严格读取 + 实例覆盖合并）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BisectWindow {
    pub(crate) window_mode: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BisectVerdict {
    Match,
    Mismatch,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BisectLoaderEvidence {
    pub(crate) mc: Option<String>,
    pub(crate) loader: Option<String>,
    pub(crate) loader_version: Option<String>,
    pub(crate) reliable: bool,
    pub(crate) issues: Vec<String>,
}

/// G12 环境配置快照：严格读取全局配置与实例覆盖，合并得到实际窗口配置，
/// 并返回组合快照摘要（均缺失时为 (false, "")）。任何不安全/损坏/未知窗口模式
/// 都返回 Err，由 G12 拒绝执行。
pub(crate) fn bisect_environment_snapshot(
    game_root: &Path,
    version: &str,
) -> Result<(bool, String, BisectWindow), String> {
    config::read_bisect_environment_snapshot(game_root, version)
}
// ---------------------------------------------------------------------------
// 冻结接口模型
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct HealthTarget {
    pub(crate) game_root: PathBuf,
    pub(crate) version: String,
    pub(crate) isolated: bool,
    pub(crate) java_path: String,
    pub(crate) window_mode: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct RepairOptions {
    pub(crate) mirror: String,
    pub(crate) custom_mirror: String,
    pub(crate) download_engine: String,
    pub(crate) download_threads: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[allow(dead_code)]
pub(crate) enum HealthGroup {
    Java,
    GameFiles,
    DuplicateMods,
    Dependencies,
    Conflicts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[allow(dead_code)]
pub(crate) enum HealthLevel {
    Error,
    Warning,
    Unknown,
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum HealthKind {
    JavaMissing,
    JavaMismatch,
    JavaUnknown,
    VersionMetadata,
    LoaderConflict,
    FileMissing,
    FileDamaged,
    FileUnknown,
    DuplicateModId,
    MissingDependency,
    IncompatibleDependency,
    DeclaredConflict,
    MetadataUnknown,
    UnsafePath,
    ScanIncomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum HealthAction {
    None,
    DownloadMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct HealthIssue {
    pub(crate) key: String,
    pub(crate) group: HealthGroup,
    pub(crate) level: HealthLevel,
    pub(crate) kind: HealthKind,
    pub(crate) title: String,
    pub(crate) files: Vec<String>,
    pub(crate) evidence: String,
    pub(crate) advice: String,
    pub(crate) action: HealthAction,
    pub(crate) bytes: Option<u64>,
    pub(crate) shared: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct HealthSummary {
    pub(crate) mc: Option<String>,
    pub(crate) loader: Option<String>,
    pub(crate) loader_version: Option<String>,
    pub(crate) java_required: Option<u32>,
    pub(crate) java_requirement_explicit: bool,
    pub(crate) files_checked: u64,
    pub(crate) mods_checked: u64,
    pub(crate) mods_unknown: u64,
    pub(crate) incomplete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct HealthReport {
    pub(crate) summary: HealthSummary,
    pub(crate) issues: Vec<HealthIssue>,
}

/// 本次检查冻结的只读计划；不实现 Clone / Serialize / Deserialize。
pub(crate) struct HealthPlan {
    target: HealthTarget,
    report: HealthReport,
    snap: PlanSnapshot,
}

impl HealthPlan {
    pub(crate) fn target(&self) -> &HealthTarget {
        &self.target
    }

    pub(crate) fn report(&self) -> &HealthReport {
        &self.report
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct RepairPreview {
    pub(crate) keys: Vec<String>,
    pub(crate) files: Vec<String>,
    pub(crate) total_bytes: u64,
    pub(crate) shared_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct RepairOutcome {
    pub(crate) repaired: Vec<String>,
    pub(crate) failed: Vec<(String, String)>,
    pub(crate) skipped: Vec<String>,
    pub(crate) cancelled: bool,
    pub(crate) residual: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HealthError {
    InvalidTarget(String),
    InvalidSelection(String),
    Changed(String),
    #[allow(dead_code)]
    Busy(String),
    Unsafe(String),
    Cancelled,
    Failed(String),
}

#[allow(dead_code)]
pub(crate) fn scan(target: HealthTarget, prog: &Progress) -> Result<HealthPlan, HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    files::run_scan(target, prog)
}

#[allow(dead_code)]
pub(crate) fn preview_repair(
    plan: &HealthPlan,
    selected: &[String],
) -> Result<RepairPreview, HealthError> {
    repair::preview_repair_impl(plan, selected)
}

#[allow(dead_code)]
pub(crate) async fn repair_selected(
    plan: HealthPlan,
    selected: Vec<String>,
    options: RepairOptions,
    prog: &Progress,
) -> Result<RepairOutcome, HealthError> {
    repair::repair_selected(plan, selected, options, prog).await
}

// ---------------------------------------------------------------------------
// 内部快照与扫描状态
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PathSnap {
    Missing,
    Present(FileSnap),
    Unsafe,
}

#[derive(Clone, Debug)]
pub(super) struct LayerPlanSnap {
    pub(super) name: String,
    pub(super) rel: String,
    pub(super) state: PathSnap,
}

#[derive(Clone, Debug)]
pub(super) struct PlanFileSnap {
    pub(super) rel: String,
    pub(super) state: PathSnap,
}

#[derive(Clone, Debug)]
pub(super) struct ModFileSnap {
    pub(super) name: String,
    pub(super) snap: FileSnap,
}

#[derive(Clone, Debug)]
pub(super) struct ModsPlanSnap {
    pub(super) dir_rel: String,
    pub(super) dir_id: Option<(u64, u64)>,
    pub(super) dir_canonical: Option<PathBuf>,
    pub(super) unsafe_state: bool,
    pub(super) files: Vec<ModFileSnap>,
}

#[derive(Clone, Debug)]
pub(super) struct ParentDirSnap {
    pub(super) prefix: String,
    pub(super) id: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
pub(super) struct RepairTarget {
    pub(super) key: String,
    pub(super) rel: String,
    pub(super) bytes: u64,
    pub(super) sha1: String,
    pub(super) official_url: String,
    pub(super) shared: bool,
    pub(super) parents: Vec<ParentDirSnap>,
}

#[derive(Clone, Debug)]
pub(super) struct PlanSnapshot {
    pub(super) root_path: PathBuf,
    pub(super) root_canonical: PathBuf,
    pub(super) root_id: (u64, u64),
    pub(super) versions_canonical: PathBuf,
    pub(super) versions_id: (u64, u64),
    pub(super) instance_canonical: PathBuf,
    pub(super) instance_id: (u64, u64),
    pub(super) game_canonical: PathBuf,
    pub(super) game_id: (u64, u64),
    pub(super) layers: Vec<LayerPlanSnap>,
    pub(super) manifest: PlanFileSnap,
    pub(super) instance_config: PlanFileSnap,
    pub(super) asset_index: PlanFileSnap,
    pub(super) mods: ModsPlanSnap,
    pub(super) targets: Vec<RepairTarget>,
}

pub(super) struct ScanState {
    pub(super) target: HealthTarget,
    pub(super) issues: Vec<HealthIssue>,
    pub(super) targets: Vec<RepairTarget>,
    pub(super) summary: HealthSummary,
    pub(super) root_path: PathBuf,
    pub(super) root_canonical: PathBuf,
    pub(super) root_id: (u64, u64),
    pub(super) versions_canonical: PathBuf,
    pub(super) versions_id: (u64, u64),
    pub(super) instance_canonical: PathBuf,
    pub(super) instance_id: (u64, u64),
    pub(super) game_canonical: PathBuf,
    pub(super) game_id: (u64, u64),
    pub(super) isolated: bool,
    pub(super) layers: Vec<LayerPlanSnap>,
    pub(super) manifest: PlanFileSnap,
    pub(super) instance_config: PlanFileSnap,
    pub(super) asset_index: PlanFileSnap,
    pub(super) mods_snap: ModsPlanSnap,
    pub(super) repair_rel_keys: BTreeMap<String, String>,
    pub(super) loader_reliable: bool,
}

impl ScanState {
    pub(super) fn push_issue(&mut self, mut issue: HealthIssue) -> String {
        let base = issue.key.clone();
        let mut key = base.clone();
        let mut n = 1usize;
        while self.issues.iter().any(|i| i.key == key) {
            n += 1;
            key = format!("{base}#{n}");
        }
        issue.key = key.clone();
        self.issues.push(issue);
        key
    }

    pub(super) fn note_incomplete(&mut self) {
        self.summary.incomplete = true;
    }
}

// ---------------------------------------------------------------------------
// 通用安全与文本辅助
// ---------------------------------------------------------------------------

pub(super) const MAX_VERSION_DEPTH: usize = 128;
pub(super) const LAUNCH_JAR_DEPTH: usize = 8;

pub(super) fn sanitize_text(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            // 中文文本里常见的颜色码，成对丢弃
            let _ = chars.next();
            continue;
        }
        if ch.is_control() || ch == '\u{7f}' || ch == '\u{feff}' {
            pending_space = true;
            continue;
        }
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    let trimmed = out.trim().to_string();
    if trimmed.chars().count() > max_chars {
        let mut cut: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        cut
    } else {
        trimmed
    }
}

pub(super) fn token12(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let bytes: [u8; 32] = h.finalize().into();
    let mut out = String::new();
    for b in &bytes[..6] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(super) fn sha1_hex(bytes: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

pub(super) fn normalize_sha1(value: &str) -> Option<String> {
    let v = value.trim();
    if v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(v.to_ascii_lowercase())
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub(super) enum HashDecl {
    Absent,
    Valid(String),
    Invalid,
}

pub(super) fn parse_hash_decl(value: Option<&str>) -> HashDecl {
    match value {
        None => HashDecl::Absent,
        Some(v) if v.trim().is_empty() => HashDecl::Absent,
        Some(v) => match normalize_sha1(v) {
            Some(h) => HashDecl::Valid(h),
            None => HashDecl::Invalid,
        },
    }
}

/// 校验游戏根内相对路径：只允许普通正斜杠片段，拒绝绝对路径、盘符、ADS、`..`、
/// 保留设备名、空片段和反斜杠。
pub(super) fn validate_rel_path(rel: &str) -> Result<String, String> {
    if rel.is_empty() {
        return Err("路径为空".into());
    }
    if rel.contains('\\') {
        return Err("路径含反斜杠".into());
    }
    if rel.starts_with('/') {
        return Err("不允许绝对路径".into());
    }
    let mut out = Vec::new();
    for seg in rel.split('/') {
        crate::mc::modpack::missing::validate_segment(seg)?;
        out.push(seg);
    }
    Ok(out.join("/"))
}

// Never open a manually configured network/device path or follow an ancestor link.
pub(super) fn local_dir_pins(path: &Path) -> Option<Vec<fs::File>> {
    use std::path::Component;
    if !path.is_absolute() { return None; }
    let mut cursor = PathBuf::new();
    let mut pins = Vec::new();
    for component in path.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(p) => {
                if !matches!(p.kind(), std::path::Prefix::Disk(_)) { return None; }
                cursor.push(p.as_os_str());
            }
            Component::RootDir => {
                cursor.push(component.as_os_str());
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
                    const DRIVE_REMOVABLE: u32 = 2;
                    const DRIVE_FIXED: u32 = 3;
                    let wide: Vec<u16> = cursor.as_os_str().encode_wide().chain(Some(0)).collect();
                    let drive = unsafe { GetDriveTypeW(wide.as_ptr()) };
                    if drive != DRIVE_FIXED && drive != DRIVE_REMOVABLE { return None; }
                }
                pins.push(cloning::open_plain_dir_locked(&cursor, "local path root").ok()?.0);
            }
            Component::Normal(seg) => {
                if crate::mc::modpack::missing::validate_segment(seg.to_str()?).is_err() { return None; }
                cursor.push(seg);
                pins.push(cloning::open_plain_dir_locked(&cursor, "local path parent").ok()?.0);
            }
            _ => return None,
        }
    }
    Some(pins)
}


pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

pub(super) fn join_rel(root: &Path, rel: &str) -> PathBuf {
    cloning::rel_to_path(root, rel)
}

pub(super) fn dir_err_message(err: DirErr) -> String {
    match err {
        DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
    }
}

#[derive(Debug)]
pub(super) enum PlainErr {
    Link(String),
    Missing(String),
    TooLarge(String),
    Cancelled,
    Other(String),
}

fn map_fs_err(err: cloning::FsErr) -> PlainErr {
    match err {
        cloning::FsErr::Link(m) => PlainErr::Link(m),
        cloning::FsErr::Missing(m) => PlainErr::Missing(m),
        cloning::FsErr::Other(m) => PlainErr::Other(m),
        cloning::FsErr::Cancelled => PlainErr::Cancelled,
    }
}

pub(super) fn read_plain_limited(
    path: &Path,
    what: &str,
    max: u64,
    prog: &Progress,
) -> Result<(Vec<u8>, FileSnap), PlainErr> {
    if prog.cancelled() {
        return Err(PlainErr::Cancelled);
    }
    let (mut file, _) = cloning::open_plain_file(path, what).map_err(map_fs_err)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        if prog.cancelled() {
            return Err(PlainErr::Cancelled);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| PlainErr::Other(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| PlainErr::TooLarge(format!("{what}超过读取上限")))?;
        if total > max {
            return Err(PlainErr::TooLarge(format!(
                "{what}超过读取上限（{max} 字节）"
            )));
        }
        hasher.update(&chunk[..n]);
        buf.extend_from_slice(&chunk[..n]);
    }
    let (id, _links) = cloning::file_identity_links(&file)
        .map_err(|e| PlainErr::Other(format!("读取{what}身份失败：{e}")))?;
    let sha: [u8; 32] = hasher.finalize().into();
    Ok((buf, FileSnap { size: total, sha, id }))
}

pub(super) fn snapshot_plain_stream(
    path: &Path,
    what: &str,
    prog: &Progress,
) -> Result<(FileSnap, u32), PlainErr> {
    if prog.cancelled() {
        return Err(PlainErr::Cancelled);
    }
    let (mut file, _) = cloning::open_plain_file(path, what).map_err(map_fs_err)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if prog.cancelled() {
            return Err(PlainErr::Cancelled);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| PlainErr::Other(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| PlainErr::Other(format!("{what}大小溢出")))?;
        hasher.update(&chunk[..n]);
    }
    let (id, links) = cloning::file_identity_links(&file)
        .map_err(|e| PlainErr::Other(format!("读取{what}身份失败：{e}")))?;
    let sha: [u8; 32] = hasher.finalize().into();
    Ok((FileSnap { size: total, sha, id }, links))
}

pub(super) fn digest_sha1_stream(
    path: &Path,
    what: &str,
    prog: &Progress,
) -> Result<(u64, String, FileId, u32), PlainErr> {
    if prog.cancelled() {
        return Err(PlainErr::Cancelled);
    }
    let (mut file, _) = cloning::open_plain_file(path, what).map_err(map_fs_err)?;
    let mut hasher = Sha1::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if prog.cancelled() {
            return Err(PlainErr::Cancelled);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| PlainErr::Other(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| PlainErr::Other(format!("{what}大小溢出")))?;
        hasher.update(&chunk[..n]);
    }
    let (id, links) = cloning::file_identity_links(&file)
        .map_err(|e| PlainErr::Other(format!("读取{what}身份失败：{e}")))?;
    Ok((total, format!("{:x}", hasher.finalize()), id, links))
}

// ---------------------------------------------------------------------------
// 安全路径检查
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct TargetInspect {
    pub(super) parents: Vec<ParentDirSnap>,
    pub(super) exists: bool,
}

/// 沿根目录逐段检查目标父目录（拒绝链接/联接点/越界别名），并给出缺失或存在状态。
/// 路径本身不合法时返回 `Err`，由调用方形成 `UnsafePath`/`ScanIncomplete`。
pub(super) fn inspect_rel_target(
    root_path: &Path,
    root_canonical: &Path,
    rel: &str,
) -> Result<TargetInspect, String> {
    let rel = validate_rel_path(rel)?;
    let segs: Vec<&str> = rel.split('/').collect();
    let mut parents = Vec::new();
    let mut current = root_path.to_path_buf();
    let mut prefix = String::new();
    let mut missing = false;
    for seg in &segs[..segs.len().saturating_sub(1)] {
        let seg = *seg;
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        current.push(seg);
        if missing {
            parents.push(ParentDirSnap {
                prefix: prefix.clone(),
                id: None,
            });
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err("路径包含符号链接或联接点".into());
                }
                if !meta.is_dir() {
                    return Err("路径中间项不是目录".into());
                }
                let (handle, id, canonical) =
                    cloning::open_plain_dir_locked(&current, "路径目录")
                        .map_err(dir_err_message)?;
                drop(handle);
                let expected = cloning::canonical_child(root_canonical, &prefix);
                if !same_path(&canonical, &expected) {
                    return Err("路径解析超出游戏根目录或存在别名".into());
                }
                parents.push(ParentDirSnap {
                    prefix: prefix.clone(),
                    id: Some(id),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing = true;
                parents.push(ParentDirSnap {
                    prefix: prefix.clone(),
                    id: None,
                });
            }
            Err(e) => return Err(format!("检查路径失败：{e}")),
        }
    }
    let Some(last) = segs.last().copied() else {
        return Err("路径为空".into());
    };
    let target = current.join(last);
    let exists = if missing {
        false
    } else {
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err("目标路径是符号链接、联接点或重解析点".into());
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(format!("检查目标路径失败：{e}")),
        }
    };
    Ok(TargetInspect { parents, exists })
}

/// 预检/发布前复核父目录快照：已存在目录必须身份与规范路径一致，原缺失目录不得被外部创建。
pub(super) fn verify_parent_snaps(
    root_path: &Path,
    root_canonical: &Path,
    parents: &[ParentDirSnap],
) -> Result<(), PathCheckErr> {
    let mut current = root_path.to_path_buf();
    for snap in parents {
        let seg = snap
            .prefix
            .rsplit('/')
            .next()
            .ok_or_else(|| PathCheckErr::Failed("父目录记录异常".into()))?;
        current.push(seg);
        match (&snap.id, fs::symlink_metadata(&current)) {
            (Some(expected), Ok(meta)) => {
                if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err(PathCheckErr::Unsafe(format!(
                        "父目录 {} 被替换为链接或联接点",
                        snap.prefix
                    )));
                }
                if !meta.is_dir() {
                    return Err(PathCheckErr::Changed(format!(
                        "父目录 {} 不再是目录",
                        snap.prefix
                    )));
                }
                let (handle, id, canonical) =
                    cloning::open_plain_dir_locked(&current, "父目录")
                        .map_err(|e| PathCheckErr::Unsafe(dir_err_message(e)))?;
                drop(handle);
                let expected_canonical = cloning::canonical_child(root_canonical, &snap.prefix);
                if id != *expected || !same_path(&canonical, &expected_canonical) {
                    return Err(PathCheckErr::Changed(format!(
                        "父目录 {} 的身份或解析路径已变化",
                        snap.prefix
                    )));
                }
            }
            (Some(_), Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(PathCheckErr::Changed(format!(
                    "父目录 {} 已消失",
                    snap.prefix
                )));
            }
            (Some(_), Err(e)) => {
                return Err(PathCheckErr::Failed(format!(
                    "检查父目录 {} 失败：{e}",
                    snap.prefix
                )));
            }
            (None, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            (None, Ok(meta)) => {
                if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err(PathCheckErr::Unsafe(format!(
                        "原本缺失的父目录 {} 被外部创建为链接",
                        snap.prefix
                    )));
                }
                return Err(PathCheckErr::Changed(format!(
                    "原本缺失的父目录 {} 已被外部创建",
                    snap.prefix
                )));
            }
            (None, Err(e)) => {
                return Err(PathCheckErr::Failed(format!(
                    "检查父目录 {} 失败：{e}",
                    snap.prefix
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(super) enum PathCheckErr {
    Unsafe(String),
    Changed(String),
    Failed(String),
}

impl From<PathCheckErr> for HealthError {
    fn from(value: PathCheckErr) -> Self {
        match value {
            PathCheckErr::Unsafe(m) => HealthError::Unsafe(m),
            PathCheckErr::Changed(m) => HealthError::Changed(m),
            PathCheckErr::Failed(m) => HealthError::Failed(m),
        }
    }
}

pub(super) fn title_for(kind: HealthKind) -> &'static str {
    match kind {
        HealthKind::JavaMissing => "缺少可用的 Java 配置候选",
        HealthKind::JavaMismatch => "Java 版本不符合实例要求",
        HealthKind::JavaUnknown => "Java 兼容性无法确认",
        HealthKind::VersionMetadata => "版本元数据问题",
        HealthKind::LoaderConflict => "加载器声明冲突",
        HealthKind::FileMissing => "文件缺失",
        HealthKind::FileDamaged => "文件内容损坏",
        HealthKind::FileUnknown => "文件内容无法确认",
        HealthKind::DuplicateModId => "重复 Mod ID",
        HealthKind::MissingDependency => "缺少必需依赖",
        HealthKind::IncompatibleDependency => "依赖版本不满足",
        HealthKind::DeclaredConflict => "声明的 Mod 冲突",
        HealthKind::MetadataUnknown => "元数据无法解析",
        HealthKind::UnsafePath => "路径不安全",
        HealthKind::ScanIncomplete => "检查不完整",
    }
}
