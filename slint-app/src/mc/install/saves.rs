//! G09：存档管理、备份与恢复。
//!
//! 列表只读元数据；预览固定根、实例、世界、备份及完整摘要；提交在同卷暂存并
//! 通过 Windows 无覆盖改名发布。覆盖前先把旧世界无覆盖改名到带清单的备份目录，
//! 中途失败逆向恢复，任何回滚受阻都保留并报告原件路径。

#![allow(clippy::redundant_closure)]

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::cloning::{
    canonical_child, directory_id, file_identity_links, is_already_exists_error, is_reparse,
    open_plain_dir, open_plain_dir_locked, open_plain_file, read_plain_file_with_snap,
    rel_to_path, rename_dir_no_replace, verify_locked_parent, CloneError, DirErr, FsErr,
    StagingGuard,
};
use super::delete::check_shared_saves_overlaps;
use super::validate_name;
use crate::net::Progress;
use crate::paths;

pub(super) const SCHEMA: u32 = 1;
const MANIFEST: &str = "manifest.json";
const STAGE_PREFIX: &str = ".glaze-save-";
const MAX_DEPTH: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorldItem {
    pub name: String,
    pub bytes: u64,
    pub modified_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackupItem {
    pub backup_id: String,
    pub source: String,
    pub isolated: bool,
    pub created_ms: u64,
    pub world: WorldItem,
    pub can_overwrite: bool,
}

#[derive(Debug)]
pub(crate) struct SaveCatalog {
    pub worlds: Vec<WorldItem>,
    pub backups: Vec<BackupItem>,
    pub warnings: Vec<String>,
    ctx: CatalogCtx,
    world_rows: Vec<WorldRow>,
    backup_rows: Vec<BackupRow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveAction {
    Backup(usize),
    RestoreCopy(usize),
    Overwrite(usize),
}

#[derive(Debug)]
pub(crate) struct SavePlan {
    pub action: SaveAction,
    pub source: WorldItem,
    pub target_name: String,
    pub existing: Option<WorldItem>,
    pub required_bytes: u64,
    inner: PlanInner,
}

#[derive(Debug)]
pub(crate) struct SaveOutcome {
    pub target: PathBuf,
    pub preserved: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SaveError {
    Cancelled,
    Changed(String),
    Busy(String),
    InvalidBackup(String),
    Failed(String),
}

impl SaveError {
    fn failed(msg: impl Into<String>) -> Self {
        SaveError::Failed(msg.into())
    }
    fn changed(msg: impl Into<String>) -> Self {
        SaveError::Changed(msg.into())
    }
    fn busy(msg: impl Into<String>) -> Self {
        SaveError::Busy(msg.into())
    }
    fn invalid(msg: impl Into<String>) -> Self {
        SaveError::InvalidBackup(msg.into())
    }
}

fn ensure_cancel(prog: &Progress) -> Result<(), SaveError> {
    if prog.cancelled() {
        Err(SaveError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn ensure_platform_publish() -> Result<(), SaveError> {
    Ok(())
}

#[cfg(not(windows))]
fn ensure_platform_publish() -> Result<(), SaveError> {
    Err(SaveError::failed(
        "当前平台无法保证无覆盖目录改名，已安全拒绝存档操作",
    ))
}

// ---------------------------------------------------------------------------
// 与 G04 共用的备份基础：Tree、复制、清单、父链与校验
// ---------------------------------------------------------------------------

pub(super) type Tree = BTreeMap<PathBuf, Node>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Node {
    Dir,
    File {
        size: u64,
        mtime: Option<SystemTime>,
        sha: [u8; 32],
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct BackupManifest {
    pub(super) schema: u32,
    pub(super) backup_id: String,
    pub(super) source: String,
    pub(super) isolated: bool,
    pub(super) created_ms: u64,
    #[serde(default = "default_manifest_kind")]
    pub(super) kind: String,
    pub(super) entries: Vec<ManifestEntry>,
}

fn default_manifest_kind() -> String {
    "backup".into()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ManifestEntry {
    pub(super) path: String,
    pub(super) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct GlazeBackupDir {
    pub(super) path: PathBuf,
    pub(super) canonical: PathBuf,
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn system_time_ms(t: Option<SystemTime>) -> Option<u64> {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn abs_root(game_root: &Path) -> Result<PathBuf, String> {
    if game_root.as_os_str().is_empty() {
        return Err("游戏目录为空".into());
    }
    if game_root.is_absolute() {
        Ok(game_root.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(game_root))
            .map_err(|e| format!("无法解析游戏目录：{e}"))
    }
}

fn validate_version_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id != id.trim() {
        return Err(format!("版本名无效：{id}"));
    }
    validate_name(id)?;
    if !valid_component(id) {
        return Err(format!("版本名无效：{id}"));
    }
    validate_segment(id).map_err(|e| format!("版本名无效：{e}"))?;
    Ok(())
}

fn valid_component(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_)))
        && comps.next().is_none()
        && Path::new(name).file_name() == Some(OsStr::new(name))
}

fn validate_segment(seg: &str) -> Result<(), String> {
    super::safe_fs::validate_segment(seg)
}

fn rel_key(rel: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => {
                let s = s
                    .to_str()
                    .ok_or_else(|| "路径包含无法识别的文件名".to_string())?;
                validate_segment(s)?;
                parts.push(s.to_string());
            }
            _ => return Err("备份路径包含非法片段".into()),
        }
    }
    if parts.is_empty() {
        return Ok(String::new());
    }
    Ok(parts.join("/"))
}

fn manifest_save_path(rel: &Path) -> Result<String, String> {
    let inner = rel_key(rel)?;
    if inner.is_empty() {
        Ok("saves".into())
    } else {
        Ok(format!("saves/{inner}"))
    }
}

pub(super) fn entries_from_tree(tree: &Tree) -> Result<Vec<ManifestEntry>, String> {
    let mut out = vec![ManifestEntry {
        path: "saves".into(),
        kind: "dir".into(),
        size: None,
        sha256: None,
    }];
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert("saves".into());
    for (rel, node) in tree {
        let path = manifest_save_path(rel)?;
        let lower = path.to_lowercase();
        if !seen.insert(lower) {
            return Err(format!("备份内容包含大小写别名冲突路径：{path}"));
        }
        match node {
            Node::Dir => out.push(ManifestEntry {
                path,
                kind: "dir".into(),
                size: None,
                sha256: None,
            }),
            Node::File { size, sha, .. } => out.push(ManifestEntry {
                path,
                kind: "file".into(),
                size: Some(*size),
                sha256: Some(hex(sha)),
            }),
        }
    }
    Ok(out)
}

fn manifest_entries_map(
    entries: &[ManifestEntry],
) -> Result<BTreeMap<String, ManifestEntry>, String> {
    let mut map = BTreeMap::new();
    let mut folded = HashSet::new();
    for e in entries {
        let segs: Vec<&str> = e.path.split('/').collect();
        if segs.first() != Some(&"saves") || segs.len() > 1 + MAX_DEPTH {
            return Err(format!("备份清单路径无效：{}", e.path));
        }
        for s in &segs {
            validate_segment(s).map_err(|_| format!("备份清单路径无效：{}", e.path))?;
        }
        if !folded.insert(e.path.to_lowercase()) {
            return Err(format!("备份清单包含重复或大小写别名路径：{}", e.path));
        }
        match e.kind.as_str() {
            "dir" => {
                if e.size.is_some() || e.sha256.is_some() {
                    return Err(format!("备份清单目录条目包含文件字段：{}", e.path));
                }
            }
            "file" => {
                if e.size.is_none()
                    || !e.sha256.as_deref().is_some_and(is_sha256_hex)
                {
                    return Err(format!("备份清单文件条目缺少大小或 SHA-256：{}", e.path));
                }
            }
            _ => return Err(format!("备份清单条目类型无效：{}", e.path)),
        }
        map.insert(e.path.clone(), e.clone());
    }
    let Some(root) = map.get("saves") else {
        return Err("备份清单缺少 saves 目录".into());
    };
    if root.kind != "dir" {
        return Err("备份清单 saves 不是目录".into());
    }
    // 每个条目都必须有已声明的目录父级，防止清单自相矛盾。
    for path in map.keys() {
        let mut cur = path.as_str();
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            match map.get(cur) {
                Some(parent) if parent.kind == "dir" => {}
                _ => return Err(format!("备份清单缺少目录父级：{path}")),
            }
        }
    }
    Ok(map)
}

fn validate_manifest_fields(manifest: &BackupManifest, dir_name: &str) -> Result<(), String> {
    if manifest.schema != SCHEMA {
        return Err(format!("不支持的备份清单 schema：{}", manifest.schema));
    }
    if manifest.backup_id != dir_name {
        return Err("备份清单编号与目录不一致".into());
    }
    if !valid_component(&manifest.backup_id) || manifest.backup_id == MANIFEST {
        return Err("备份清单编号无效".into());
    }
    validate_version_id(&manifest.source)?;
    if manifest.kind.trim().is_empty() || manifest.kind.len() > 64 {
        return Err("备份清单类型无效".into());
    }
    manifest_entries_map(&manifest.entries)?;
    Ok(())
}

fn load_manifest_with_snap(
    backup_root: &Path,
    dir_name: &str,
) -> Result<(BackupManifest, super::cloning::FileSnap), String> {
    let path = backup_root.join(MANIFEST);
    let (bytes, snap) = read_plain_file_with_snap(&path, "备份清单").map_err(|e| match e {
        FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => m,
        FsErr::Cancelled => "已取消".into(),
    })?;
    let manifest: BackupManifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("备份清单损坏：{e}"))?;
    validate_manifest_fields(&manifest, dir_name)?;
    Ok((manifest, snap))
}

fn manifest_json_bytes(manifest: &BackupManifest) -> Result<Vec<u8>, String> {
    serde_json::to_vec_pretty(manifest).map_err(|e| format!("序列化备份清单失败：{e}"))
}

/// 在新建备份目录里写入并同步清单。调用方随后必须完整校验。
pub(super) fn write_backup_manifest(
    backup_root: &Path,
    manifest: &BackupManifest,
) -> Result<(), String> {
    let path = backup_root.join(MANIFEST);
    if fs::symlink_metadata(&path).is_ok() {
        return Err(format!("备份清单已存在：{}", path.display()));
    }
    let bytes = manifest_json_bytes(manifest)?;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("创建备份清单失败 {}：{e}", path.display()))?;
    f.write_all(&bytes)
        .map_err(|e| format!("写入备份清单失败 {}：{e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("同步备份清单失败 {}：{e}", path.display()))?;
    Ok(())
}

fn check_plain_dir(path: &Path, what: &str) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("无法检查{what} {}：{e}", path.display()))?;
    if is_reparse(&meta) {
        return Err(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{what} {} 不是目录", path.display()));
    }
    Ok(())
}

fn ensure_plain_dir(path: &Path, what: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => check_plain_dir(path, what),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(ce) if ce.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(format!("创建{what} {} 失败：{ce}", path.display()));
                }
                Err(_) => {}
            }
            check_plain_dir(path, what)
        }
        Err(e) => Err(format!("无法检查{what} {}：{e}", path.display())),
    }
}

fn reject_conflicts(canonical: &Path, shown: &Path, conflicts: &[PathBuf]) -> Result<(), String> {
    for c in conflicts {
        if overlaps(canonical, c) {
            return Err(format!(
                "备份目录 {} 与实例或共享存档路径重叠，已拒绝",
                shown.display()
            ));
        }
    }
    Ok(())
}

/// 验证或按需创建 `<root>/backups/Glaze`，拒绝联接点、路径异常及与存档树重叠。
pub(super) fn prepare_backup_glaze(
    root: &Path,
    create: bool,
    conflicts: &[PathBuf],
) -> Result<Option<GlazeBackupDir>, String> {
    let (root_handle, _root_id, root_canon) =
        open_plain_dir(root, "游戏目录").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
        })?;
    drop(root_handle);
    let backups = root.join("backups");
    let backups_path = match open_plain_dir(&backups, "备份目录") {
        Ok((_, _id, canonical)) => {
            if !canonical.starts_with(&root_canon) || canonical == root_canon {
                return Err(format!("备份目录路径异常：{}", backups.display()));
            }
            reject_conflicts(&canonical, &backups, conflicts)?;
            canonical
        }
        Err(DirErr::Gone(_)) if !create => return Ok(None),
        Err(DirErr::Gone(_)) => {
            let planned = root_canon.join("backups");
            reject_conflicts(&planned, &backups, conflicts)?;
            ensure_plain_dir(&backups, "备份目录")?;
            let (_, _, canonical) = open_plain_dir(&backups, "备份目录").map_err(|e| match e {
                DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
            })?;
            if !canonical.starts_with(&root_canon) || canonical == root_canon {
                return Err(format!("备份目录路径异常：{}", backups.display()));
            }
            reject_conflicts(&canonical, &backups, conflicts)?;
            canonical
        }
        Err(e) => return Err(map_dir_err(e)),
    };
    let glaze = backups.join("Glaze");
    let glaze_canon = match open_plain_dir(&glaze, "备份目录") {
        Ok((_, _, canonical)) => {
            if canonical.parent() != Some(backups_path.as_path()) {
                return Err(format!("备份目录路径异常：{}", glaze.display()));
            }
            reject_conflicts(&canonical, &glaze, conflicts)?;
            canonical
        }
        Err(DirErr::Gone(_)) if !create => return Ok(None),
        Err(DirErr::Gone(_)) => {
            let planned = backups_path.join("Glaze");
            reject_conflicts(&planned, &glaze, conflicts)?;
            ensure_plain_dir(&glaze, "备份目录")?;
            let (_, _, canonical) = open_plain_dir(&glaze, "备份目录").map_err(|e| match e {
                DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
            })?;
            if canonical.parent() != Some(backups_path.as_path()) {
                return Err(format!("备份目录路径异常：{}", glaze.display()));
            }
            reject_conflicts(&canonical, &glaze, conflicts)?;
            canonical
        }
        Err(e) => return Err(map_dir_err(e)),
    };
    let (_, _, canonical) = open_plain_dir_locked(&glaze, "备份目录").map_err(|e| match e {
        DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
    })?;
    if canonical != glaze_canon {
        return Err(format!("备份目录路径异常：{}", glaze.display()));
    }
    Ok(Some(GlazeBackupDir {
        path: glaze,
        canonical: glaze_canon,
    }))
}

pub(super) fn create_unique_backup_dir(
    glaze: &GlazeBackupDir,
    source: &str,
) -> Result<(PathBuf, String, u64, (u64, u64)), String> {
    validate_version_id(source)?;
    let millis = now_ms();
    for _ in 0..64 {
        let backup_id = format!("{source}-{millis}-{}", uuid::Uuid::new_v4().simple());
        if !valid_component(&backup_id) {
            return Err("备份目录名无效".into());
        }
        let candidate = glaze.path.join(&backup_id);
        match fs::create_dir(&candidate) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("创建备份目录失败 {}：{e}", candidate.display()))
            }
        }
        let (handle, id, canonical) =
            open_plain_dir_locked(&candidate, "备份目录").map_err(|e| match e {
                DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
            })?;
        let held = directory_id(&handle)
            .map_err(|e| format!("无法确认备份目录身份 {}：{e}", candidate.display()))?;
        if held != id
            || canonical.parent() != Some(glaze.canonical.as_path())
            || canonical.file_name() != Some(OsStr::new(backup_id.as_str()))
        {
            return Err(format!("备份目录路径异常：{}", candidate.display()));
        }
        return Ok((candidate, backup_id, millis, id));
    }
    Err("无法创建唯一的备份目录".into())
}

/// G04 使用的完整一致性比较（忽略副本 mtime）。
pub(super) fn same_tree_content(left: &Tree, right: &Tree) -> bool {
    left.len() == right.len()
        && left.iter().all(|(path, node)| match (node, right.get(path)) {
            (Node::Dir, Some(Node::Dir)) => true,
            (
                Node::File {
                    size: a,
                    sha: a_sha,
                    ..
                },
                Some(Node::File {
                    size: b,
                    sha: b_sha,
                    ..
                }),
            ) => a == b && a_sha == b_sha,
            _ => false,
        })
}

/// G04 使用的树复制；`write_fail_at` 仅用于故障注入测试。
pub(super) fn copy_tree(
    tree: &Tree,
    src_root: &Path,
    dst_root: &Path,
    write_fail_at: Option<usize>,
) -> Result<(), String> {
    let mut file_idx = 0usize;
    for (rel, node) in tree {
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        match node {
            Node::Dir => {
                fs::create_dir_all(&dst)
                    .map_err(|e| format!("创建备份目录失败 {}：{e}", dst.display()))?;
            }
            Node::File { .. } => {
                if write_fail_at == Some(file_idx) {
                    return Err(format!("写入备份文件失败（模拟）：{}", dst.display()));
                }
                file_idx += 1;
                let mut input = fs::File::open(&src)
                    .map_err(|e| format!("读取源文件失败 {}：{e}", src.display()))?;
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dst)
                    .map_err(|e| format!("创建备份文件失败 {}：{e}", dst.display()))?;
                std::io::copy(&mut input, &mut output)
                    .map_err(|e| format!("写入备份文件失败 {}：{e}", dst.display()))?;
                output
                    .sync_all()
                    .map_err(|e| format!("写入备份文件失败 {}：{e}", dst.display()))?;
            }
        }
    }
    Ok(())
}

/// 校验备份根只包含 `manifest.json` 与 `saves`，清单与树内容完全一致。
pub(super) fn verify_backup_manifest_against_tree(
    backup_root: &Path,
    dir_name: &str,
    expected: &BackupManifest,
    tree: &Tree,
) -> Result<(), String> {
    let (manifest, _) = load_manifest_with_snap(backup_root, dir_name)?;
    if &manifest != expected {
        return Err(format!(
            "备份校验失败：清单内容与预期不一致（{}）",
            backup_root.display()
        ));
    }
    let actual = manifest_entries_map(&entries_from_tree(tree)?)?;
    let want = manifest_entries_map(&manifest.entries)?;
    if actual != want {
        return Err(format!(
            "备份校验失败：清单与备份文件不一致（{}）",
            backup_root.display()
        ));
    }
    let rd = fs::read_dir(backup_root)
        .map_err(|e| format!("备份校验失败：无法读取 {}：{e}", backup_root.display()))?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("备份校验失败：读取目录失败：{e}"))?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| "备份校验失败：文件名编码无效".to_string())?;
        if name != MANIFEST && name != "saves" {
            return Err(format!(
                "备份校验失败：备份目录包含额外条目 {}",
                entry.path().display()
            ));
        }
        if name == MANIFEST {
            let meta = fs::symlink_metadata(entry.path())
                .map_err(|e| format!("备份校验失败：检查清单失败：{e}"))?;
            if is_reparse(&meta) || !meta.is_file() {
                return Err("备份校验失败：备份清单不是普通文件".into());
            }
        } else {
            check_plain_dir(&entry.path(), "备份存档目录")
                .map_err(|e| format!("备份校验失败：{e}"))?;
        }
        names.push(name.to_string());
    }
    names.sort();
    if names != ["manifest.json".to_string(), "saves".to_string()] {
        return Err(format!(
            "备份校验失败：备份目录结构不完整（{}）",
            backup_root.display()
        ));
    }
    Ok(())
}

fn sha256_of_file(path: &Path) -> Result<(u64, [u8; 32]), String> {
    let mut f = fs::File::open(path).map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hasher.finalize().into()))
}

/// 供 G04 与 G09 列表共用的目录树完整摘要扫描（拒绝链接/保留名/大小写别名）。
pub(super) fn collect_dir(
    dir: &Path,
    rel: &Path,
    tree: &mut Tree,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("存档目录层级过深，已拒绝".into());
    }
    let mut entries = Vec::new();
    let rd = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    let mut folded = HashSet::new();
    for entry in entries {
        let os_name = entry.file_name();
        let name = os_name
            .to_str()
            .ok_or_else(|| format!("文件名编码无效：{}", dir.display()))?
            .to_string();
        validate_segment(&name).map_err(|e| format!("路径片段无效（{name}）：{e}"))?;
        if !folded.insert(name.to_lowercase()) {
            return Err(format!("目录包含大小写别名冲突：{name}"));
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取条目失败 {}：{e}", path.display()))?;
        if is_reparse(&meta) {
            return Err(format!(
                "存档目录包含符号链接或联接点，已拒绝：{}",
                path.display()
            ));
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        if meta.is_dir() {
            tree.insert(child_rel.clone(), Node::Dir);
            collect_dir(&path, &child_rel, tree, depth + 1)?;
        } else if meta.is_file() {
            let mtime = meta.modified().ok();
            let (size, sha) = sha256_of_file(&path)?;
            tree.insert(child_rel, Node::File { size, mtime, sha });
        } else {
            return Err(format!("不支持的存档条目类型：{}", path.display()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 元数据扫描与上下文固定
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QuickEntry {
    kind: EntryKind,
    size: u64,
    mtime_ms: Option<u64>,
}

type QuickTree = BTreeMap<String, QuickEntry>;

#[derive(Clone, Debug)]
struct ContextInfo {
    game_root: PathBuf,
    id: String,
    isolated: bool,
    root_canon: PathBuf,
    root_id: (u64, u64),
    versions_canon: Option<PathBuf>,
    versions_id: Option<(u64, u64)>,
    instance_canon: Option<PathBuf>,
    instance_id: Option<(u64, u64)>,
    json_path: Option<PathBuf>,
    json_snap: Option<super::cloning::FileSnap>,
    saves_path: PathBuf,
    saves_canon: Option<PathBuf>,
    saves_id: Option<(u64, u64)>,
    conflicts: Vec<PathBuf>,
}

impl ContextInfo {
    fn saves_present(&self) -> bool {
        self.saves_canon.is_some()
    }
}

#[derive(Clone, Debug)]
struct WorldRow {
    path: PathBuf,
    item: WorldItem,
    quick: Option<QuickTree>,
    invalid: Option<String>,
}

#[derive(Clone, Debug)]
struct BackupRow {
    backup_id: String,
    backup_root: PathBuf,
    world_name: String,
    invalid: Option<String>,
    manifest: Option<BackupManifest>,
    manifest_snap: Option<super::cloning::FileSnap>,
    quick: Option<QuickTree>,
    world_item: WorldItem,
}

fn map_dir_err(e: DirErr) -> String {
    match e {
        DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
    }
}

fn scan_meta_world(
    world: &Path,
    name: &str,
    prog: &Progress,
) -> Result<(QuickTree, WorldItem), String> {
    fn walk(
        dir: &Path,
        rel: &str,
        depth: usize,
        out: &mut QuickTree,
        bytes: &mut u64,
        latest: &mut Option<u64>,
        prog: &Progress,
    ) -> Result<(), String> {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        if depth > MAX_DEPTH {
            return Err("存档世界层级过深，已拒绝".into());
        }
        let meta = fs::symlink_metadata(dir)
            .map_err(|e| format!("检查目录失败 {}：{e}", dir.display()))?;
        if is_reparse(&meta) {
            return Err(format!("目录 {} 是符号链接或联接点", dir.display()));
        }
        if !meta.is_dir() {
            return Err(format!("路径 {} 不是目录", dir.display()));
        }
        let m = system_time_ms(meta.modified().ok());
        if let Some(v) = m {
            *latest = Some(latest.map_or(v, |cur| cur.max(v)));
        }
        let rd = fs::read_dir(dir)
            .map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
        let mut entries = Vec::new();
        for entry in rd {
            entries.push(entry.map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?);
        }
        entries.sort_by_key(|e| e.file_name());
        let mut folded = HashSet::new();
        for entry in entries {
            if prog.cancelled() {
                return Err("已取消".into());
            }
            let os_name = entry.file_name();
            let ename = os_name
                .to_str()
                .ok_or_else(|| format!("文件名编码无效：{}", dir.display()))?
                .to_string();
            validate_segment(&ename).map_err(|e| format!("路径片段无效（{ename}）：{e}"))?;
            if !folded.insert(ename.to_lowercase()) {
                return Err(format!("目录包含大小写别名冲突：{ename}"));
            }
            let path = entry.path();
            let emeta = fs::symlink_metadata(&path)
                .map_err(|e| format!("读取条目失败 {}：{e}", path.display()))?;
            if is_reparse(&emeta) {
                return Err(format!("包含符号链接或联接点：{}", path.display()));
            }
            let child_rel = if rel.is_empty() {
                ename.clone()
            } else {
                format!("{rel}/{ename}")
            };
            let em_ms = system_time_ms(emeta.modified().ok());
            if emeta.is_dir() {
                out.insert(
                    child_rel.clone(),
                    QuickEntry {
                        kind: EntryKind::Dir,
                        size: 0,
                        mtime_ms: em_ms,
                    },
                );
                walk(&path, &child_rel, depth + 1, out, bytes, latest, prog)?;
            } else if emeta.is_file() {
                let size = emeta.len();
                *bytes = bytes.saturating_add(size);
                if let Some(v) = em_ms {
                    *latest = Some(latest.map_or(v, |cur| cur.max(v)));
                }
                out.insert(
                    child_rel,
                    QuickEntry {
                        kind: EntryKind::File,
                        size,
                        mtime_ms: em_ms,
                    },
                );
            } else {
                return Err(format!("不支持的存档条目类型：{}", path.display()));
            }
        }
        Ok(())
    }
    let meta = fs::symlink_metadata(world)
        .map_err(|e| format!("检查世界目录失败 {}：{e}", world.display()))?;
    if is_reparse(&meta) || !meta.is_dir() {
        return Err(format!("世界目录无效或为链接：{}", world.display()));
    }
    if prog.cancelled() {
        return Err("已取消".into());
    }
    let mut tree = QuickTree::new();
    let mut bytes = 0u64;
    let mut latest = system_time_ms(meta.modified().ok());
    walk(world, "", 0, &mut tree, &mut bytes, &mut latest, prog)?;
    Ok((
        tree,
        WorldItem {
            name: name.to_string(),
            bytes,
            modified_ms: latest,
        },
    ))
}

fn current_world_rows(
    ctx: &ContextInfo,
    warnings: &mut Vec<String>,
    prog: &Progress,
) -> Result<Vec<WorldRow>, SaveError> {
    ensure_cancel(prog)?;
    let Some(saves_canon) = ctx.saves_canon.as_ref() else {
        return Ok(Vec::new());
    };
    let saves_path = &ctx.saves_path;
    let (handle, id, canonical) = open_plain_dir(saves_path, "存档目录").map_err(|e| {
        SaveError::failed(format!("无法打开存档目录 {}：{}", saves_path.display(), map_dir_err(e)))
    })?;
    drop(handle);
    if &canonical != saves_canon || Some(id) != ctx.saves_id {
        return Err(SaveError::changed("存档目录在扫描期间已变化，请刷新"));
    }
    let rd = fs::read_dir(saves_path)
        .map_err(|e| SaveError::failed(format!("读取存档目录失败 {}：{e}", saves_path.display())))?;
    let mut entries = Vec::new();
    for entry in rd {
        entries.push(entry.map_err(|e| {
            SaveError::failed(format!("读取存档目录失败 {}：{e}", saves_path.display()))
        })?);
    }
    entries.sort_by_key(|e| e.file_name());
    let mut names: Vec<String> = Vec::new();
    let mut folded: HashSet<String> = HashSet::new();
    let mut duplicate: HashSet<String> = HashSet::new();
    for entry in &entries {
        ensure_cancel(prog)?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            warnings.push(format!("存档目录含无法识别的文件名：{}", entry.path().display()));
            continue;
        };
        if validate_segment(&name).is_err() {
            warnings.push(format!("存档目录含不安全名称，已忽略：{}", entry.path().display()));
            continue;
        }
        if !folded.insert(name.to_lowercase()) {
            duplicate.insert(name.to_lowercase());
            warnings.push(format!("存档目录存在大小写别名冲突，已拒绝管理：{name}"));
        }
        names.push(name);
    }
    let mut rows = Vec::new();
    for name in names {
        ensure_cancel(prog)?;
        if duplicate.contains(&name.to_lowercase()) {
            continue;
        }
        let path = saves_path.join(&name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("无法检查存档条目 {}：{e}", path.display()));
                continue;
            }
        };
        if is_reparse(&meta) {
            warnings.push(format!(
                "存档目录包含符号链接或联接点，已拒绝管理：{}",
                path.display()
            ));
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        match scan_meta_world(&path, &name, prog) {
            Ok((quick, item)) => rows.push(WorldRow {
                path,
                item,
                quick: Some(quick),
                invalid: None,
            }),
            Err(e) => {
                if prog.cancelled() {
                    return Err(SaveError::Cancelled);
                }
                warnings.push(format!("世界 {name} 无法安全读取：{e}"));
                let mtime = system_time_ms(meta.modified().ok());
                rows.push(WorldRow {
                    item: WorldItem {
                        name,
                        bytes: 0,
                        modified_ms: mtime,
                    },
                    path,
                    quick: None,
                    invalid: Some(e),
                });
            }
        }
    }
    rows.sort_by(|a, b| a.item.name.cmp(&b.item.name));
    Ok(rows)
}

fn parse_legacy_backup_name(name: &str) -> Option<(String, u64)> {
    let (rest, uuid_part) = name.rsplit_once('-')?;
    if uuid_part.len() != 32 || !uuid_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (source, millis) = rest.rsplit_once('-')?;
    if source.is_empty() || millis.is_empty() || !millis.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let created = millis.parse::<u64>().ok()?;
    if validate_version_id(source).is_err() {
        return None;
    }
    Some((source.to_string(), created))
}

fn world_rows_from_backup_tree(
    quick: &QuickTree,
) -> Vec<(String, WorldItem, QuickTree)> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for (path, entry) in quick {
        if entry.kind != EntryKind::Dir {
            continue;
        }
        if let Some(rest) = path.strip_prefix("saves/") {
            if !rest.contains('/') && !rest.is_empty() {
                names.insert(rest.to_string());
            }
        }
    }
    let mut out = Vec::new();
    for name in names {
        let mut sub = QuickTree::new();
        let prefix = format!("saves/{name}/");
        for (p, e) in quick {
            if let Some(rest) = p.strip_prefix(&prefix) {
                sub.insert(rest.to_string(), e.clone());
            }
        }
        let mut bytes = 0u64;
        let mut latest: Option<u64> = quick
            .get(&format!("saves/{name}"))
            .and_then(|e| e.mtime_ms);
        for e in sub.values() {
            if e.kind == EntryKind::File {
                bytes = bytes.saturating_add(e.size);
            }
            if let Some(m) = e.mtime_ms {
                latest = Some(latest.map_or(m, |cur| cur.max(m)));
            }
        }
        let item = WorldItem {
            name: name.clone(),
            bytes,
            modified_ms: latest,
        };
        out.push((name, item, sub));
    }
    out
}

fn scan_backup_meta(backup_root: &Path, prog: &Progress) -> Result<QuickTree, String> {
    if prog.cancelled() {
        return Err("已取消".into());
    }
    fn walk(
        dir: &Path,
        rel: &str,
        depth: usize,
        out: &mut QuickTree,
        prog: &Progress,
    ) -> Result<(), String> {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        if depth > MAX_DEPTH {
            return Err("备份目录层级过深，已拒绝".into());
        }
        let rd = fs::read_dir(dir)
            .map_err(|e| format!("读取备份目录失败 {}：{e}", dir.display()))?;
        let mut entries = Vec::new();
        for entry in rd {
            entries.push(entry.map_err(|e| format!("读取备份目录失败 {}：{e}", dir.display()))?);
        }
        entries.sort_by_key(|e| e.file_name());
        let mut folded = HashSet::new();
        for entry in entries {
            if prog.cancelled() {
                return Err("已取消".into());
            }
            let os_name = entry.file_name();
            let name = os_name
                .to_str()
                .ok_or_else(|| format!("备份目录含无法识别的文件名：{}", dir.display()))?
                .to_string();
            validate_segment(&name).map_err(|e| format!("备份路径片段无效（{name}）：{e}"))?;
            if !folded.insert(name.to_lowercase()) {
                return Err(format!("备份目录存在大小写别名冲突：{name}"));
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("检查备份条目失败 {}：{e}", path.display()))?;
            if is_reparse(&meta) {
                return Err(format!("备份目录包含符号链接或联接点：{}", path.display()));
            }
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let m = system_time_ms(meta.modified().ok());
            if meta.is_dir() {
                out.insert(
                    child.clone(),
                    QuickEntry {
                        kind: EntryKind::Dir,
                        size: 0,
                        mtime_ms: m,
                    },
                );
                walk(&path, &child, depth + 1, out, prog)?;
            } else if meta.is_file() {
                out.insert(
                    child,
                    QuickEntry {
                        kind: EntryKind::File,
                        size: meta.len(),
                        mtime_ms: m,
                    },
                );
            } else {
                return Err(format!("不支持的备份条目类型：{}", path.display()));
            }
        }
        Ok(())
    }
    let meta = fs::symlink_metadata(backup_root)
        .map_err(|e| format!("检查备份目录失败 {}：{e}", backup_root.display()))?;
    if is_reparse(&meta) || !meta.is_dir() {
        return Err(format!("备份目录无效或为链接：{}", backup_root.display()));
    }
    let mut out = QuickTree::new();
    // 根目录自身作为 saves 的父级不放入 quick，但把 saves 加入。
    out.insert(
        "saves".into(),
        QuickEntry {
            kind: EntryKind::Dir,
            size: 0,
            mtime_ms: None,
        },
    );
    // 先确认根只有允许条目，再递归 saves。
    let rd = fs::read_dir(backup_root)
        .map_err(|e| format!("读取备份目录失败 {}：{e}", backup_root.display()))?;
    for entry in rd {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let entry = entry.map_err(|e| format!("读取备份目录失败 {}：{e}", backup_root.display()))?;
        let name = entry
            .file_name()
            .to_str()
            .ok_or_else(|| "备份目录含无法识别的文件名".to_string())?
            .to_string();
        if name != MANIFEST && name != "saves" {
            return Err(format!("备份目录包含额外条目：{}", entry.path().display()));
        }
        if name == MANIFEST {
            let meta = fs::symlink_metadata(entry.path())
                .map_err(|e| format!("检查备份清单失败：{e}"))?;
            if is_reparse(&meta) || !meta.is_file() {
                return Err("备份清单不是普通文件".into());
            }
        }
    }
    let saves = backup_root.join("saves");
    match fs::symlink_metadata(&saves) {
        Ok(meta) => {
            if is_reparse(&meta) || !meta.is_dir() {
                return Err("备份存档目录不是普通目录".into());
            }
            let m = system_time_ms(meta.modified().ok());
            out.get_mut("saves").unwrap().mtime_ms = m;
            walk(&saves, "saves", 0, &mut out, prog)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("备份缺少 saves 目录".into());
        }
        Err(e) => return Err(format!("检查备份存档目录失败：{e}")),
    }
    Ok(out)
}

fn manifest_matches_quick(manifest: &BackupManifest, quick: &QuickTree) -> Result<bool, String> {
    let want = manifest_entries_map(&manifest.entries)?;
    if quick.len() != want.len() {
        return Ok(false);
    }
    for (path, entry) in &want {
        let Some(actual) = quick.get(path) else {
            return Ok(false);
        };
        match (entry.kind.as_str(), actual.kind) {
            ("dir", EntryKind::Dir) => {}
            ("file", EntryKind::File) => {
                if entry.size != Some(actual.size) {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn scan_backup_rows(
    ctx: &ContextInfo,
    warnings: &mut Vec<String>,
    prog: &Progress,
) -> Result<Vec<BackupRow>, SaveError> {
    ensure_cancel(prog)?;
    let Some(glaze) = prepare_backup_glaze(&ctx.game_root, false, &ctx.conflicts)
        .map_err(|e| SaveError::failed(e))?
    else {
        return Ok(Vec::new());
    };
    let rd = fs::read_dir(&glaze.path)
        .map_err(|e| SaveError::failed(format!("读取备份目录失败 {}：{e}", glaze.path.display())))?;
    let mut dirs = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| {
            SaveError::failed(format!("读取备份目录失败 {}：{e}", glaze.path.display()))
        })?;
        dirs.push(entry);
    }
    dirs.sort_by_key(|e| e.file_name());
    let mut folded_ids: HashSet<String> = HashSet::new();
    let mut rows = Vec::new();
    for entry in dirs {
        ensure_cancel(prog)?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            warnings.push(format!("备份目录含无法识别的名称：{}", entry.path().display()));
            continue;
        };
        if validate_segment(&name).is_err() {
            warnings.push(format!("备份目录含不安全名称，已忽略：{}", entry.path().display()));
            continue;
        }
        if !folded_ids.insert(name.to_lowercase()) {
            warnings.push(format!("备份目录存在大小写别名冲突，已拒绝：{name}"));
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("无法检查备份目录 {}：{e}", path.display()));
                continue;
            }
        };
        if is_reparse(&meta) {
            warnings.push(format!(
                "备份目录 {} 是符号链接或联接点，已忽略",
                path.display()
            ));
            continue;
        }
        if !meta.is_dir() {
            warnings.push(format!("备份目录包含非目录条目，已忽略：{}", path.display()));
            continue;
        }
        match scan_backup_meta(&path, prog) {
            Ok(quick) => {
                let manifest_path = path.join(MANIFEST);
                match fs::symlink_metadata(&manifest_path) {
                    Ok(_) => {
                        let loaded = load_manifest_with_snap(&path, &name);
                        match loaded {
                            Ok((manifest, m_snap)) => {
                                let meta_ok = manifest_matches_quick(&manifest, &quick)
                                    .unwrap_or(false);
                                if !meta_ok {
                                    warnings.push(format!(
                                        "备份 {} 的文件集或大小与清单不一致，已禁止恢复或覆盖：{}",
                                        name,
                                        path.display()
                                    ));
                                }
                                let worlds = world_rows_from_backup_tree(&quick);
                                if worlds.is_empty() {
                                    warnings.push(format!(
                                        "备份 {} 没有可管理的世界目录：{}",
                                        name,
                                        path.display()
                                    ));
                                }
                                for (world_name, item, sub) in worlds {
                                    rows.push(BackupRow {
                                        backup_id: manifest.backup_id.clone(),
                                        backup_root: path.clone(),
                                        world_name,
                                        invalid: (!meta_ok).then(|| {
                                            format!(
                                                "备份 {} 的文件集或大小与清单不一致：{}",
                                                name,
                                                path.display()
                                            )
                                        }),
                                        manifest: Some(manifest.clone()),
                                        manifest_snap: Some(m_snap.clone()),
                                        quick: Some(sub),
                                        world_item: item,
                                    });
                                }
                            }
                            Err(e) => {
                                warnings.push(format!(
                                    "备份 {} 的清单损坏或缺失，已禁止恢复或覆盖：{}（{e}）",
                                    name,
                                    path.display()
                                ));
                                add_fallback_backup_rows(
                                    &path,
                                    &name,
                                    &quick,
                                    warnings,
                                    &mut rows,
                                    Some(e),
                                );
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let legacy = parse_legacy_backup_name(&name);
                        let source = legacy
                            .as_ref()
                            .map(|(s, _)| s.clone())
                            .unwrap_or_else(|| "未知".into());
                        warnings.push(format!(
                            "旧版备份缺少 manifest.json，仅供查看，已禁止恢复或覆盖：{}（源实例：{}）",
                            path.display(),
                            source
                        ));
                        let worlds = world_rows_from_backup_tree(&quick);
                        for (world_name, item, sub) in worlds {
                            rows.push(BackupRow {
                                backup_id: name.clone(),
                                backup_root: path.clone(),
                                world_name,
                                invalid: Some(format!(
                                    "该备份缺少 manifest.json（旧版备份或已损坏），已禁止恢复或覆盖：{}",
                                    path.display()
                                )),
                                manifest: None,
                                manifest_snap: None,
                                quick: Some(sub),
                                world_item: item,
                            });
                        }
                    }
                    Err(e) => {
                        warnings.push(format!("无法检查备份清单 {}：{e}", manifest_path.display()));
                    }
                }
            }
            Err(e) => {
                if prog.cancelled() {
                    return Err(SaveError::Cancelled);
                }
                warnings.push(format!(
                    "备份目录 {} 无法安全读取，已禁止使用：{e}",
                    path.display()
                ));
            }
        }
    }
    rows.sort_by(|a, b| {
        b.manifest
            .as_ref()
            .map(|m| m.created_ms)
            .unwrap_or(0)
            .cmp(&a.manifest.as_ref().map(|m| m.created_ms).unwrap_or(0))
            .then_with(|| a.backup_id.cmp(&b.backup_id))
            .then_with(|| a.world_name.cmp(&b.world_name))
    });
    Ok(rows)
}

fn add_fallback_backup_rows(
    path: &Path,
    dir_name: &str,
    quick: &QuickTree,
    warnings: &mut Vec<String>,
    rows: &mut Vec<BackupRow>,
    reason: Option<String>,
) {
    let worlds = world_rows_from_backup_tree(quick);
    if worlds.is_empty() {
        warnings.push(format!("备份 {} 无可用世界目录：{}", dir_name, path.display()));
    }
    let reason = reason.unwrap_or_else(|| format!("备份清单损坏：{}", path.display()));
    for (world_name, item, sub) in worlds {
        rows.push(BackupRow {
            backup_id: dir_name.to_string(),
            backup_root: path.to_path_buf(),
            world_name,
            invalid: Some(format!(
                "备份 {} 清单损坏，已禁止恢复或覆盖：{}（{reason}）",
                dir_name,
                path.display()
            )),
            manifest: None,
            manifest_snap: None,
            quick: Some(sub),
            world_item: item,
        });
    }
}

fn validate_context(
    game_root: &Path,
    id: &str,
    isolated: bool,
    require_instance: bool,
) -> Result<ContextInfo, String> {
    let root = abs_root(game_root)?;
    validate_version_id(id)?;
    let (root_handle, root_id, root_canon) =
        open_plain_dir(&root, "游戏目录").map_err(map_dir_err)?;
    drop(root_handle);
    let versions_path = root.join("versions");
    let (versions_canon, versions_id) = match open_plain_dir(&versions_path, "版本目录") {
        Ok((_, vid, canon)) => (Some(canon), Some(vid)),
        Err(DirErr::Gone(_)) if !require_instance => (None, None),
        Err(e) => return Err(map_dir_err(e)),
    };
    let expected_instance = versions_path.join(id);
    let (instance_canon, instance_id, json_path, json_snap) =
        match open_plain_dir(&expected_instance, "实例目录") {
            Ok((_, iid, canon)) => {
                if canon.parent() != versions_canon.as_deref()
                    || canon.file_name() != Some(OsStr::new(id))
                {
                    return Err(format!("实例目录路径异常：{}", expected_instance.display()));
                }
                let json_path = expected_instance.join(format!("{id}.json"));
                let (bytes, snap) = read_plain_file_with_snap(&json_path, "版本文件").map_err(|e| {
                    match e {
                        FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => m,
                        FsErr::Cancelled => "已取消".into(),
                    }
                })?;
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("版本文件 {} 已损坏：{e}", json_path.display()))?;
                if !value.is_object() {
                    return Err(format!("版本文件 {} 格式无效", json_path.display()));
                }
                (Some(canon), Some(iid), Some(json_path), Some(snap))
            }
            Err(DirErr::Gone(_)) if !require_instance => (None, None, None, None),
            Err(e) => return Err(map_dir_err(e)),
        };
    let saves_path = paths::instance_dir_at(&root, id, isolated).join("saves");
    let (saves_canon, saves_id) = match open_plain_dir(&saves_path, "存档目录") {
        Ok((_, sid, canon)) => {
            let expected_parent = if isolated {
                instance_canon.as_deref()
            } else {
                Some(root_canon.as_path())
            };
            if expected_parent != Some(canon.parent().unwrap_or(Path::new("")))
                || canon.file_name() != Some(OsStr::new("saves"))
            {
                return Err(format!("存档目录路径异常：{}", saves_path.display()));
            }
            (Some(canon), Some(sid))
        }
        Err(DirErr::Gone(_)) => (None, None),
        Err(e) => return Err(map_dir_err(e)),
    };
    let mut conflicts = Vec::new();
    if let Some(c) = &instance_canon {
        conflicts.push(c.clone());
    }
    if let Some(c) = &saves_canon {
        conflicts.push(c.clone());
    } else if let Some(pc) = saves_path.parent().and_then(|p| fs::canonicalize(p).ok()) {
        conflicts.push(pc.join("saves"));
    }
    // 共享存档位置（含实际联接目标）也纳入重叠保护。
    let shared_path = root.join("saves");
    let shared_actual =
        fs::canonicalize(&shared_path).unwrap_or_else(|_| root_canon.join("saves"));
    if isolated {
        let mut guarded = Vec::new();
        if let Some(c) = &instance_canon {
            guarded.push(c.clone());
        }
        if let Some(c) = &saves_canon {
            guarded.push(c.clone());
        } else if let Some(pc) = saves_path.parent().and_then(|p| fs::canonicalize(p).ok()) {
            guarded.push(pc.join("saves"));
        }
        let backups = root.join("backups");
        let backups_path = fs::canonicalize(&backups).unwrap_or_else(|_| root_canon.join("backups"));
        let glaze = backups.join("Glaze");
        let glaze_path =
            fs::canonicalize(&glaze).unwrap_or_else(|_| root_canon.join("backups").join("Glaze"));
        guarded.push(backups_path);
        guarded.push(glaze_path);
        check_shared_saves_overlaps(&root, &guarded, "独立实例或备份目录")?;
    }
    if !conflicts.iter().any(|p| p == &shared_actual) {
        conflicts.push(shared_actual);
    }
    Ok(ContextInfo {
        game_root: root,
        id: id.to_string(),
        isolated,
        root_canon,
        root_id,
        versions_canon,
        versions_id,
        instance_canon,
        instance_id,
        json_path,
        json_snap,
        saves_path,
        saves_canon,
        saves_id,
        conflicts,
    })
}

#[derive(Debug)]
struct CatalogCtx {
    ctx: ContextInfo,
}

pub(crate) fn list_saves(
    game_root: &Path,
    id: &str,
    isolated: bool,
    prog: &Progress,
) -> Result<SaveCatalog, SaveError> {
    ensure_cancel(prog)?;
    let ctx = validate_context(game_root, id, isolated, false).map_err(|e| SaveError::failed(e))?;
    let mut warnings = Vec::new();
    ensure_cancel(prog)?;
    let world_rows = current_world_rows(&ctx, &mut warnings, prog)?;
    let worlds: Vec<WorldItem> = world_rows.iter().map(|r| r.item.clone()).collect();
    let current_names: HashSet<String> = worlds.iter().map(|w| w.name.clone()).collect();
    ensure_cancel(prog)?;
    let backup_rows = scan_backup_rows(&ctx, &mut warnings, prog)?;
    let backups: Vec<BackupItem> = backup_rows
        .iter()
        .map(|r| BackupItem {
            backup_id: r.backup_id.clone(),
            source: r
                .manifest
                .as_ref()
                .map(|m| m.source.clone())
                .or_else(|| parse_legacy_backup_name(&r.backup_id).map(|(s, _)| s))
                .unwrap_or_else(|| "未知".into()),
            isolated: r.manifest.as_ref().map(|m| m.isolated).unwrap_or_else(|| {
                parse_legacy_backup_name(&r.backup_id).is_some()
            }),
            created_ms: r
                .manifest
                .as_ref()
                .map(|m| m.created_ms)
                .or_else(|| parse_legacy_backup_name(&r.backup_id).map(|(_, c)| c))
                .unwrap_or(0),
            world: r.world_item.clone(),
            can_overwrite: r.invalid.is_none()
                && r.manifest.as_ref().is_some_and(|m| {
                    let same_origin = m.isolated == ctx.isolated
                        && (if ctx.isolated {
                            m.source == ctx.id
                        } else {
                            true
                        });
                    same_origin && current_names.contains(&r.world_name)
                }),
        })
        .collect();
    ensure_cancel(prog)?;
    Ok(SaveCatalog {
        worlds,
        backups,
        warnings,
        ctx: CatalogCtx { ctx },
        world_rows,
        backup_rows,
    })
}

// ---------------------------------------------------------------------------
// 完整摘要、文件身份与预览
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum FullKind {
    Dir {
        id: super::cloning::FileId,
    },
    File {
        size: u64,
        sha: [u8; 32],
        id: super::cloning::FileId,
        links: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FullNode {
    kind: FullKind,
    mtime_ms: Option<u64>,
}

type FullTree = BTreeMap<String, FullNode>;

fn fid(id: (u64, u64)) -> super::cloning::FileId {
    super::cloning::FileId {
        volume: id.0,
        index: id.1,
    }
}

fn read_hashed_file(
    path: &Path,
    what: &str,
    prog: &Progress,
    track: bool,
) -> Result<FullNode, SaveError> {
    ensure_cancel(prog)?;
    let (mut file, _) = open_plain_file(path, what).map_err(|e| match e {
        FsErr::Cancelled => SaveError::Cancelled,
        FsErr::Missing(m) => SaveError::changed(m),
        FsErr::Link(m) | FsErr::Other(m) => SaveError::failed(m),
    })?;
    let before = file.metadata().map_err(|e| {
        SaveError::failed(format!("读取{what}信息失败 {}：{e}", path.display()))
    })?;
    if is_reparse(&before) || !before.is_file() {
        return Err(SaveError::failed(format!(
            "{what} {} 不是普通文件",
            path.display()
        )));
    }
    let before_mod = before.modified().ok();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        ensure_cancel(prog)?;
        let n = file
            .read(&mut buf)
            .map_err(|e| SaveError::failed(format!("读取{what}失败 {}：{e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
        if track {
            prog.add_bytes(n as u64);
        }
    }
    let after = file.metadata().map_err(|e| {
        SaveError::failed(format!("读取{what}信息失败 {}：{e}", path.display()))
    })?;
    let (id, links) = file_identity_links(&file)
        .map_err(|e| SaveError::failed(format!("读取{what}身份失败 {}：{e}", path.display())))?;
    if after.len() != total
        || before.len() != total
        || after.modified().ok() != before_mod
    {
        return Err(SaveError::changed(format!(
            "{what} {} 在读取期间发生变化，请刷新后重试",
            path.display()
        )));
    }
    if links != 1 {
        return Err(SaveError::failed(format!(
            "{what} {} 是硬链接（链接数 {links}），已拒绝",
            path.display()
        )));
    }
    Ok(FullNode {
        kind: FullKind::File {
            size: total,
            sha: hasher.finalize().into(),
            id,
            links,
        },
        mtime_ms: system_time_ms(before_mod),
    })
}

fn scan_full_tree(
    root: &Path,
    what: &str,
    expected_canon: Option<&Path>,
    prog: &Progress,
    track: bool,
) -> Result<(FullTree, (u64, u64), PathBuf), SaveError> {
    ensure_cancel(prog)?;
    let (root_handle, root_id, root_canon) = open_plain_dir(root, what).map_err(|e| {
        match e {
            DirErr::Gone(m) => SaveError::changed(m),
            DirErr::Link(m) | DirErr::Other(m) => SaveError::failed(m),
        }
    })?;
    drop(root_handle);
    if let Some(expected) = expected_canon {
        if expected != root_canon.as_path() {
            return Err(SaveError::changed(format!(
                "{what}路径已变化，请重新预览：{}",
                root.display()
            )));
        }
    }
    fn walk(
        dir: &Path,
        dir_canon: &Path,
        rel: &str,
        depth: usize,
        prog: &Progress,
        track: bool,
        out: &mut FullTree,
    ) -> Result<(), SaveError> {
        if depth > MAX_DEPTH {
            return Err(SaveError::failed("目录层级过深，已拒绝"));
        }
        ensure_cancel(prog)?;
        let (handle, _id, canonical) = open_plain_dir_locked(dir, "存档目录")
            .map_err(|e| match e {
                DirErr::Gone(m) => SaveError::changed(m),
                DirErr::Link(m) | DirErr::Other(m) => SaveError::failed(m),
            })?;
        if canonical.as_path() != dir_canon {
            return Err(SaveError::changed(format!(
                "目录路径已变化：{}",
                dir.display()
            )));
        }
        drop(handle);
        let rd = fs::read_dir(dir)
            .map_err(|e| SaveError::failed(format!("读取目录失败 {}：{e}", dir.display())))?;
        let mut entries = Vec::new();
        for entry in rd {
            entries.push(
                entry.map_err(|e| SaveError::failed(format!("读取目录失败 {}：{e}", dir.display())))?,
            );
        }
        entries.sort_by_key(|e| e.file_name());
        let mut folded = HashSet::new();
        for entry in entries {
            ensure_cancel(prog)?;
            let os_name = entry.file_name();
            let name = os_name
                .to_str()
                .ok_or_else(|| SaveError::failed(format!("文件名编码无效：{}", dir.display())))?
                .to_string();
            validate_segment(&name)
                .map_err(|e| SaveError::failed(format!("路径片段无效（{name}）：{e}")))?;
            if !folded.insert(name.to_lowercase()) {
                return Err(SaveError::failed(format!(
                    "目录包含大小写别名冲突：{name}"
                )));
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    SaveError::changed(format!("条目在扫描期间消失：{}", path.display()))
                }
                _ => SaveError::failed(format!("读取条目失败 {}：{e}", path.display())),
            })?;
            if is_reparse(&meta) {
                return Err(SaveError::failed(format!(
                    "目录包含符号链接或联接点，已拒绝：{}",
                    path.display()
                )));
            }
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if meta.is_dir() {
                let (child_handle, child_id, child_canon) =
                    open_plain_dir_locked(&path, "存档目录").map_err(|e| match e {
                        DirErr::Gone(m) => SaveError::changed(m),
                        DirErr::Link(m) | DirErr::Other(m) => SaveError::failed(m),
                    })?;
                let expected = canonical_child(dir_canon, &name);
                if child_canon != expected {
                    return Err(SaveError::failed(format!(
                        "目录路径异常：{}",
                        path.display()
                    )));
                }
                drop(child_handle);
                out.insert(
                    child.clone(),
                    FullNode {
                        kind: FullKind::Dir { id: fid(child_id) },
                        mtime_ms: system_time_ms(meta.modified().ok()),
                    },
                );
                walk(
                    &path,
                    &expected,
                    &child,
                    depth + 1,
                    prog,
                    track,
                    out,
                )?;
            } else if meta.is_file() {
                let node = read_hashed_file(&path, "存档文件", prog, track)?;
                out.insert(child, node);
            } else {
                return Err(SaveError::failed(format!(
                    "不支持的条目类型：{}",
                    path.display()
                )));
            }
        }
        Ok(())
    }
    let mut out = FullTree::new();
    walk(root, &root_canon, "", 0, prog, track, &mut out)?;
    ensure_cancel(prog)?;
    Ok((out, root_id, root_canon))
}

fn quick_from_full(full: &FullTree) -> QuickTree {
    full.iter()
        .map(|(k, v)| {
            let e = QuickEntry {
                kind: match &v.kind {
                    FullKind::Dir { .. } => EntryKind::Dir,
                    FullKind::File { .. } => EntryKind::File,
                },
                size: match &v.kind {
                    FullKind::File { size, .. } => *size,
                    FullKind::Dir { .. } => 0,
                },
                mtime_ms: v.mtime_ms,
            };
            (k.clone(), e)
        })
        .collect()
}

fn full_bytes(full: &FullTree) -> u64 {
    full.values().fold(0u64, |acc, n| match &n.kind {
        FullKind::File { size, .. } => acc.saturating_add(*size),
        FullKind::Dir { .. } => acc,
    })
}

fn tree_from_full_world(world_name: &str, full: &FullTree) -> Result<Tree, SaveError> {
    let mut tree = Tree::new();
    tree.insert(PathBuf::from(world_name), Node::Dir);
    for (rel, node) in full {
        let mut p = PathBuf::from(world_name);
        for seg in rel.split('/') {
            p.push(seg);
        }
        match &node.kind {
            FullKind::Dir { .. } => {
                tree.insert(p, Node::Dir);
            }
            FullKind::File { size, sha, .. } => {
                tree.insert(
                    p,
                    Node::File {
                        size: *size,
                        mtime: None,
                        sha: *sha,
                    },
                );
            }
        }
    }
    Ok(tree)
}

fn manifest_entries_from_backup_full(full: &FullTree) -> Result<BTreeMap<String, ManifestEntry>, String> {
    let mut out = BTreeMap::new();
    for (path, node) in full {
        if path == MANIFEST {
            continue;
        }
        let segs: Vec<&str> = path.split('/').collect();
        if segs.first() != Some(&"saves") {
            return Err(format!("备份目录包含额外条目：{path}"));
        }
        for s in &segs {
            validate_segment(s)?;
        }
        let entry = match &node.kind {
            FullKind::Dir { .. } => ManifestEntry {
                path: path.clone(),
                kind: "dir".into(),
                size: None,
                sha256: None,
            },
            FullKind::File { size, sha, .. } => ManifestEntry {
                path: path.clone(),
                kind: "file".into(),
                size: Some(*size),
                sha256: Some(hex(sha)),
            },
        };
        out.insert(path.clone(), entry);
    }
    Ok(out)
}

fn scan_backup_full(
    backup_root: &Path,
    backup_id: &str,
    manifest: &BackupManifest,
    prog: &Progress,
    track: bool,
) -> Result<(FullTree, (u64, u64), super::cloning::FileSnap), SaveError> {
    let (full, id, canonical) =
        scan_full_tree(backup_root, "备份目录", None, prog, track).map_err(|e| match e {
            SaveError::Changed(_) | SaveError::Cancelled => e,
            SaveError::Failed(m) => SaveError::invalid(format!(
                "备份校验失败（{}）：{m}",
                backup_root.display()
            )),
            SaveError::Busy(m) => SaveError::Busy(m),
            SaveError::InvalidBackup(m) => SaveError::InvalidBackup(m),
        })?;
    if canonical.file_name() != Some(OsStr::new(backup_id)) {
        return Err(SaveError::invalid(format!(
            "备份目录路径异常：{}",
            backup_root.display()
        )));
    }
    let manifest_path = backup_root.join(MANIFEST);
    let (manifest_bytes, m_snap) = read_plain_file_with_snap(&manifest_path, "备份清单")
        .map_err(|e| match e {
            FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => {
                SaveError::invalid(format!("备份清单缺失或损坏（{}）：{m}", backup_root.display()))
            }
            FsErr::Cancelled => SaveError::Cancelled,
        })?;
    let disk_manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| SaveError::invalid(format!("备份清单损坏（{}）：{e}", backup_root.display())))?;
    validate_manifest_fields(&disk_manifest, backup_id)
        .map_err(|e| SaveError::invalid(format!("备份清单无效（{}）：{e}", backup_root.display())))?;
    if &disk_manifest != manifest {
        return Err(SaveError::changed(format!(
            "备份清单在预览后发生变化，请刷新：{}",
            backup_root.display()
        )));
    }
    let want = manifest_entries_map(&manifest.entries)
        .map_err(|e| SaveError::invalid(format!("备份清单无效：{e}")))?;
    if !full.contains_key(MANIFEST) {
        return Err(SaveError::invalid(format!(
            "备份清单缺失：{}",
            backup_root.display()
        )));
    }
    let actual = manifest_entries_from_backup_full(&full)
        .map_err(|e| SaveError::invalid(format!("备份结构无效：{e}")))?;
    if actual.len() != want.len() || !actual.iter().all(|(k, v)| want.get(k) == Some(v)) {
        return Err(SaveError::invalid(format!(
            "备份内容与清单不一致，已拒绝（{}）",
            backup_root.display()
        )));
    }
    Ok((full, id, m_snap))
}

#[cfg(windows)]
#[allow(dead_code)]
#[repr(C)]
struct SessionOverlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: *mut core::ffi::c_void,
}

#[cfg(windows)]
impl SessionOverlapped {
    fn zeroed() -> Self {
        Self {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event: std::ptr::null_mut(),
        }
    }
}

#[cfg(windows)]
mod session_lock_api {
    use super::SessionOverlapped;
    use core::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        pub(super) fn LockFileEx(
            handle: *mut c_void,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut SessionOverlapped,
        ) -> i32;
        pub(super) fn UnlockFileEx(
            handle: *mut c_void,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut SessionOverlapped,
        ) -> i32;
    }
}

#[cfg(windows)]
fn lock_session_file(file: &fs::File, path: &Path, what: &str) -> Result<(), SaveError> {
    use std::os::windows::io::AsRawHandle;
    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
    let mut ov = SessionOverlapped::zeroed();
    let ok = unsafe {
        session_lock_api::LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(33)) {
            return Err(SaveError::busy(format!(
                "{what}正在运行，session.lock 被占用：{}",
                path.display()
            )));
        }
        return Err(SaveError::failed(format!(
            "无法检查{what} session.lock 占用 {}：{err}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn unlock_session_file(file: &fs::File) {
    use std::os::windows::io::AsRawHandle;
    let mut ov = SessionOverlapped::zeroed();
    unsafe {
        session_lock_api::UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut ov);
    }
}

#[cfg(windows)]
fn open_plain_lock_file(path: &Path, what: &str) -> Result<fs::File, SaveError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    match options.open(path) {
        Ok(f) => Ok(f),
        Err(e) if matches!(e.raw_os_error(), Some(32) | Some(33)) => Err(SaveError::busy(
            format!("{what}正在运行，session.lock 被占用：{}", path.display()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut ro = fs::OpenOptions::new();
            ro.read(true);
            ro.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
            ro.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            match ro.open(path) {
                Ok(f) => Ok(f),
                Err(e2) if matches!(e2.raw_os_error(), Some(32) | Some(33)) => {
                    Err(SaveError::busy(format!(
                        "{what}正在运行，session.lock 被占用：{}",
                        path.display()
                    )))
                }
                Err(e2) => Err(SaveError::failed(format!(
                    "无法打开{what} session.lock {}：{e2}",
                    path.display()
                ))),
            }
        }
        Err(e) => Err(SaveError::failed(format!(
            "无法打开{what} session.lock {}：{e}",
            path.display()
        ))),
    }
}

#[cfg(unix)]
fn lock_session_file(file: &fs::File, path: &Path, what: &str) -> Result<(), SaveError> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(SaveError::busy(format!(
                "{what}正在运行，session.lock 被占用：{}",
                path.display()
            )));
        }
        return Err(SaveError::failed(format!(
            "无法检查{what} session.lock 占用 {}：{err}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn unlock_session_file(file: &fs::File) {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_UN: i32 = 8;
    unsafe {
        flock(file.as_raw_fd(), LOCK_UN);
    }
}

#[cfg(not(any(windows, unix)))]
fn lock_session_file(_file: &fs::File, _path: &Path, _what: &str) -> Result<(), SaveError> {
    Err(SaveError::failed("当前平台无法检查 session.lock 占用，已安全拒绝"))
}

#[cfg(not(any(windows, unix)))]
fn unlock_session_file(_file: &fs::File) {}

#[cfg(unix)]
fn open_plain_lock_file(path: &Path, what: &str) -> Result<fs::File, SaveError> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| SaveError::failed(format!("无法打开{what} session.lock：{e}")))
}

#[cfg(not(any(windows, unix)))]
fn open_plain_lock_file(_path: &Path, _what: &str) -> Result<fs::File, SaveError> {
    Err(SaveError::failed(
        "当前平台无法检查 session.lock 占用，已安全拒绝",
    ))
}

pub(super) struct SessionLockGuard {
    file: Option<fs::File>,
}

impl SessionLockGuard {
    pub(super) fn acquire(world: &Path, what: &str) -> Result<Self, SaveError> {
        let path = world.join("session.lock");
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self { file: None })
            }
            Err(e) => {
                return Err(SaveError::failed(format!(
                    "无法检查{what}占用 {}：{e}",
                    path.display()
                )))
            }
        };
        if is_reparse(&meta) || !meta.is_file() {
            return Err(SaveError::failed(format!(
                "{what} session.lock 不是普通文件：{}",
                path.display()
            )));
        }
        let file = open_plain_lock_file(&path, what)?;
        let fmeta = file
            .metadata()
            .map_err(|e| SaveError::failed(format!("检查{what} session.lock 失败：{e}")))?;
        if is_reparse(&fmeta) || !fmeta.is_file() {
            return Err(SaveError::failed(format!(
                "{what} session.lock 不是普通文件：{}",
                path.display()
            )));
        }
        lock_session_file(&file, &path, what)?;
        Ok(Self { file: Some(file) })
    }
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_session_file(&file);
        }
    }
}

fn check_session_lock(world: &Path, what: &str) -> Result<(), SaveError> {
    let _guard = SessionLockGuard::acquire(world, what)?;
    Ok(())
}

fn same_context(pin: &ContextInfo, cur: &ContextInfo) -> bool {
    pin.game_root == cur.game_root
        && pin.id == cur.id
        && pin.isolated == cur.isolated
        && pin.root_canon == cur.root_canon
        && pin.root_id == cur.root_id
        && pin.versions_canon == cur.versions_canon
        && pin.versions_id == cur.versions_id
        && pin.instance_canon == cur.instance_canon
        && pin.instance_id == cur.instance_id
        && pin.json_path == cur.json_path
        && pin.json_snap == cur.json_snap
        && pin.saves_canon == cur.saves_canon
        && pin.saves_id == cur.saves_id
}

fn verify_context_pin(pin: &ContextInfo) -> Result<ContextInfo, SaveError> {
    let cur = validate_context(&pin.game_root, &pin.id, pin.isolated, true)
        .map_err(|e| SaveError::changed(format!("操作上下文已变化：{e}")))?;
    if !same_context(pin, &cur) {
        return Err(SaveError::changed(
            "游戏根、实例、版本文件或存档目录已发生变化，请重新预览",
        ));
    }
    Ok(cur)
}

fn check_free_space(root: &Path, required: u64) -> Result<(), SaveError> {
    if let Some(free) = crate::util::free_space(root) {
        if free < required {
            return Err(SaveError::failed(format!(
                "磁盘空间不足：需要 {required} 字节，可用 {free} 字节"
            )));
        }
    }
    Ok(())
}

fn saves_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn try_lock_saves() -> Result<std::sync::MutexGuard<'static, ()>, SaveError> {
    use std::sync::TryLockError;
    match saves_mutex().try_lock() {
        Ok(g) => Ok(g),
        Err(TryLockError::Poisoned(p)) => Ok(p.into_inner()),
        Err(TryLockError::WouldBlock) => Err(SaveError::busy("另一项存档操作正在进行，请稍后重试")),
    }
}

fn choose_copy_name(ctx: &ContextInfo, base: &str) -> Result<String, SaveError> {
    let mut existing: HashSet<String> = HashSet::new();
    if ctx.saves_canon.is_some() {
        let rd = fs::read_dir(&ctx.saves_path).map_err(|e| {
            SaveError::failed(format!("读取存档目录失败 {}：{e}", ctx.saves_path.display()))
        })?;
        for entry in rd {
            let entry = entry.map_err(|e| {
                SaveError::failed(format!("读取存档目录失败 {}：{e}", ctx.saves_path.display()))
            })?;
            if let Some(n) = entry.file_name().to_str() {
                existing.insert(n.to_lowercase());
            }
        }
    }
    for n in 1..=10000usize {
        let candidate = if n == 1 {
            format!("{base} - 副本")
        } else {
            format!("{base} - 副本 ({n})")
        };
        validate_segment(&candidate)
            .map_err(|e| SaveError::failed(format!("无法生成安全的副本名：{e}")))?;
        if !existing.contains(&candidate.to_lowercase()) {
            let path = ctx.saves_path.join(&candidate);
            if fs::symlink_metadata(&path).is_err() {
                return Ok(candidate);
            }
        }
    }
    Err(SaveError::failed("无法生成唯一的副本名称"))
}

#[derive(Debug)]
struct ExistingPlan {
    name: String,
    path: PathBuf,
    item: WorldItem,
    full: FullTree,
    root_id: (u64, u64),
    canonical: PathBuf,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum PlanInner {
    Backup {
        ctx: ContextInfo,
        source_name: String,
        source_path: PathBuf,
        source_full: FullTree,
        source_root_id: (u64, u64),
        source_canonical: PathBuf,
    },
    Restore {
        ctx: ContextInfo,
        backup_root: PathBuf,
        backup_id: String,
        backup_root_id: (u64, u64),
        backup_full: FullTree,
        manifest: BackupManifest,
        manifest_snap: super::cloning::FileSnap,
        world_name: String,
        world_full: FullTree,
        target_name: String,
        target_path: PathBuf,
        existing: Option<ExistingPlan>,
    },
}

fn plan_action_with(
    catalog: &SaveCatalog,
    action: SaveAction,
    prog: &Progress,
) -> Result<SavePlan, SaveError> {
    ensure_cancel(prog)?;
    match action {
        SaveAction::Backup(idx) => {
            let row = catalog
                .world_rows
                .get(idx)
                .ok_or_else(|| SaveError::changed("存档列表已过期，请刷新"))?;
            if idx >= catalog.worlds.len() || catalog.worlds[idx] != row.item {
                return Err(SaveError::changed("存档列表已过期，请刷新"));
            }
            if let Some(reason) = &row.invalid {
                return Err(SaveError::failed(format!(
                    "世界 {} 无法安全备份：{reason}",
                    row.item.name
                )));
            }
            let ctx = verify_context_pin(&catalog.ctx.ctx)?;
            if ctx.saves_path.join(&row.item.name) != row.path || !ctx.saves_present() {
                return Err(SaveError::changed("存档目录或世界已变化，请刷新"));
            }
            check_session_lock(&row.path, "世界")?;
            let (full, root_id, canonical) = scan_full_tree(
                &row.path,
                "存档世界",
                Some(&fs::canonicalize(&row.path).map_err(|e| {
                    SaveError::changed(format!("无法确认世界目录 {}：{e}", row.path.display()))
                })?),
                prog,
                true,
            )?;
            check_session_lock(&row.path, "世界")?;
            let quick = quick_from_full(&full);
            let root_meta = fs::symlink_metadata(&row.path).map_err(|e| {
                SaveError::changed(format!("无法检查世界目录 {}：{e}", row.path.display()))
            })?;
            if row.quick.as_ref() != Some(&quick)
                || full_bytes(&full) != row.item.bytes
                || quick_latest(&quick, &root_meta) != row.item.modified_ms
            {
                return Err(SaveError::changed(format!(
                    "世界 {} 在列表后发生变化，请刷新后重试",
                    row.item.name
                )));
            }
            check_free_space(&ctx.game_root, row.item.bytes)?;
            Ok(SavePlan {
                action,
                source: row.item.clone(),
                target_name: row.item.name.clone(),
                existing: None,
                required_bytes: row.item.bytes,
                inner: PlanInner::Backup {
                    ctx,
                    source_name: row.item.name.clone(),
                    source_path: row.path.clone(),
                    source_full: full,
                    source_root_id: root_id,
                    source_canonical: canonical,
                },
            })
        }
        SaveAction::RestoreCopy(idx) | SaveAction::Overwrite(idx) => {
            let overwrite = matches!(action, SaveAction::Overwrite(_));
            let row = catalog
                .backup_rows
                .get(idx)
                .ok_or_else(|| SaveError::changed("备份列表已过期，请刷新"))?;
            if idx >= catalog.backups.len() {
                return Err(SaveError::changed("备份列表已过期，请刷新"));
            }
            if let Some(reason) = &row.invalid {
                return Err(SaveError::invalid(reason.clone()));
            }
            let manifest = row
                .manifest
                .clone()
                .ok_or_else(|| SaveError::invalid("备份缺少有效清单，已禁止恢复或覆盖"))?;
            let row_manifest_snap = row
                .manifest_snap
                .clone()
                .ok_or_else(|| SaveError::invalid("备份缺少有效清单，已禁止恢复或覆盖"))?;
            let ctx = verify_context_pin(&catalog.ctx.ctx)?;
            if overwrite {
                let same_origin = manifest.isolated == ctx.isolated
                    && (!ctx.isolated || manifest.source == ctx.id);
                if !same_origin {
                    return Err(SaveError::invalid(
                        "该备份与当前实例或隔离范围的归属不同，只能恢复为独立副本",
                    ));
                }
            }
            let glaze = prepare_backup_glaze(&ctx.game_root, false, &ctx.conflicts)
                .map_err(|e| SaveError::failed(e))?
                .ok_or_else(|| {
                    SaveError::invalid(format!(
                        "备份目录不存在：{}",
                        row.backup_root.display()
                    ))
                })?;
            let backup_canon = fs::canonicalize(&row.backup_root).map_err(|e| {
                SaveError::invalid(format!(
                    "无法解析备份目录 {}：{e}",
                    row.backup_root.display()
                ))
            })?;
            if backup_canon.parent() != Some(glaze.canonical.as_path())
                || backup_canon.file_name() != Some(OsStr::new(row.backup_id.as_str()))
            {
                return Err(SaveError::invalid(format!(
                    "备份目录路径异常：{}",
                    row.backup_root.display()
                )));
            }
            let (backup_full, backup_root_id, disk_manifest_snap) = scan_backup_full(
                &row.backup_root,
                &row.backup_id,
                &manifest,
                prog,
                false,
            )?;
            if disk_manifest_snap != row_manifest_snap {
                return Err(SaveError::changed(
                    "备份清单在列表后发生变化，请刷新后重试",
                ));
            }
            let worlds_prefix = format!("saves/{}/", row.world_name);
            let world_entries: FullTree = backup_full
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&worlds_prefix).map(|r| (r.to_string(), v.clone())))
                .collect();
            let world_full = world_entries;
            // 世界目录本身必须在完整备份树中存在。
            if !backup_full.contains_key(&format!("saves/{}", row.world_name))
                || !matches!(
                    backup_full.get(&format!("saves/{}", row.world_name)).map(|n| &n.kind),
                    Some(FullKind::Dir { .. })
                )
            {
                return Err(SaveError::invalid(format!(
                    "备份中缺少世界目录 {}（{}）",
                    row.world_name,
                    row.backup_root.display()
                )));
            }
            let world_quick = quick_from_full(&world_full);
            let backup_world_path = row.backup_root.join("saves").join(&row.world_name);
            let world_meta = fs::symlink_metadata(&backup_world_path).map_err(|e| {
                SaveError::invalid(format!(
                    "无法检查备份世界目录 {}：{e}",
                    backup_world_path.display()
                ))
            })?;
            if row.quick.as_ref() != Some(&world_quick)
                || quick_latest(&world_quick, &world_meta) != row.world_item.modified_ms
            {
                return Err(SaveError::changed(format!(
                    "备份世界 {} 在列表后发生变化，请刷新后重试",
                    row.world_name
                )));
            }
            let bytes = full_bytes(&world_full);
            if bytes != row.world_item.bytes {
                return Err(SaveError::invalid(format!(
                    "备份世界 {} 大小与清单不一致",
                    row.world_name
                )));
            }
            let existing = if overwrite {
                if !ctx.saves_present() {
                    return Err(SaveError::changed("当前存档目录不存在，无法覆盖"));
                }
                if casefold_name_count(&ctx.saves_path, &row.world_name)? > 1 {
                    return Err(SaveError::changed(format!(
                        "存档目录存在同名大小写别名冲突，已拒绝覆盖：{}",
                        row.world_name
                    )));
                }
                let existing_path = ctx.saves_path.join(&row.world_name);
                let meta = fs::symlink_metadata(&existing_path).map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => SaveError::changed(format!(
                        "目标世界 {} 已不存在，请刷新",
                        row.world_name
                    )),
                    _ => SaveError::failed(format!(
                        "无法检查目标世界 {}：{e}",
                        existing_path.display()
                    )),
                })?;
                if is_reparse(&meta) || !meta.is_dir() {
                    return Err(SaveError::changed(format!(
                        "目标世界 {} 不是可覆盖的普通目录，请刷新",
                        row.world_name
                    )));
                }
                let target_canon = fs::canonicalize(&existing_path).map_err(|e| {
                    SaveError::changed(format!(
                        "无法确认目标世界目录 {}：{e}",
                        existing_path.display()
                    ))
                })?;
                let expected_parent = ctx.saves_canon.as_ref().ok_or_else(|| {
                    SaveError::changed("存档目录已变化，请重新预览")
                })?;
                if target_canon.parent() != Some(expected_parent.as_path())
                    || target_canon.file_name() != Some(OsStr::new(row.world_name.as_str()))
                {
                    return Err(SaveError::changed("目标世界路径异常，请刷新"));
                }
                check_session_lock(&existing_path, "目标世界")?;
                let (full, root_id, canonical) =
                    scan_full_tree(&existing_path, "目标世界", Some(&target_canon), prog, false)?;
                check_session_lock(&existing_path, "目标世界")?;
                let quick = quick_from_full(&full);
                let item = WorldItem {
                    name: row.world_name.clone(),
                    bytes: full_bytes(&full),
                    modified_ms: quick_latest(&quick, &meta),
                };
                let catalog_world = catalog
                    .world_rows
                    .iter()
                    .find(|w| w.item.name == row.world_name);
                if let Some(cw) = catalog_world {
                    if cw.quick.as_ref() != Some(&quick) {
                        return Err(SaveError::changed(format!(
                            "目标世界 {} 在列表后发生变化，请刷新后重试",
                            row.world_name
                        )));
                    }
                }
                Some(ExistingPlan {
                    name: row.world_name.clone(),
                    path: existing_path,
                    item,
                    full,
                    root_id,
                    canonical,
                })
            } else {
                None
            };
            let (target_name, target_path) = if overwrite {
                (
                    row.world_name.clone(),
                    ctx.saves_path.join(&row.world_name),
                )
            } else {
                let name = choose_copy_name(&ctx, &row.world_name)?;
                let path = ctx.saves_path.join(&name);
                if fs::symlink_metadata(&path).is_ok() {
                    return Err(SaveError::changed("副本名称被占用，请重新预览"));
                }
                (name, path)
            };
            check_free_space(&ctx.game_root, bytes)?;
            let source_item = WorldItem {
                name: row.world_name.clone(),
                bytes,
                modified_ms: row.world_item.modified_ms,
            };
            let existing_item = existing.as_ref().map(|e| e.item.clone());
            Ok(SavePlan {
                action,
                source: source_item,
                target_name: target_name.clone(),
                existing: existing_item,
                required_bytes: bytes,
                inner: PlanInner::Restore {
                    ctx,
                    backup_root: row.backup_root.clone(),
                    backup_id: row.backup_id.clone(),
                    backup_root_id,
                    backup_full,
                    manifest,
                    manifest_snap: disk_manifest_snap,
                    world_name: row.world_name.clone(),
                    world_full,
                    target_name,
                    target_path,
                    existing,
                },
            })
        }
    }
}

fn quick_latest(quick: &QuickTree, meta: &fs::Metadata) -> Option<u64> {
    let mut latest = system_time_ms(meta.modified().ok());
    for e in quick.values() {
        if let Some(m) = e.mtime_ms {
            latest = Some(latest.map_or(m, |cur| cur.max(m)));
        }
    }
    latest
}

pub(crate) fn plan_save(
    catalog: &SaveCatalog,
    action: SaveAction,
    prog: &Progress,
) -> Result<SavePlan, SaveError> {
    let _guard = try_lock_saves()?;
    plan_action_with(catalog, action, prog)
}

// ---------------------------------------------------------------------------
// 执行：暂存复制、发布、覆盖与回滚
// ---------------------------------------------------------------------------

type Hook = Box<dyn FnOnce(&Path)>;

#[derive(Default)]
struct Faults {
    free_bytes: Option<u64>,
    write_fail_at: Option<usize>,
    fail_manifest: bool,
    before_publish: Option<Hook>,
    after_move_old: Option<Hook>,
    before_stage_publish: Option<Hook>,
    after_publish: Option<Hook>,
}

fn free_check(root: &Path, required: u64, faults: &Faults) -> Result<(), SaveError> {
    let free = faults.free_bytes.or_else(|| crate::util::free_space(root));
    if let Some(free) = free {
        if free < required {
            return Err(SaveError::failed(format!(
                "磁盘空间不足：需要 {required} 字节，可用 {free} 字节"
            )));
        }
    }
    Ok(())
}

fn join_rel(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else if rel.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

fn create_stage(
    ctx: &ContextInfo,
    prog: &Progress,
) -> Result<(StagingGuard, fs::File), SaveError> {
    ensure_cancel(prog)?;
    for _ in 0..64 {
        ensure_cancel(prog)?;
        let path = ctx
            .game_root
            .join(format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4().simple()));
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(SaveError::failed(format!(
                    "创建暂存目录失败 {}：{e}",
                    path.display()
                )))
            }
        }
        let (handle, id, canonical) =
            open_plain_dir_locked(&path, "暂存目录").map_err(|e| match e {
                DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => SaveError::failed(m),
            })?;
        let bad = canonical.parent() != Some(ctx.root_canon.as_path())
            || ctx
                .saves_canon
                .as_ref()
                .is_some_and(|s| overlaps(&canonical, s))
            || ctx
                .instance_canon
                .as_ref()
                .is_some_and(|i| overlaps(&canonical, i))
            || ctx
                .versions_canon
                .as_ref()
                .is_some_and(|v| overlaps(&canonical, v));
        if bad {
            drop(handle);
            return Err(SaveError::failed(format!(
                "暂存目录路径异常，未按路径清理：{}",
                path.display()
            )));
        }
        return Ok((StagingGuard::new(path, canonical, id), handle));
    }
    Err(SaveError::failed("无法创建唯一的暂存目录"))
}

fn map_clone_err(e: CloneError) -> SaveError {
    match e {
        CloneError::Cancelled => SaveError::Cancelled,
        CloneError::Changed(m) => SaveError::Changed(m),
        CloneError::Failed(m) => SaveError::Failed(m),
    }
}

fn verify_stage_parent(
    guard: &StagingGuard,
    locked: &BTreeMap<String, fs::File>,
    rel: &str,
) -> Result<(), SaveError> {
    verify_locked_parent(
        &guard.path,
        &guard.canonical,
        &guard.owned,
        locked,
        rel,
    )
    .map_err(map_clone_err)
}

fn ensure_owned_dir_locked(
    guard: &mut StagingGuard,
    locked: &mut BTreeMap<String, fs::File>,
    rel: &str,
) -> Result<(u64, u64), SaveError> {
    verify_stage_parent(guard, locked, rel)?;
    let path = rel_to_path(&guard.path, rel);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let (handle, id, canonical) =
                open_plain_dir_locked(&path, "暂存目录").map_err(|e| match e {
                    DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => SaveError::failed(m),
                })?;
            let expected = canonical_child(&guard.canonical, rel);
            let held = directory_id(&handle)
                .map_err(|e| SaveError::failed(format!("确认暂存目录身份失败：{e}")))?;
            if held != id || canonical != expected || guard.owned.dirs.get(rel) != Some(&id) {
                return Err(SaveError::failed(format!(
                    "暂存目录路径异常：{}",
                    path.display()
                )));
            }
            locked.insert(rel.to_string(), handle);
            Ok(id)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&path).map_err(|e| {
                SaveError::failed(format!("创建暂存目录失败 {}：{e}", path.display()))
            })?;
            let (handle, id, canonical) =
                open_plain_dir_locked(&path, "暂存目录").map_err(|e| match e {
                    DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => SaveError::failed(m),
                })?;
            let expected = canonical_child(&guard.canonical, rel);
            let held = directory_id(&handle)
                .map_err(|e| SaveError::failed(format!("确认暂存目录身份失败：{e}")))?;
            if held != id || canonical != expected {
                return Err(SaveError::failed(format!(
                    "暂存目录路径异常：{}",
                    path.display()
                )));
            }
            guard.owned.dirs.insert(rel.to_string(), id);
            locked.insert(rel.to_string(), handle);
            Ok(id)
        }
        Err(e) => Err(SaveError::failed(format!(
            "检查暂存目录失败 {}：{e}",
            path.display()
        ))),
    }
}

fn ensure_prefix_dirs(
    guard: &mut StagingGuard,
    locked: &mut BTreeMap<String, fs::File>,
    prefix: &str,
) -> Result<(), SaveError> {
    if prefix.is_empty() {
        return Ok(());
    }
    let mut cur = String::new();
    for seg in prefix.split('/').filter(|s| !s.is_empty()) {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(seg);
        ensure_owned_dir_locked(guard, locked, &cur)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn copy_entry_to_stage(
    guard: &mut StagingGuard,
    locked: &BTreeMap<String, fs::File>,
    source_root: &Path,
    source_rel: &str,
    dest_rel: &str,
    expected: &FullNode,
    prog: &Progress,
    write_idx: usize,
    faults: &Faults,
) -> Result<(), SaveError> {
    ensure_cancel(prog)?;
    if faults.write_fail_at == Some(write_idx) {
        return Err(SaveError::failed(format!(
            "写入暂存文件失败（模拟）：{dest_rel}"
        )));
    }
    let FullKind::File {
        size: expected_size,
        sha: expected_sha,
        id: expected_id,
        links: expected_links,
    } = &expected.kind
    else {
        return Err(SaveError::failed("内部错误：文件条目类型不符"));
    };
    let (expected_size, expected_sha, expected_id, expected_links) =
        (*expected_size, *expected_sha, *expected_id, *expected_links);
    if expected_links != 1 {
        return Err(SaveError::changed(format!(
            "备份文件 {source_rel} 链接数异常，已拒绝复制"
        )));
    }
    let src = rel_to_path(source_root, source_rel);
    let (mut input, _) = open_plain_file(&src, "备份文件").map_err(|e| match e {
        FsErr::Cancelled => SaveError::Cancelled,
        FsErr::Missing(m) => SaveError::changed(m),
        FsErr::Link(m) | FsErr::Other(m) => SaveError::failed(m),
    })?;
    let in_meta = input
        .metadata()
        .map_err(|e| SaveError::failed(format!("读取备份文件失败 {}：{e}", src.display())))?;
    let (in_id, in_links) = file_identity_links(&input).map_err(|e| {
        SaveError::failed(format!("读取备份文件身份失败 {}：{e}", src.display()))
    })?;
    if in_id != expected_id || in_links != 1 || in_meta.len() != expected_size {
        return Err(SaveError::changed(format!(
            "备份文件 {} 在复制前已发生变化，请重新预览",
            src.display()
        )));
    }
    verify_stage_parent(guard, locked, dest_rel)?;
    let dst = rel_to_path(&guard.path, dest_rel);
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dst)
        .map_err(|e| SaveError::failed(format!("创建暂存文件失败 {}：{e}", dst.display())))?;
    let (out_id, out_links) = file_identity_links(&output)
        .map_err(|e| SaveError::failed(format!("读取暂存文件身份失败 {}：{e}", dst.display())))?;
    if out_links != 1 {
        return Err(SaveError::failed(format!(
            "暂存文件链接数异常：{}",
            dst.display()
        )));
    }
    guard.owned.files.insert(dest_rel.to_string(), out_id);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        ensure_cancel(prog)?;
        let n = input
            .read(&mut buf)
            .map_err(|e| SaveError::failed(format!("读取备份文件失败 {}：{e}", src.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        output
            .write_all(&buf[..n])
            .map_err(|e| map_write_err(dest_rel, &e))?;
        total = total.saturating_add(n as u64);
        prog.add_bytes(n as u64);
    }
    output
        .sync_all()
        .map_err(|e| SaveError::failed(format!("同步暂存文件失败 {}：{e}", dst.display())))?;
    let after_in = input
        .metadata()
        .map_err(|e| SaveError::failed(format!("读取备份文件失败 {}：{e}", src.display())))?;
    let (in_id2, in_links2) = file_identity_links(&input).map_err(|e| {
        SaveError::failed(format!("读取备份文件身份失败 {}：{e}", src.display()))
    })?;
    let out_meta = output
        .metadata()
        .map_err(|e| SaveError::failed(format!("检查暂存文件失败 {}：{e}", dst.display())))?;
    let (out_id2, out_links2) = file_identity_links(&output)
        .map_err(|e| SaveError::failed(format!("读取暂存文件身份失败 {}：{e}", dst.display())))?;
    drop(input);
    drop(output);
    let sha: [u8; 32] = hasher.finalize().into();
    if in_id2 != in_id || in_links2 != 1 || after_in.len() != expected_size {
        return Err(SaveError::changed(format!(
            "备份文件 {} 在复制期间发生变化，请重新预览",
            src.display()
        )));
    }
    if total != expected_size || sha != expected_sha {
        return Err(SaveError::failed(format!(
            "备份文件 {} 内容与清单摘要不一致，已拒绝",
            src.display()
        )));
    }
    if out_id2 != out_id || out_links2 != 1 || out_meta.len() != total {
        return Err(SaveError::failed(format!(
            "暂存文件身份或大小异常：{}",
            dst.display()
        )));
    }
    Ok(())
}

fn map_write_err(rel: &str, e: &std::io::Error) -> SaveError {
    let space = matches!(e.raw_os_error(), Some(39) | Some(112))
        || (cfg!(unix) && e.raw_os_error() == Some(28));
    if space {
        SaveError::failed(format!("磁盘空间不足，写入暂存文件失败（{rel}）：{e}"))
    } else {
        SaveError::failed(format!("写入暂存文件失败（{rel}）：{e}"))
    }
}

fn copy_world_to_stage(
    guard: &mut StagingGuard,
    root_handle: fs::File,
    source_root: &Path,
    source_full: &FullTree,
    prefix: &str,
    prog: &Progress,
    faults: &Faults,
) -> Result<(), SaveError> {
    let mut locked: BTreeMap<String, fs::File> = BTreeMap::new();
    locked.insert(String::new(), root_handle);
    ensure_prefix_dirs(guard, &mut locked, prefix)?;
    // 先建立全部目录，再复制文件；清单已保证路径片段安全。
    let mut dirs: Vec<&String> = source_full
        .iter()
        .filter_map(|(k, v)| matches!(&v.kind, FullKind::Dir { .. }).then_some(k))
        .collect();
    dirs.sort_by_key(|k| k.matches('/').count());
    for rel in dirs {
        let dest_rel = join_rel(prefix, rel);
        ensure_owned_dir_locked(guard, &mut locked, &dest_rel)?;
    }
    let mut write_idx = 0usize;
    let file_count = source_full
        .values()
        .filter(|n| matches!(&n.kind, FullKind::File { .. }))
        .count() as u64;
    let total_bytes = full_bytes(source_full);
    prog.files_total.fetch_add(file_count, Ordering::Relaxed);
    prog.bytes_total.fetch_add(total_bytes, Ordering::Relaxed);
    for (rel, node) in source_full {
        if let FullKind::File { .. } = &node.kind {
            let dest_rel = join_rel(prefix, rel);
            copy_entry_to_stage(
                guard,
                &locked,
                source_root,
                rel,
                &dest_rel,
                node,
                prog,
                write_idx,
                faults,
            )?;
            prog.add_done_file();
            write_idx += 1;
        }
    }
    Ok(())
}

fn content_equal(expected: &FullNode, actual: &FullNode) -> bool {
    match (&expected.kind, &actual.kind) {
        (FullKind::Dir { .. }, FullKind::Dir { .. }) => true,
        (
            FullKind::File {
                size: a,
                sha: sa,
                ..
            },
            FullKind::File {
                size: b,
                sha: sb,
                links,
                ..
            },
        ) => a == b && sa == sb && *links == 1,
        _ => false,
    }
}


fn verify_stage_subtree(
    guard: &StagingGuard,
    prefix: &str,
    expected: &FullTree,
    prog: &Progress,
) -> Result<(), SaveError> {
    let (full, root_id, canonical) = scan_full_tree(
        &guard.path,
        "暂存世界",
        Some(&guard.canonical),
        prog,
        false,
    )?;
    if canonical != guard.canonical || Some(root_id) != guard.owned.root {
        return Err(SaveError::failed("暂存目录已被替换，已停止发布"));
    }
    let mut expected_keys: BTreeSet<String> = BTreeSet::new();
    if !prefix.is_empty() {
        let mut cur = String::new();
        for seg in prefix.split('/') {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(seg);
            expected_keys.insert(cur.clone());
        }
    }
    for k in expected.keys() {
        expected_keys.insert(join_rel(prefix, k));
    }
    let actual_keys: BTreeSet<String> = full.keys().cloned().collect();
    if actual_keys != expected_keys {
        return Err(SaveError::failed(
            "暂存世界文件集与预期不一致，已停止发布",
        ));
    }
    for (key, node) in &full {
        match &node.kind {
            FullKind::Dir { id } => {
                let owned = guard.owned.dirs.get(key).map(|t| fid(*t));
                if owned != Some(*id) {
                    return Err(SaveError::failed(format!(
                        "暂存目录身份与所有权记录不一致：{key}"
                    )));
                }
            }
            FullKind::File { id, links, .. } => {
                if *links != 1 || guard.owned.files.get(key) != Some(id) {
                    return Err(SaveError::failed(format!(
                        "暂存文件身份、链接数或所有权记录不一致：{key}"
                    )));
                }
            }
        }
    }
    for (k, exp) in expected {
        let key = join_rel(prefix, k);
        let act = full
            .get(&key)
            .ok_or_else(|| SaveError::failed(format!("暂存世界缺少条目：{key}")))?;
        if !content_equal(exp, act) {
            return Err(SaveError::failed(format!(
                "暂存世界条目校验失败：{key}"
            )));
        }
    }
    Ok(())
}

fn cleanup_note(err: SaveError, residual: Option<PathBuf>) -> SaveError {
    let Some(p) = residual else {
        return err;
    };
    let note = format!("；清理失败，残留路径：{}", p.display());
    match err {
        SaveError::Cancelled => SaveError::failed(format!("已取消{note}")),
        SaveError::Changed(mut m) => {
            m.push_str(&note);
            SaveError::Changed(m)
        }
        SaveError::Busy(mut m) => {
            m.push_str(&note);
            SaveError::Busy(m)
        }
        SaveError::InvalidBackup(mut m) => {
            m.push_str(&note);
            SaveError::InvalidBackup(m)
        }
        SaveError::Failed(mut m) => {
            m.push_str(&note);
            SaveError::Failed(m)
        }
    }
}

fn write_manifest_owned(
    guard: &mut StagingGuard,
    backup_root: &Path,
    manifest: &BackupManifest,
    fail: bool,
) -> Result<(), SaveError> {
    let bytes = manifest_json_bytes(manifest).map_err(|e| SaveError::failed(e))?;
    let path = backup_root.join(MANIFEST);
    if fs::symlink_metadata(&path).is_ok() {
        return Err(SaveError::failed(format!("备份清单已存在：{}", path.display())));
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| SaveError::failed(format!("创建备份清单失败 {}：{e}", path.display())))?;
    let (id, links) = file_identity_links(&f)
        .map_err(|e| SaveError::failed(format!("读取备份清单身份失败：{e}")))?;
    if links != 1 {
        return Err(SaveError::failed("备份清单链接数异常，已拒绝"));
    }
    guard.owned.files.insert(MANIFEST.to_string(), id);
    if fail {
        return Err(SaveError::failed(format!(
            "写入备份清单失败（模拟）：{}",
            path.display()
        )));
    }
    f.write_all(&bytes)
        .map_err(|e| SaveError::failed(format!("写入备份清单失败 {}：{e}", path.display())))?;
    f.sync_all()
        .map_err(|e| SaveError::failed(format!("同步备份清单失败 {}：{e}", path.display())))?;
    Ok(())
}

fn verify_completed_backup(
    backup_root: &Path,
    backup_id: &str,
    expected: &BackupManifest,
    prog: &Progress,
) -> Result<(), SaveError> {
    let (full, _id, _canonical) =
        scan_full_tree(backup_root, "备份目录", None, prog, false)?;
    if !full.contains_key(MANIFEST) {
        return Err(SaveError::invalid(format!(
            "备份校验失败：缺少清单（{}）",
            backup_root.display()
        )));
    }
    let (bytes, _snap) = read_plain_file_with_snap(&backup_root.join(MANIFEST), "备份清单")
        .map_err(|e| match e {
            FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => {
                SaveError::invalid(format!("备份校验失败：{m}"))
            }
            FsErr::Cancelled => SaveError::Cancelled,
        })?;
    let disk: BackupManifest = serde_json::from_slice(&bytes).map_err(|e| {
        SaveError::invalid(format!("备份校验失败：清单损坏：{e}"))
    })?;
    validate_manifest_fields(&disk, backup_id)
        .map_err(|e| SaveError::invalid(format!("备份校验失败：{e}")))?;
    if &disk != expected {
        return Err(SaveError::invalid("备份校验失败：清单与写入内容不一致"));
    }
    let actual = manifest_entries_from_backup_full(&full)
        .map_err(|e| SaveError::invalid(format!("备份校验失败：{e}")))?;
    let want = manifest_entries_map(&expected.entries)
        .map_err(|e| SaveError::invalid(format!("备份校验失败：{e}")))?;
    if actual != want {
        return Err(SaveError::invalid(format!(
            "备份校验失败：{} 与清单不一致",
            backup_root.display()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_backup_with(
    ctx: ContextInfo,
    source_name: String,
    source_path: PathBuf,
    source_full: FullTree,
    source_root_id: (u64, u64),
    source_canonical: PathBuf,
    required: u64,
    prog: &Progress,
    faults: &Faults,
) -> Result<SaveOutcome, SaveError> {
    ensure_cancel(prog)?;
    let live = verify_context_pin(&ctx)?;
    // 执行前完整复核源世界并检查占用。
    check_session_lock(&source_path, "世界")?;
    let (actual_full, actual_root, actual_canon) =
        scan_full_tree(&source_path, "存档世界", Some(&source_canonical), prog, true)?;
    check_session_lock(&source_path, "世界")?;
    if actual_root != source_root_id
        || actual_canon != source_canonical
        || actual_full != source_full
    {
        return Err(SaveError::changed(format!(
            "世界 {} 在预览后发生变化，请重新预览",
            source_name
        )));
    }
    free_check(&live.game_root, required, faults)?;
    let glaze = prepare_backup_glaze(&live.game_root, true, &live.conflicts)
        .map_err(|e| SaveError::failed(e))?
        .ok_or_else(|| SaveError::failed("无法准备备份目录"))?;
    let (backup_root, backup_id, created_ms, dir_id) =
        create_unique_backup_dir(&glaze, &live.id).map_err(|e| SaveError::failed(e))?;
    let (backup_handle, held_id, backup_canon) =
        open_plain_dir_locked(&backup_root, "备份目录").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => SaveError::failed(m),
        })?;
    if held_id != dir_id || backup_canon.parent() != Some(glaze.canonical.as_path()) {
        return Err(SaveError::failed(format!(
            "备份目录路径异常，未按路径清理：{}",
            backup_root.display()
        )));
    }
    let mut guard = StagingGuard::new(backup_root.clone(), backup_canon, dir_id);
    let prefix = format!("saves/{source_name}");
    let result = (|| -> Result<SaveOutcome, SaveError> {
        copy_world_to_stage(
            &mut guard,
            backup_handle,
            &source_path,
            &source_full,
            &prefix,
            prog,
            faults,
        )?;
        verify_stage_subtree(&guard, &prefix, &source_full, prog)?;
        // 复制/校验期间源世界必须保持不变。
        check_session_lock(&source_path, "世界")?;
        let (again_full, again_root, _) =
            scan_full_tree(&source_path, "存档世界", Some(&source_canonical), prog, true)?;
        check_session_lock(&source_path, "世界")?;
        if again_root != source_root_id || again_full != source_full {
            return Err(SaveError::changed(format!(
                "世界 {} 在备份期间发生变化，请重新预览",
                source_name
            )));
        }
        verify_context_pin(&ctx)?;
        ensure_cancel(prog)?;
        // 提交段：写清单、同步并完整校验；此后不响应取消。
        let _source_lock = SessionLockGuard::acquire(&source_path, "世界")?;
        let tree = tree_from_full_world(&source_name, &source_full)?;
        let manifest = BackupManifest {
            schema: SCHEMA,
            backup_id: backup_id.clone(),
            source: live.id.clone(),
            isolated: live.isolated,
            created_ms,
            kind: "backup".into(),
            entries: entries_from_tree(&tree).map_err(|e| SaveError::invalid(e))?,
        };
        write_manifest_owned(&mut guard, &backup_root, &manifest, faults.fail_manifest)?;
        verify_completed_backup(&backup_root, &backup_id, &manifest, &Progress::default())?;
        guard.armed = false;
        Ok(SaveOutcome {
            target: backup_root.clone(),
            preserved: None,
        })
    })();
    match result {
        Ok(out) => Ok(out),
        Err(err) => {
            let residual = guard.cleanup_owned();
            Err(cleanup_note(err, residual))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_backup_plan_state(
    ctx: &ContextInfo,
    backup_root: &Path,
    backup_id: &str,
    backup_root_id: (u64, u64),
    backup_full: &FullTree,
    manifest: &BackupManifest,
    manifest_snap: &super::cloning::FileSnap,
    prog: &Progress,
) -> Result<(), SaveError> {
    let glaze = prepare_backup_glaze(&ctx.game_root, false, &ctx.conflicts)
        .map_err(|e| SaveError::failed(e))?
        .ok_or_else(|| SaveError::invalid("备份目录已不存在"))?;
    let (_, held_id, canonical) =
        open_plain_dir_locked(backup_root, "备份目录").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                SaveError::invalid(format!("备份目录无效：{m}"))
            }
        })?;
    if held_id != backup_root_id
        || canonical.parent() != Some(glaze.canonical.as_path())
        || canonical.file_name() != Some(OsStr::new(backup_id))
    {
        return Err(SaveError::invalid(format!(
            "备份目录已被替换或路径异常：{}",
            backup_root.display()
        )));
    }
    let (full, id, snap) =
        scan_backup_full(backup_root, backup_id, manifest, prog, false)?;
    if id != backup_root_id || snap != *manifest_snap || full != *backup_full {
        return Err(SaveError::invalid(format!(
            "备份内容或身份在预览后发生变化，已拒绝：{}",
            backup_root.display()
        )));
    }
    Ok(())
}

fn verify_existing_plan(
    existing: &ExistingPlan,
    ctx: &ContextInfo,
    prog: &Progress,
) -> Result<(), SaveError> {
    let expected_parent = ctx
        .saves_canon
        .as_ref()
        .ok_or_else(|| SaveError::changed("存档目录已变化，请重新预览"))?;
    if existing.canonical.parent() != Some(expected_parent.as_path())
        || existing.path != ctx.saves_path.join(&existing.name)
    {
        return Err(SaveError::changed("目标世界路径已变化，请重新预览"));
    }
    check_session_lock(&existing.path, "目标世界")?;
    let (full, root_id, canonical) =
        scan_full_tree(&existing.path, "目标世界", Some(&existing.canonical), prog, false)?;
    check_session_lock(&existing.path, "目标世界")?;
    if root_id != existing.root_id || canonical != existing.canonical || full != existing.full {
        return Err(SaveError::changed(format!(
            "目标世界 {} 在预览后发生变化，请重新预览",
            existing.name
        )));
    }
    Ok(())
}

fn casefold_name_count(saves_path: &Path, name: &str) -> Result<usize, SaveError> {
    let rd = match fs::read_dir(saves_path) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(SaveError::failed(format!(
                "读取存档目录失败 {}：{e}",
                saves_path.display()
            )))
        }
    };
    let needle = name.to_lowercase();
    let mut count = 0usize;
    for entry in rd {
        let entry = entry.map_err(|e| {
            SaveError::failed(format!("读取存档目录失败 {}：{e}", saves_path.display()))
        })?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.to_lowercase() == needle)
        {
            count += 1;
        }
    }
    Ok(count)
}

fn saves_has_name_casefold(saves_path: &Path, name: &str) -> Result<bool, SaveError> {
    let rd = match fs::read_dir(saves_path) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(SaveError::failed(format!(
                "读取存档目录失败 {}：{e}",
                saves_path.display()
            )))
        }
    };
    let needle = name.to_lowercase();
    for entry in rd {
        let entry = entry.map_err(|e| {
            SaveError::failed(format!("读取存档目录失败 {}：{e}", saves_path.display()))
        })?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.to_lowercase() == needle)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn target_path_occupied(saves_path: &Path, name: &str) -> Result<bool, SaveError> {
    if fs::symlink_metadata(saves_path.join(name)).is_ok() {
        return Ok(true);
    }
    saves_has_name_casefold(saves_path, name)
}

fn verify_context_with_saves(
    pin: &ContextInfo,
    saves_canon: &Path,
    saves_id: (u64, u64),
) -> Result<ContextInfo, SaveError> {
    let mut expected = pin.clone();
    expected.saves_canon = Some(saves_canon.to_path_buf());
    expected.saves_id = Some(saves_id);
    let cur = validate_context(&pin.game_root, &pin.id, pin.isolated, true)
        .map_err(|e| SaveError::changed(format!("操作上下文已变化：{e}")))?;
    if !same_context(&expected, &cur) {
        return Err(SaveError::changed(
            "游戏根、实例、版本文件或存档目录已发生变化，请停止提交",
        ));
    }
    Ok(cur)
}

fn lock_saves_parent(
    saves_path: &Path,
    saves_canon: &Path,
    saves_id: (u64, u64),
    expected_parent: &Path,
) -> Result<fs::File, SaveError> {
    let (handle, id, canonical) =
        open_plain_dir_locked(saves_path, "存档目录").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => SaveError::failed(m),
        })?;
    if id != saves_id
        || canonical != saves_canon
        || canonical.parent() != Some(expected_parent)
        || canonical.file_name() != Some(OsStr::new("saves"))
    {
        return Err(SaveError::changed(
            "存档目录已被替换或路径异常，已停止发布",
        ));
    }
    Ok(handle)
}

fn verify_preserved_backup_owned(
    old_guard: &StagingGuard,
    preserved_root: &Path,
    preserved_id: &str,
    manifest: &BackupManifest,
    prog: &Progress,
) -> Result<(), SaveError> {
    let (_, rid, canon) = open_plain_dir_locked(preserved_root, "保护备份目录").map_err(|e| {
        SaveError::failed(format!(
            "保护备份目录无效（{}）：{}",
            preserved_root.display(),
            map_dir_err(e)
        ))
    })?;
    if Some(rid) != old_guard.owned.root || canon != old_guard.canonical {
        return Err(SaveError::failed(format!(
            "保护备份目录身份已变化：{}",
            preserved_root.display()
        )));
    }
    let saves_dir = preserved_root.join("saves");
    let (_, sid, scanon) = open_plain_dir_locked(&saves_dir, "保护备份存档目录").map_err(|e| {
        SaveError::failed(format!(
            "保护备份存档目录无效（{}）：{}",
            saves_dir.display(),
            map_dir_err(e)
        ))
    })?;
    if old_guard.owned.dirs.get("saves") != Some(&sid)
        || scanon != canonical_child(&old_guard.canonical, "saves")
    {
        return Err(SaveError::failed(format!(
            "保护备份存档目录身份已变化：{}",
            saves_dir.display()
        )));
    }
    let manifest_path = preserved_root.join(MANIFEST);
    let (mhandle, _) = open_plain_file(&manifest_path, "保护备份清单").map_err(|e| match e {
        FsErr::Cancelled => SaveError::Cancelled,
        FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => SaveError::failed(m),
    })?;
    let (mid, mlinks) = file_identity_links(&mhandle).map_err(|e| {
        SaveError::failed(format!("读取保护备份清单身份失败：{e}"))
    })?;
    if mlinks != 1 || old_guard.owned.files.get(MANIFEST) != Some(&mid) {
        return Err(SaveError::failed(format!(
            "保护备份清单身份已变化：{}",
            manifest_path.display()
        )));
    }
    drop(mhandle);
    verify_completed_backup(preserved_root, preserved_id, manifest, prog)
}

#[allow(clippy::too_many_arguments)]
fn rollback_moved_old(
    existing: &ExistingPlan,
    live: &ContextInfo,
    saves_canon: &Path,
    saves_id: (u64, u64),
    preserved_world: &Path,
    expected_preserved_world_canon: &Path,
    preserved_root: &Path,
    target_name: &str,
    reason: SaveError,
) -> (SaveError, bool) {
    let occupied = fs::symlink_metadata(&existing.path).is_ok()
        || saves_has_name_casefold(&live.saves_path, target_name).unwrap_or(true);
    if occupied {
        let msg = format!(
            "{}；原路径已被外部占用（{}），未覆盖；原件保留在 {}（{}）",
            save_error_text(&reason),
            existing.path.display(),
            preserved_world.display(),
            preserved_root.display()
        );
        return (append_save_error(reason, msg), true);
    }
    let parent = saves_canon.parent().unwrap_or(Path::new(""));
    let parent_handle = match lock_saves_parent(&live.saves_path, saves_canon, saves_id, parent) {
        Ok(h) => h,
        Err(e) => {
            let msg = format!(
                "{}；无法确认存档父目录身份（{}），原件保留在 {}（{}）",
                save_error_text(&reason),
                save_error_text(&e),
                preserved_world.display(),
                preserved_root.display()
            );
            return (append_save_error(reason, msg), true);
        }
    };
    // 先验证被移走旧世界的目录 ID 与规范路径。
    let (probe, pid, pcanon) =
        match open_plain_dir_locked(preserved_world, "保护备份中的旧世界") {
            Ok(v) => v,
            Err(e) => {
                drop(parent_handle);
                let msg = format!(
                    "{}；无法确认原件身份（{}），原件位置：{}（{}）",
                    save_error_text(&reason),
                    map_dir_err(e),
                    preserved_world.display(),
                    preserved_root.display()
                );
                return (append_save_error(reason, msg), true);
            }
        };
    drop(probe);
    if pid != existing.root_id || pcanon.as_path() != expected_preserved_world_canon {
        drop(parent_handle);
        let msg = format!(
            "{}；原件目录身份不一致，未移回，实际位置：{}（{}）",
            save_error_text(&reason),
            preserved_world.display(),
            preserved_root.display()
        );
        return (append_save_error(reason, msg), true);
    }
    if fs::symlink_metadata(&existing.path).is_ok() {
        drop(parent_handle);
        let msg = format!(
            "{}；原路径在回滚前被占用（{}），原件保留在 {}（{}）",
            save_error_text(&reason),
            existing.path.display(),
            preserved_world.display(),
            preserved_root.display()
        );
        return (append_save_error(reason, msg), true);
    }
    let rename_result = rename_dir_no_replace(preserved_world, &existing.path);
    if let Err(e) = rename_result {
        drop(parent_handle);
        let msg = format!(
            "{}；恢复原世界失败（{e}），原件保留在 {}（{}）",
            save_error_text(&reason),
            preserved_world.display(),
            preserved_root.display()
        );
        return (append_save_error(reason, msg), true);
    }
    // 改名完成后再释放父目录保护句柄，并完整确认原件已安全归位。
    drop(parent_handle);
    let verified = open_plain_dir_locked(&existing.path, "已恢复原世界")
        .ok()
        .and_then(|(h, id, canon)| {
            let held = directory_id(&h).ok();
            drop(h);
            (held == Some(existing.root_id)
                && id == existing.root_id
                && canon == existing.canonical)
                .then_some(())
        })
        .and_then(|_| {
            let no_cancel = Progress::default();
            scan_full_tree(
                &existing.path,
                "已恢复原世界",
                Some(&existing.canonical),
                &no_cancel,
                false,
            )
            .ok()
            .and_then(|(full, root_id, canon)| {
                (root_id == existing.root_id
                    && canon == existing.canonical
                    && full == existing.full)
                    .then_some(())
            })
        });
    if verified.is_none() {
        let msg = format!(
            "{}；原世界已移回原路径但复核失败，请检查实际位置：{}",
            save_error_text(&reason),
            existing.path.display()
        );
        return (append_save_error(reason, msg), false);
    }
    let msg = format!("{}；已恢复原世界并复核", save_error_text(&reason));
    (append_save_error(reason, msg), false)
}

fn ensure_saves_for_restore(ctx: &ContextInfo) -> Result<(PathBuf, (u64, u64)), SaveError> {
    let expected_canon = if ctx.isolated {
        ctx.instance_canon
            .as_ref()
            .ok_or_else(|| SaveError::changed("实例目录已不存在"))?
            .join("saves")
    } else {
        ctx.root_canon.join("saves")
    };
    match open_plain_dir_locked(&ctx.saves_path, "存档目录") {
        Ok((_handle, id, canonical)) => {
            if canonical != expected_canon {
                return Err(SaveError::failed(format!(
                    "存档目录路径异常：{}",
                    ctx.saves_path.display()
                )));
            }
            return Ok((canonical, id));
        }
        Err(DirErr::Gone(_)) => {}
        Err(e) => return Err(SaveError::failed(map_dir_err(e))),
    }
    // 创建前再次确认父目录身份。
    let parent = ctx
        .saves_path
        .parent()
        .ok_or_else(|| SaveError::failed("存档目录父路径无效"))?;
    let (parent_handle, _, parent_canon) =
        open_plain_dir_locked(parent, "存档父目录").map_err(|e| SaveError::failed(map_dir_err(e)))?;
    let expected_parent = if ctx.isolated {
        ctx.instance_canon.as_ref().cloned()
    } else {
        Some(ctx.root_canon.clone())
    };
    if expected_parent.as_deref() != Some(parent_canon.as_path()) {
        return Err(SaveError::changed("存档父目录已变化，已停止"));
    }
    let create_result = match fs::create_dir(&ctx.saves_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(SaveError::changed("存档目录已被外部创建，请重新预览"))
        }
        Err(e) => Err(SaveError::failed(format!(
            "创建存档目录失败 {}：{e}",
            ctx.saves_path.display()
        ))),
    };
    let opened = open_plain_dir_locked(&ctx.saves_path, "存档目录")
        .map_err(|e| SaveError::failed(map_dir_err(e)));
    drop(parent_handle);
    create_result?;
    let (_, id, canonical) = opened?;
    if canonical != expected_canon {
        return Err(SaveError::failed(format!(
            "存档目录路径异常：{}",
            ctx.saves_path.display()
        )));
    }
    Ok((canonical, id))
}

#[allow(clippy::too_many_arguments)]
fn apply_restore_with(
    overwrite: bool,
    ctx: ContextInfo,
    backup_root: PathBuf,
    backup_id: String,
    backup_root_id: (u64, u64),
    backup_full: FullTree,
    manifest: BackupManifest,
    manifest_snap: super::cloning::FileSnap,
    world_name: String,
    world_full: FullTree,
    target_name: String,
    target_path: PathBuf,
    existing: Option<ExistingPlan>,
    required: u64,
    prog: &Progress,
    faults: &mut Faults,
) -> Result<SaveOutcome, SaveError> {
    ensure_cancel(prog)?;
    let live = verify_context_pin(&ctx)?;
    verify_backup_plan_state(
        &live,
        &backup_root,
        &backup_id,
        backup_root_id,
        &backup_full,
        &manifest,
        &manifest_snap,
        prog,
    )?;
    if overwrite {
        let ex = existing
            .as_ref()
            .ok_or_else(|| SaveError::changed("缺少目标世界快照，请重新预览"))?;
        verify_existing_plan(ex, &live, prog)?;
    } else if target_path_occupied(&live.saves_path, &target_name)? {
        return Err(SaveError::changed(format!(
            "副本名称已被占用，请重新预览：{target_name}"
        )));
    }
    free_check(&live.game_root, required, &*faults)?;
    let world_path = backup_root.join("saves").join(&world_name);
    let (mut stage, stage_root_handle) = create_stage(&live, prog)?;
    let body = (|| -> Result<SaveOutcome, SaveError> {
        copy_world_to_stage(
            &mut stage,
            stage_root_handle,
            &world_path,
            &world_full,
            "",
            prog,
            &*faults,
        )?;
        verify_stage_subtree(&stage, "", &world_full, prog)?;
        verify_context_pin(&ctx)?;
        verify_backup_plan_state(
            &live,
            &backup_root,
            &backup_id,
            backup_root_id,
            &backup_full,
            &manifest,
            &manifest_snap,
            prog,
        )?;
        if overwrite {
            let ex = existing.as_ref().expect("已检查");
            verify_existing_plan(ex, &live, prog)?;
        } else if target_path_occupied(&live.saves_path, &target_name)? {
            return Err(SaveError::changed(format!(
                "副本名称已被占用，请重新预览：{target_name}"
            )));
        }
        ensure_cancel(prog)?;
        // 提交段不响应取消。
        let no_cancel = Progress::default();
        if overwrite {
            apply_overwrite_commit(
                &ctx,
                &live,
                &mut stage,
                existing.as_ref().expect("已检查"),
                backup_root_id,
                &backup_full,
                &world_full,
                &manifest,
                &manifest_snap,
                &backup_root,
                &backup_id,
                &world_name,
                &target_name,
                &target_path,
                &no_cancel,
                &mut *faults,
            )
        } else {
            apply_copy_commit(
                &ctx,
                &live,
                &mut stage,
                &backup_root,
                &backup_id,
                backup_root_id,
                &backup_full,
                &world_full,
                &manifest,
                &manifest_snap,
                &target_name,
                &target_path,
                &no_cancel,
                &mut *faults,
            )
        }
    })();
    match body {
        Ok(out) => {
            stage.armed = false;
            Ok(out)
        }
        Err(err) => {
            let residual = stage.cleanup_owned();
            Err(cleanup_note(err, residual))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_copy_commit(
    pin_ctx: &ContextInfo,
    live: &ContextInfo,
    stage: &mut StagingGuard,
    backup_root: &Path,
    backup_id: &str,
    backup_root_id: (u64, u64),
    backup_full: &FullTree,
    world_full: &FullTree,
    manifest: &BackupManifest,
    manifest_snap: &super::cloning::FileSnap,
    target_name: &str,
    target_path: &Path,
    no_cancel: &Progress,
    faults: &mut Faults,
) -> Result<SaveOutcome, SaveError> {
    let (saves_canon, saves_id) = match (live.saves_canon.clone(), live.saves_id) {
        (Some(c), Some(id)) => {
            verify_context_with_saves(pin_ctx, &c, id)?;
            (c, id)
        }
        (None, None) => {
            let (c, id) = ensure_saves_for_restore(live)?;
            verify_context_with_saves(pin_ctx, &c, id)?;
            (c, id)
        }
        _ => return Err(SaveError::changed("存档目录状态异常，请重新预览")),
    };
    verify_backup_plan_state(
        live,
        backup_root,
        backup_id,
        backup_root_id,
        backup_full,
        manifest,
        manifest_snap,
        no_cancel,
    )?;
    if target_path_occupied(&live.saves_path, target_name)? {
        return Err(SaveError::changed(format!(
            "副本名称已被占用，请重新预览：{target_name}"
        )));
    }
    if let Some(h) = faults.before_publish.take() {
        h(&live.saves_path);
    }
    verify_context_with_saves(pin_ctx, &saves_canon, saves_id)?;
    verify_backup_plan_state(
        live,
        backup_root,
        backup_id,
        backup_root_id,
        backup_full,
        manifest,
        manifest_snap,
        no_cancel,
    )?;
    if target_path_occupied(&live.saves_path, target_name)? {
        return Err(SaveError::changed(format!(
            "副本名称已被占用，未覆盖，请重新预览：{target_name}"
        )));
    }
    if let Some(h) = faults.before_stage_publish.take() {
        h(&stage.path);
    }
    // 发布前按完整文件集、摘要与 guard.owned 逐项身份重验暂存世界。
    verify_stage_subtree(stage, "", world_full, no_cancel)?;
    let expected_target_canon = canonical_child(&saves_canon, target_name);
    let (stage_handle, stage_id, stage_canon) =
        open_plain_dir_locked(&stage.path, "暂存世界").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                SaveError::failed(format!("暂存世界无效：{m}"))
            }
        })?;
    if Some(stage_id) != stage.owned.root || stage_canon != stage.canonical {
        drop(stage_handle);
        return Err(SaveError::failed("暂存世界已被替换，已停止发布"));
    }
    drop(stage_handle);
    let expected_parent = saves_canon
        .parent()
        .ok_or_else(|| SaveError::changed("存档目录父路径异常"))?;
    let parent_handle =
        lock_saves_parent(&live.saves_path, &saves_canon, saves_id, expected_parent)?;
    let rename_result = rename_dir_no_replace(&stage.path, target_path);
    // 父目录保护句柄保持到改名完成。
    drop(parent_handle);
    match rename_result {
        Ok(()) => {
            stage.armed = false;
            if let Some(h) = faults.after_publish.take() {
                h(target_path);
            }
            let (_, id, canonical) =
                open_plain_dir_locked(target_path, "目标世界").map_err(|e| {
                    SaveError::failed(format!(
                        "复核已发布世界失败（{}）：{}",
                        target_path.display(),
                        map_dir_err(e)
                    ))
                })?;
            if Some(id) != stage.owned.root || canonical != expected_target_canon {
                return Err(SaveError::failed(format!(
                    "已发布世界身份复核失败：{}",
                    target_path.display()
                )));
            }
            Ok(SaveOutcome {
                target: target_path.to_path_buf(),
                preserved: None,
            })
        }
        Err(e) => {
            if target_path_occupied(&live.saves_path, target_name)?
                || fs::symlink_metadata(target_path).is_ok()
                || is_already_exists_error(&e)
            {
                Err(SaveError::changed(format!(
                    "目标路径已被占用，未覆盖，请重新预览：{}",
                    target_path.display()
                )))
            } else {
                Err(SaveError::failed(format!(
                    "发布恢复世界失败（{}）：{e}",
                    target_path.display()
                )))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_overwrite_commit(
    pin_ctx: &ContextInfo,
    live: &ContextInfo,
    stage: &mut StagingGuard,
    existing: &ExistingPlan,
    source_backup_root_id: (u64, u64),
    backup_full: &FullTree,
    world_full: &FullTree,
    manifest: &BackupManifest,
    manifest_snap: &super::cloning::FileSnap,
    source_backup_root: &Path,
    source_backup_id: &str,
    world_name: &str,
    target_name: &str,
    target_path: &Path,
    no_cancel: &Progress,
    faults: &mut Faults,
) -> Result<SaveOutcome, SaveError> {
    let (saves_canon, saves_id) = match (live.saves_canon.clone(), live.saves_id) {
        (Some(c), Some(id)) => (c, id),
        _ => return Err(SaveError::changed("存档目录不存在，请重新预览")),
    };
    verify_context_with_saves(pin_ctx, &saves_canon, saves_id)?;
    // 先完整复核源备份与现有世界，再进入占用检查与改名临界区。
    verify_backup_plan_state(
        live,
        source_backup_root,
        source_backup_id,
        source_backup_root_id,
        backup_full,
        manifest,
        manifest_snap,
        no_cancel,
    )?;
    verify_existing_plan(existing, live, no_cancel)?;

    let glaze = prepare_backup_glaze(&live.game_root, true, &live.conflicts)
        .map_err(|e| SaveError::failed(e))?
        .ok_or_else(|| SaveError::failed("无法准备备份目录"))?;
    let (preserved_root, preserved_id, created_ms, dir_id) =
        create_unique_backup_dir(&glaze, &live.id).map_err(|e| SaveError::failed(e))?;
    let (old_root_handle, held_id, preserved_canon) =
        open_plain_dir_locked(&preserved_root, "备份目录").map_err(|e| {
            SaveError::failed(map_dir_err(e))
        })?;
    if held_id != dir_id || preserved_canon.parent() != Some(glaze.canonical.as_path()) {
        drop(old_root_handle);
        return Err(SaveError::failed(format!(
            "保护备份目录路径异常，未按路径清理：{}",
            preserved_root.display()
        )));
    }
    let mut old_guard = StagingGuard::new(preserved_root.clone(), preserved_canon.clone(), dir_id);
    let mut old_locked: BTreeMap<String, fs::File> = BTreeMap::new();
    old_locked.insert(String::new(), old_root_handle);
    if let Err(e) = ensure_owned_dir_locked(&mut old_guard, &mut old_locked, "saves") {
        drop(old_locked);
        let residual = old_guard.cleanup_owned();
        return Err(cleanup_note(e, residual));
    }
    let preserved_world = preserved_root.join("saves").join(world_name);
    let expected_preserved_world_canon =
        canonical_child(&preserved_canon, &format!("saves/{world_name}"));
    let mut keep_preserved = false;

    let result = (|| -> Result<SaveOutcome, SaveError> {
        if fs::symlink_metadata(&preserved_world).is_ok() {
            return Err(SaveError::failed("保护备份位置已存在，已停止"));
        }
        // 最终占用检查与改名之间不再扫描整份备份；保留目录身份保护直到改名完成。
        let session_guard = SessionLockGuard::acquire(&existing.path, "目标世界")?;
        let expected_parent = saves_canon.parent().unwrap_or(Path::new(""));
        let saves_parent_handle =
            lock_saves_parent(&live.saves_path, &saves_canon, saves_id, expected_parent)?;
        let (existing_handle, cur_id, cur_canon) =
            open_plain_dir(&existing.path, "目标世界").map_err(|e| match e {
                DirErr::Gone(m) => SaveError::changed(format!("目标世界已变化：{m}")),
                DirErr::Link(m) | DirErr::Other(m) => SaveError::failed(m),
            })?;
        if cur_id != existing.root_id
            || cur_canon != existing.canonical
            || cur_canon.parent() != Some(saves_canon.as_path())
        {
            return Err(SaveError::changed("目标世界在提交前已被替换，请重新预览"));
        }
        if fs::symlink_metadata(&preserved_world).is_ok() {
            return Err(SaveError::failed("保护备份位置已存在，已停止"));
        }
        // Windows 无法移动仍有打开子文件的目录，即使 session.lock 允许共享删除。
        // 在无覆盖改名之前才释放已检查的字节锁；若游戏此时打开子文件，改名会失败。
        // 目录身份保护保持有效，移动后仍完整比对原世界的文件身份与摘要。
        drop(session_guard);
        if let Err(e) = rename_dir_no_replace(&existing.path, &preserved_world) {
            drop(existing_handle);
            drop(saves_parent_handle);
            let occupied = fs::symlink_metadata(&preserved_world).is_ok()
                || is_already_exists_error(&e);
            return Err(if occupied {
                SaveError::changed(format!(
                    "保护备份路径已被占用，未覆盖，原世界保留在 {}",
                    existing.path.display()
                ))
            } else {
                SaveError::failed(format!(
                    "移走旧世界失败，原世界保留在 {}：{e}",
                    existing.path.display()
                ))
            });
        }
        let held_after = directory_id(&existing_handle);
        // 旧世界已移出游戏目录：释放目录句柄，后续可安全完整校验备份。
        drop(existing_handle);
        drop(saves_parent_handle);
        if held_after.ok() != Some(existing.root_id) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                SaveError::failed("搬入保护备份后目录句柄身份不一致"),
            );
            keep_preserved = keep;
            return Err(err);
        }
        // 以下移走成功后的所有错误统一回滚，确认原件安全归位后才允许清理。
        let (_, mid, mcanon) =
            match open_plain_dir_locked(&preserved_world, "保护备份中的旧世界") {
                Ok(v) => v,
                Err(e) => {
                    let (err, keep) = rollback_moved_old(
                        existing,
                        live,
                        &saves_canon,
                        saves_id,
                        &preserved_world,
                        &expected_preserved_world_canon,
                        &preserved_root,
                        target_name,
                        SaveError::failed(format!("检查保护备份失败：{}", map_dir_err(e))),
                    );
                    keep_preserved = keep;
                    return Err(err);
                }
            };
        if mid != existing.root_id || mcanon != expected_preserved_world_canon {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                SaveError::failed("搬入保护备份后身份不一致"),
            );
            keep_preserved = keep;
            return Err(err);
        }
        let (moved_full, moved_root, _) = match scan_full_tree(
            &preserved_world,
            "保护备份中的旧世界",
            Some(&expected_preserved_world_canon),
            no_cancel,
            true,
        ) {
            Ok(v) => v,
            Err(e) => {
                let (err, keep) = rollback_moved_old(
                    existing,
                    live,
                    &saves_canon,
                    saves_id,
                    &preserved_world,
                    &expected_preserved_world_canon,
                    &preserved_root,
                    target_name,
                    SaveError::failed(format!("验证保护备份失败：{}", save_error_text(&e))),
                );
                keep_preserved = keep;
                return Err(err);
            }
        };
        if moved_root != existing.root_id || moved_full != existing.full {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                SaveError::failed("保护备份中的旧世界内容与快照不一致"),
            );
            keep_preserved = keep;
            return Err(err);
        }
        let tree = match tree_from_full_world(world_name, &existing.full) {
            Ok(t) => t,
            Err(e) => {
                let (err, keep) = rollback_moved_old(
                    existing,
                    live,
                    &saves_canon,
                    saves_id,
                    &preserved_world,
                    &expected_preserved_world_canon,
                    &preserved_root,
                    target_name,
                    e,
                );
                keep_preserved = keep;
                return Err(err);
            }
        };
        let entries = match entries_from_tree(&tree) {
            Ok(e) => e,
            Err(e) => {
                let (err, keep) = rollback_moved_old(
                    existing,
                    live,
                    &saves_canon,
                    saves_id,
                    &preserved_world,
                    &expected_preserved_world_canon,
                    &preserved_root,
                    target_name,
                    SaveError::invalid(e),
                );
                keep_preserved = keep;
                return Err(err);
            }
        };
        let old_manifest = BackupManifest {
            schema: SCHEMA,
            backup_id: preserved_id.clone(),
            source: live.id.clone(),
            isolated: live.isolated,
            created_ms,
            kind: "overwrite_preserved".into(),
            entries,
        };
        if let Err(e) = write_manifest_owned(
            &mut old_guard,
            &preserved_root,
            &old_manifest,
            faults.fail_manifest,
        ) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                e,
            );
            keep_preserved = keep;
            return Err(err);
        }
        if let Err(e) = verify_completed_backup(
            &preserved_root,
            &preserved_id,
            &old_manifest,
            no_cancel,
        ) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                e,
            );
            keep_preserved = keep;
            return Err(err);
        }
        if let Some(h) = faults.after_move_old.take() {
            h(&preserved_root);
        }
        if let Some(h) = faults.before_publish.take() {
            h(&live.saves_path);
        }
        // 钩子后复核原件备份、源备份与上下文，任一失败统一回滚。
        let preserved_world_ok =
            match open_plain_dir_locked(&preserved_world, "保护备份中的旧世界") {
                Ok((handle, id, canon)) => {
                    let held = directory_id(&handle).ok();
                    drop(handle);
                    held == Some(existing.root_id)
                        && id == existing.root_id
                        && canon == expected_preserved_world_canon
                }
                Err(_) => false,
            };
        if !preserved_world_ok {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                SaveError::failed("钩子后保护备份中的旧世界身份不一致"),
            );
            keep_preserved = keep;
            return Err(err);
        }
        if let Err(e) = verify_preserved_backup_owned(
            &old_guard,
            &preserved_root,
            &preserved_id,
            &old_manifest,
            no_cancel,
        ) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                e,
            );
            keep_preserved = keep;
            return Err(err);
        }
        if let Err(e) = verify_backup_plan_state(
            live,
            source_backup_root,
            source_backup_id,
            source_backup_root_id,
            backup_full,
            manifest,
            manifest_snap,
            no_cancel,
        ) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                e,
            );
            keep_preserved = keep;
            return Err(err);
        }
        if let Err(e) = verify_context_with_saves(pin_ctx, &saves_canon, saves_id) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                e,
            );
            keep_preserved = keep;
            return Err(err);
        }
        if fs::symlink_metadata(&existing.path).is_ok()
            || target_path_occupied(&live.saves_path, target_name).unwrap_or(true)
        {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                SaveError::changed(format!(
                    "原世界路径在发布前被外部占用（{}），未覆盖抢占者",
                    existing.path.display()
                )),
            );
            keep_preserved = keep;
            return Err(err);
        }
        if let Some(h) = faults.before_stage_publish.take() {
            h(&stage.path);
        }
        if let Err(e) = verify_stage_subtree(stage, "", world_full, no_cancel) {
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                e,
            );
            keep_preserved = keep;
            return Err(err);
        }
        let (stage_handle, stage_id, stage_canon) =
            match open_plain_dir_locked(&stage.path, "暂存世界") {
                Ok(v) => v,
                Err(e) => {
                    let (err, keep) = rollback_moved_old(
                        existing,
                        live,
                        &saves_canon,
                        saves_id,
                        &preserved_world,
                        &expected_preserved_world_canon,
                        &preserved_root,
                        target_name,
                        SaveError::failed(format!(
                            "暂存世界无效：{}",
                            map_dir_err(e)
                        )),
                    );
                    keep_preserved = keep;
                    return Err(err);
                }
            };
        if Some(stage_id) != stage.owned.root || stage_canon != stage.canonical {
            drop(stage_handle);
            let (err, keep) = rollback_moved_old(
                existing,
                live,
                &saves_canon,
                saves_id,
                &preserved_world,
                &expected_preserved_world_canon,
                &preserved_root,
                target_name,
                SaveError::failed("暂存世界已被替换，已停止发布"),
            );
            keep_preserved = keep;
            return Err(err);
        }
        drop(stage_handle);
        let expected_parent = saves_canon.parent().unwrap_or(Path::new(""));
        let parent_handle = match lock_saves_parent(
            &live.saves_path,
            &saves_canon,
            saves_id,
            expected_parent,
        ) {
            Ok(h) => h,
            Err(e) => {
                let (err, keep) = rollback_moved_old(
                    existing,
                    live,
                    &saves_canon,
                    saves_id,
                    &preserved_world,
                    &expected_preserved_world_canon,
                    &preserved_root,
                    target_name,
                    e,
                );
                keep_preserved = keep;
                return Err(err);
            }
        };
        let rename_result = rename_dir_no_replace(&stage.path, &existing.path);
        drop(parent_handle);
        match rename_result {
            Ok(()) => {
                // 发布成功立即解除旧备份清理；后续任何复核失败都不得删除保留原件。
                old_guard.armed = false;
                keep_preserved = true;
                stage.armed = false;
                if let Some(h) = faults.after_publish.take() {
                    h(&existing.path);
                }
                let expected_canon = canonical_child(&saves_canon, target_name);
                let published = open_plain_dir_locked(&existing.path, "已发布世界");
                let ok = match published {
                    Ok((_, published_id, published_canon)) => {
                        Some(published_id) == stage.owned.root
                            && published_canon == expected_canon
                    }
                    Err(_) => false,
                };
                if !ok {
                    return Err(SaveError::failed(format!(
                        "已发布世界复核失败；原件保留在 {}（{}）",
                        preserved_world.display(),
                        preserved_root.display()
                    )));
                }
                Ok(SaveOutcome {
                    target: target_path.to_path_buf(),
                    preserved: Some(preserved_root.clone()),
                })
            }
            Err(e) => {
                let occupied = fs::symlink_metadata(&existing.path).is_ok()
                    || target_path_occupied(&live.saves_path, target_name).unwrap_or(true)
                    || is_already_exists_error(&e);
                let reason = if occupied {
                    SaveError::changed(format!(
                        "原世界路径在发布前被外部占用（{}），未覆盖抢占者",
                        existing.path.display()
                    ))
                } else {
                    SaveError::failed(format!(
                        "发布恢复世界失败（{}）：{e}",
                        existing.path.display()
                    ))
                };
                let (err, keep) = rollback_moved_old(
                    existing,
                    live,
                    &saves_canon,
                    saves_id,
                    &preserved_world,
                    &expected_preserved_world_canon,
                    &preserved_root,
                    target_name,
                    reason,
                );
                keep_preserved = keep;
                Err(err)
            }
        }
    })();

    // 保护备份父链贯穿移出、发布和回滚，清理前才释放。
    drop(old_locked);
    match result {
        Ok(out) => {
            old_guard.armed = false;
            Ok(out)
        }
        Err(err) => {
            if keep_preserved {
                old_guard.armed = false;
                Err(err)
            } else {
                let residual = old_guard.cleanup_owned();
                Err(cleanup_note(err, residual))
            }
        }
    }
}

fn save_error_text(err: &SaveError) -> String {
    match err {
        SaveError::Cancelled => "已取消".into(),
        SaveError::Changed(m)
        | SaveError::Busy(m)
        | SaveError::InvalidBackup(m)
        | SaveError::Failed(m) => m.clone(),
    }
}

fn append_save_error(err: SaveError, msg: String) -> SaveError {
    match err {
        SaveError::Cancelled => SaveError::Failed(msg),
        SaveError::Changed(_) => SaveError::Changed(msg),
        SaveError::Busy(_) => SaveError::Busy(msg),
        SaveError::InvalidBackup(_) => SaveError::InvalidBackup(msg),
        SaveError::Failed(_) => SaveError::Failed(msg),
    }
}

pub(crate) fn apply_save(plan: SavePlan, prog: &Progress) -> Result<SaveOutcome, SaveError> {
    let _guard = try_lock_saves()?;
    let mut faults = Faults::default();
    apply_save_with(plan, prog, &mut faults)
}

fn apply_save_with(
    plan: SavePlan,
    prog: &Progress,
    faults: &mut Faults,
) -> Result<SaveOutcome, SaveError> {
    ensure_cancel(prog)?;
    ensure_platform_publish()?;
    match plan.inner {
        PlanInner::Backup {
            ctx,
            source_name,
            source_path,
            source_full,
            source_root_id,
            source_canonical,
        } => apply_backup_with(
            ctx,
            source_name,
            source_path,
            source_full,
            source_root_id,
            source_canonical,
            plan.required_bytes,
            prog,
            &*faults,
        ),
        PlanInner::Restore {
            ctx,
            backup_root,
            backup_id,
            backup_root_id,
            backup_full,
            manifest,
            manifest_snap,
            world_name,
            world_full,
            target_name,
            target_path,
            existing,
        } => {
            let overwrite = matches!(plan.action, SaveAction::Overwrite(_));
            apply_restore_with(
                overwrite,
                ctx,
                backup_root,
                backup_id,
                backup_root_id,
                backup_full,
                manifest,
                manifest_snap,
                world_name,
                world_full,
                target_name,
                target_path,
                existing,
                plan.required_bytes,
                prog,
                &mut *faults,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Progress;

    fn fixture(tag: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("仓库根目录")
            .join("Temp");
        fs::create_dir_all(&base).unwrap();
        let root = base.join(format!("g09-saves-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    fn make_instance(root: &Path, id: &str) -> PathBuf {
        let dir = root.join("versions").join(id);
        write(
            &dir.join(format!("{id}.json")),
            format!(r#"{{"id":"{id}"}}"#).as_bytes(),
        );
        dir
    }

    fn prog() -> Progress {
        Progress::new("存档管理")
    }

    fn serialize() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    #[test]
    fn save_types_are_send_debug() {
        let _serial = serialize();
        fn assert_send<T: Send>() {}
        assert_send::<SaveCatalog>();
        assert_send::<SavePlan>();
    }

    #[test]
    fn list_backup_restore_copy_and_independent_file_identity() {
        let _serial = serialize();
        let root = fixture("copy");
        let inst = make_instance(&root, "v1");
        let saves = inst.join("saves");
        write(&saves.join("世界/level.dat"), b"old-level");
        write(&saves.join("世界/region/r.0.0.mca"), b"region-data");
        fs::create_dir_all(saves.join("世界/空目录")).unwrap();
        write(&saves.join("散落.txt"), b"stray");
        write(&root.join("saves/共享世界/level.dat"), b"shared");

        let iso = list_saves(&root, "v1", true, &prog()).unwrap();
        let names: Vec<&str> = iso.worlds.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["世界"]);
        assert_eq!(iso.worlds[0].bytes, 20);
        assert!(iso.worlds[0].modified_ms.is_some());

        let shared = list_saves(&root, "v1", false, &prog()).unwrap();
        assert_eq!(shared.worlds.len(), 1);
        assert_eq!(shared.worlds[0].name, "共享世界");

        let plan = plan_save(&iso, SaveAction::Backup(0), &prog()).unwrap();
        assert_eq!(plan.target_name, "世界");
        assert_eq!(plan.required_bytes, 20);
        let out = apply_save(plan, &prog()).unwrap();
        assert!(out.preserved.is_none());
        assert!(out.target.join("manifest.json").is_file());
        assert_eq!(
            fs::read(out.target.join("saves/世界/level.dat")).unwrap(),
            b"old-level"
        );

        let after = list_saves(&root, "v1", true, &prog()).unwrap();
        assert_eq!(after.backups.len(), 1);
        let backup = &after.backups[0];
        assert_eq!(backup.source, "v1");
        assert!(backup.isolated);
        assert_eq!(backup.world.name, "世界");
        assert!(backup.can_overwrite);
        assert_eq!(backup.world.bytes, 20);

        let plan = plan_save(&after, SaveAction::RestoreCopy(0), &prog()).unwrap();
        assert_eq!(plan.target_name, "世界 - 副本");
        assert!(plan.existing.is_none());
        let out = apply_save(plan, &prog()).unwrap();
        assert!(out.target.ends_with("世界 - 副本"));
        assert!(out.preserved.is_none());
        assert_eq!(fs::read(out.target.join("level.dat")).unwrap(), b"old-level");
        assert!(out.target.join("空目录").is_dir());
        // 修改副本不影响源；文件身份独立。
        fs::write(out.target.join("level.dat"), b"changed-copy").unwrap();
        assert_eq!(fs::read(saves.join("世界/level.dat")).unwrap(), b"old-level");
        let src_id = {
            let f = fs::File::open(saves.join("世界/level.dat")).unwrap();
            file_identity_links(&f).unwrap().0
        };
        let copy_id = {
            let f = fs::File::open(out.target.join("level.dat")).unwrap();
            file_identity_links(&f).unwrap().0
        };
        assert_ne!(src_id, copy_id);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overwrite_keeps_original_backup_and_can_restore_it() {
        let _serial = serialize();
        let root = fixture("overwrite");
        let inst = make_instance(&root, "v1");
        let world = inst.join("saves/世界");
        write(&world.join("level.dat"), b"one");
        write(&world.join("data/nested.bin"), b"nested");

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        apply_save(p, &prog()).unwrap();
        // 当前世界被玩家继续修改。
        fs::write(world.join("level.dat"), b"two").unwrap();
        fs::write(world.join("data/nested.bin"), b"nested2").unwrap();

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        assert_eq!(p.target_name, "世界");
        assert_eq!(p.existing.as_ref().unwrap().bytes, 10);
        let out = apply_save(p, &prog()).unwrap();
        assert_eq!(out.target, world);
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"one");
        let preserved = out.preserved.expect("覆盖必须保留原件备份");
        assert!(preserved.join("manifest.json").is_file());
        assert_eq!(
            fs::read(preserved.join("saves/世界/level.dat")).unwrap(),
            b"two"
        );
        assert!(preserved.join("saves/世界/data/nested.bin").is_file());

        // 保留的原件可以被 G09 识别并再次恢复为副本。
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        assert!(cat.backups.iter().any(|b| b.world.name == "世界"));
        let idx = cat
            .backups
            .iter()
            .position(|b| b.world.bytes == 10 && b.can_overwrite)
            .expect("应看到保留备份");
        let p = plan_save(&cat, SaveAction::RestoreCopy(idx), &prog()).unwrap();
        let restored = apply_save(p, &prog()).unwrap();
        assert_eq!(fs::read(restored.target.join("level.dat")).unwrap(), b"two");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_backup_warns_and_refuses_operations() {
        let _serial = serialize();
        let root = fixture("legacy");
        let _inst = make_instance(&root, "v1");
        let backup_id = format!("v1-1700000000000-{}", uuid::Uuid::new_v4().simple());
        let root_dir = root.join("backups/Glaze").join(&backup_id);
        write(&root_dir.join("saves/世界/level.dat"), b"legacy");
        fs::create_dir_all(root.join("versions/v1/saves")).unwrap();

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        assert_eq!(cat.backups.len(), 1);
        let b = &cat.backups[0];
        assert_eq!(b.source, "v1");
        assert_eq!(b.created_ms, 1700000000000);
        assert!(b.isolated);
        assert!(!b.can_overwrite);
        assert!(cat
            .warnings
            .iter()
            .any(|w| w.contains("缺少 manifest.json") && w.replace('/', "\\").contains(&root_dir.display().to_string().replace('/', "\\"))), "{:?}", cat.warnings);
        let err = plan_save(&cat, SaveAction::RestoreCopy(0), &prog()).unwrap_err();
        assert!(matches!(err, SaveError::InvalidBackup(_)));
        assert!(!root.join("versions/v1/saves/世界 - 副本").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn session_lock_holder_blocks_backup_without_touching_lock_file() {
        let _serial = serialize();
        use std::os::windows::fs::OpenOptionsExt;
        let root = fixture("lock");
        let inst = make_instance(&root, "v1");
        let world = inst.join("saves/世界");
        write(&world.join("level.dat"), b"data");
        let lock_path = world.join("session.lock");
        fs::write(&lock_path, b"12345").unwrap();
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).share_mode(0);
        let holder = options.open(&lock_path).unwrap();
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let err = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap_err();
        assert!(matches!(err, SaveError::Busy(_)), "{err:?}");
        // 独占打开时不能再读，先释放句柄再核对锁文件未被改动。
        drop(holder);
        assert_eq!(fs::read(&lock_path).unwrap(), b"12345");
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        assert!(plan_save(&cat, SaveAction::Backup(0), &prog()).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn real_byte_lock_after_preview_blocks_apply_and_backup() {
        let _serial = serialize();
        let root = fixture("real-lock");
        let inst = make_instance(&root, "v1");
        let world = inst.join("saves/世界");
        write(&world.join("level.dat"), b"locked-data");
        fs::write(world.join("session.lock"), b"12345").unwrap();

        // 预览时未被占用，预览后由真实字节锁占用。
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let backup_plan = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        let holder = SessionLockGuard::acquire(&world, "测试占用").unwrap();
        assert!(matches!(
            apply_save(backup_plan, &prog()),
            Err(SaveError::Busy(_))
        ));
        assert_eq!(backup_dir_count(&root), 0);
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"locked-data");

        // 覆盖计划同样必须在临界区前被真实占用拦住。
        drop(holder);
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        apply_save(p, &prog()).unwrap();
        fs::write(world.join("level.dat"), b"changed").unwrap();
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let overwrite_plan = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        let holder = SessionLockGuard::acquire(&world, "测试占用").unwrap();
        let err = apply_save(overwrite_plan, &prog()).unwrap_err();
        assert!(matches!(err, SaveError::Busy(_)), "{err:?}");
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"changed");
        assert_eq!(backup_dir_count(&root), 1);
        drop(holder);
        assert!(!stage_leftover(&root));

        // Minecraft 正常退出后 session.lock 文件仍存在。不能让自己的锁阻止目录移动。
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let overwrite_plan = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        let out = apply_save(overwrite_plan, &prog()).unwrap();
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"locked-data");
        assert_eq!(fs::read(world.join("session.lock")).unwrap(), b"12345");
        let preserved = out.preserved.expect("覆盖必须保护原件");
        assert_eq!(fs::read(preserved.join("saves/世界/level.dat")).unwrap(), b"changed");
        assert_eq!(fs::read(preserved.join("saves/世界/session.lock")).unwrap(), b"12345");
        assert_eq!(backup_dir_count(&root), 2);
        assert!(!stage_leftover(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn g04_new_backup_is_listed_by_g09() {
        let _serial = serialize();
        let root = fixture("g04");
        let inst = make_instance(&root, "v1");
        write(&inst.join("saves/世界/level.dat"), b"g04-data");
        let plan = crate::mc::install::plan_delete_version(&root, "v1").unwrap();
        let backup_root = crate::mc::install::delete_version(plan)
            .unwrap()
            .expect("G04 应生成备份");
        assert!(backup_root.join("manifest.json").is_file());
        let _ = make_instance(&root, "v2");
        let cat = list_saves(&root, "v2", true, &prog()).unwrap();
        let b = cat.backups.iter().find(|b| b.source == "v1").unwrap();
        assert_eq!(b.world.name, "世界");
        assert!(b.isolated);
        assert!(!b.can_overwrite);
        assert_eq!(b.world.bytes, 8);
        let idx = cat
            .backups
            .iter()
            .position(|b| b.source == "v1")
            .unwrap();
        let p = plan_save(&cat, SaveAction::RestoreCopy(idx), &prog()).unwrap();
        let out = apply_save(p, &prog()).unwrap();
        assert!(out.target.starts_with(root.join("versions/v2/saves")));
        assert_eq!(fs::read(out.target.join("level.dat")).unwrap(), b"g04-data");
        assert!(out.preserved.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_and_invalid_index_are_safe() {
        let _serial = serialize();
        let root = fixture("cancel");
        let _inst = make_instance(&root, "v1");
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = prog();
        p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            list_saves(&root, "v1", true, &p),
            Err(SaveError::Cancelled)
        ));
        assert!(matches!(
            plan_save(&cat, SaveAction::Backup(0), &p),
            Err(SaveError::Cancelled)
        ));
        assert!(matches!(
            plan_save(&cat, SaveAction::RestoreCopy(99), &prog()),
            Err(SaveError::Changed(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    fn backup_dir_count(root: &Path) -> usize {
        match fs::read_dir(root.join("backups/Glaze")) {
            Ok(rd) => rd
                .filter_map(Result::ok)
                .filter(|e| e.path().is_dir())
                .count(),
            Err(_) => 0,
        }
    }

    fn stage_leftover(root: &Path) -> bool {
        fs::read_dir(root).unwrap().filter_map(Result::ok).any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(STAGE_PREFIX)
        })
    }

    #[test]
    fn fault_injection_rolls_back_and_keeps_preserved_path() {
        let _serial = serialize();
        let root = fixture("faults");
        let inst = make_instance(&root, "v1");
        let world = inst.join("saves/世界");
        let saves = inst.join("saves");
        write(&world.join("level.dat"), b"old");
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        // 备份写入失败不留下半成品。
        let p = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        let mut f = Faults {
            write_fail_at: Some(0),
            ..Default::default()
        };
        assert!(matches!(
            apply_save_with(p, &prog(), &mut f),
            Err(SaveError::Failed(_))
        ));
        assert_eq!(backup_dir_count(&root), 0);
        assert!(!stage_leftover(&root));

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        apply_save(p, &prog()).unwrap();
        assert_eq!(backup_dir_count(&root), 1);

        fs::write(world.join("level.dat"), b"new").unwrap();
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        let mut f = Faults {
            fail_manifest: true,
            ..Default::default()
        };
        let err = apply_save_with(p, &prog(), &mut f).unwrap_err();
        assert!(matches!(err, SaveError::Failed(_)), "{err:?}");
        // 清单失败时原世界被逆向恢复，临时保护备份被清理。
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"new");
        assert_eq!(backup_dir_count(&root), 1);
        assert!(!stage_leftover(&root));

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        let target = world.clone();
        let mut f = Faults {
            before_publish: Some(Box::new(move |_: &Path| {
                fs::create_dir_all(target.join("intruder")).unwrap();
                fs::write(target.join("intruder/marker"), b"keep").unwrap();
            })),
            ..Default::default()
        };
        let err = apply_save_with(p, &prog(), &mut f).unwrap_err();
        let text = format!("{err:?}");
        assert!(text.contains("原件保留"), "{text}");
        assert_eq!(fs::read(world.join("intruder/marker")).unwrap(), b"keep");
        assert!(!stage_leftover(&root), "回滚后暂存目录残留：{text}");
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        assert!(cat
            .backups
            .iter()
            .any(|b| b.can_overwrite && b.world.bytes == 3));

        // 副本预览后被抢占：不改名重试，不覆盖抢占者。
        let idx = cat
            .backups
            .iter()
            .position(|b| b.world.bytes == 3)
            .unwrap();
        let p = plan_save(&cat, SaveAction::RestoreCopy(idx), &prog()).unwrap();
        let occupied = saves.join(&p.target_name);
        let occupied_hook = occupied.clone();
        let mut f = Faults {
            before_publish: Some(Box::new(move |_: &Path| {
                fs::create_dir_all(&occupied_hook).unwrap();
                fs::write(occupied_hook.join("marker"), b"other").unwrap();
            })),
            ..Default::default()
        };
        let err = apply_save_with(p, &prog(), &mut f).unwrap_err();
        assert!(matches!(err, SaveError::Changed(_)), "{err:?}");
        assert_eq!(fs::read(occupied.join("marker")).unwrap(), b"other");
        assert!(!stage_leftover(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fault_stage_missing_rolls_back_and_post_publish_failure_preserves_old() {
        let _serial = serialize();
        let root = fixture("fault-stage");
        let inst = make_instance(&root, "v1");
        let saves = inst.join("saves");
        let world = saves.join("世界");
        write(&world.join("level.dat"), b"one");
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        apply_save(p, &prog()).unwrap();
        fs::write(world.join("level.dat"), b"two").unwrap();

        // 暂存目录失踪：必须回滚，原件安全归位后才清理保护备份。
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        let mut f = Faults {
            before_stage_publish: Some(Box::new(|stage_path: &Path| {
                fs::remove_dir_all(stage_path).unwrap();
            })),
            ..Default::default()
        };
        let err = apply_save_with(p, &prog(), &mut f).unwrap_err();
        assert!(format!("{err:?}").contains("已恢复原世界"), "{err:?}");
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"two");
        assert_eq!(backup_dir_count(&root), 1);
        assert!(!stage_leftover(&root));

        // 发布后复核失败：新世界已在目标路径，旧原件备份立即保留、不得清理。
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Overwrite(0), &prog()).unwrap();
        let moved_new = saves.join("已发布但被移走");
        let moved_new_hook = moved_new.clone();
        let mut f = Faults {
            after_publish: Some(Box::new(move |target: &Path| {
                fs::rename(target, &moved_new_hook).unwrap();
                fs::create_dir_all(target).unwrap();
                fs::write(target.join("marker"), b"occupied").unwrap();
            })),
            ..Default::default()
        };
        let err = apply_save_with(p, &prog(), &mut f).unwrap_err();
        let text = format!("{err:?}");
        assert!(text.contains("已发布世界复核失败"), "{text}");
        assert!(text.contains("原件保留在"), "{text}");
        assert_eq!(fs::read(world.join("marker")).unwrap(), b"occupied");
        assert!(moved_new.join("level.dat").is_file());
        assert_eq!(backup_dir_count(&root), 2);
        let mut found_preserved = false;
        for entry in fs::read_dir(root.join("backups/Glaze")).unwrap() {
            let path = entry.unwrap().path();
            let level = path.join("saves/世界/level.dat");
            if level.is_file() && fs::read(&level).unwrap() == b"two" {
                let manifest: BackupManifest =
                    serde_json::from_slice(&fs::read(path.join(MANIFEST)).unwrap()).unwrap();
                assert_eq!(manifest.kind, "overwrite_preserved");
                found_preserved = true;
            }
        }
        assert!(found_preserved, "发布后失败必须保留旧原件备份");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn damaged_manifest_and_same_length_tamper_are_rejected() {
        let _serial = serialize();
        let root = fixture("tamper");
        let inst = make_instance(&root, "v1");
        let saves = inst.join("saves");
        let world = saves.join("世界");
        write(&world.join("level.dat"), b"old-level");
        write(&saves.join("二/level.dat"), b"second-data");

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let p = plan_save(&cat, SaveAction::Backup(0), &prog()).unwrap();
        let backup_root = apply_save(p, &prog()).unwrap().target;
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let idx = cat
            .backups
            .iter()
            .position(|b| b.world.name == "世界")
            .unwrap();
        let p = plan_save(&cat, SaveAction::RestoreCopy(idx), &prog()).unwrap();
        // 预览后等长篡改备份文件：摘要校验必须拒绝，且不生成目标。
        let tampered = backup_root.join("saves/世界/level.dat");
        fs::write(&tampered, b"new-level").unwrap();
        assert_eq!(fs::metadata(&tampered).unwrap().len(), 9);
        let err = apply_save(p, &prog()).unwrap_err();
        assert!(matches!(err, SaveError::InvalidBackup(_)), "{err:?}");
        assert!(!saves.join("世界 - 副本").exists());
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"old-level");

        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let second_idx = cat
            .worlds
            .iter()
            .position(|w| w.name == "二")
            .unwrap();
        let p = plan_save(&cat, SaveAction::Backup(second_idx), &prog()).unwrap();
        apply_save(p, &prog()).unwrap();
        assert_eq!(backup_dir_count(&root), 2);

        // 清单损坏：显示警告和位置，仍能管理其他正常备份。
        fs::write(backup_root.join(MANIFEST), b"{broken").unwrap();
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        assert!(cat
            .warnings
            .iter()
            .any(|w| w.contains("清单损坏") && w.replace('/', "\\").contains(&backup_root.display().to_string().replace('/', "\\"))), "{:?}", cat.warnings);
        let bad_idx = cat
            .backups
            .iter()
            .position(|b| b.world.name == "世界")
            .unwrap();
        assert!(matches!(
            plan_save(&cat, SaveAction::RestoreCopy(bad_idx), &prog()),
            Err(SaveError::InvalidBackup(_))
        ));
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        let good_idx = cat
            .backups
            .iter()
            .position(|b| b.world.name == "二")
            .unwrap();
        let p = plan_save(&cat, SaveAction::RestoreCopy(good_idx), &prog()).unwrap();
        let out = apply_save(p, &prog()).unwrap();
        assert_eq!(fs::read(out.target.join("level.dat")).unwrap(), b"second-data");
        let _ = fs::remove_dir_all(&root);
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
        assert!(fs::symlink_metadata(link).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn real_junction_in_shared_or_backup_is_rejected() {
        let _serial = serialize();
        let root = fixture("junction");
        let inst = make_instance(&root, "v1");
        let world = inst.join("saves/世界");
        write(&world.join("level.dat"), b"junction-data");
        fs::create_dir_all(root.join("backups")).unwrap();

        // 共享 saves 本身是指向备份目录的联接点：隔离上下文必须拒绝。
        let shared = root.join("saves");
        create_junction(&shared, &root.join("backups"));
        let err = list_saves(&root, "v1", true, &prog()).unwrap_err();
        let text = format!("{err:?}");
        assert!(text.contains("共享存档") || text.contains("重叠"), "{text}");
        fs::remove_dir(&shared).unwrap();

        // 共享存档内世界是指向独立世界的联接点：反向链接检查必须拒绝。
        fs::create_dir_all(&shared).unwrap();
        let shared_link = shared.join("共享链接");
        create_junction(&shared_link, &world);
        let err = list_saves(&root, "v1", true, &prog()).unwrap_err();
        assert!(format!("{err:?}").contains("共享存档入口"), "{err:?}");
        fs::remove_dir(&shared_link).unwrap();
        fs::remove_dir(&shared).unwrap();

        // 世界内部真实联接点：列表警告且备份计划拒绝，不跟随不写入外部。
        let outside = root.join("outside");
        write(&outside.join("marker"), b"outside");
        let nested = world.join("嵌套链接");
        create_junction(&nested, &outside);
        let cat = list_saves(&root, "v1", true, &prog()).unwrap();
        assert!(cat.warnings.iter().any(|w| w.contains("联接点")));
        let idx = cat
            .worlds
            .iter()
            .position(|w| w.name == "世界")
            .unwrap();
        assert!(matches!(
            plan_save(&cat, SaveAction::Backup(idx), &prog()),
            Err(SaveError::Failed(_))
        ));
        assert_eq!(fs::read(outside.join("marker")).unwrap(), b"outside");
        fs::remove_dir(&nested).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
