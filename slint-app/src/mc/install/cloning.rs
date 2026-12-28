//! G08：克隆实例。
//!
//! `plan_clone` 只读扫描实例并生成不可变快照；`clone_version` 重新核对源、目标、
//! 父链与完整文件集后，在同卷独立暂存目录里逐块复制、校验，最后以不覆盖的目录
//! 改名一次发布。复制过程中绝不写回源目录或共享游戏目录。

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use super::validate_name;
use crate::net::Progress;

pub(crate) mod upgrade;

const GROUP_KEYS: [&str; 6] = [
    "mods",
    "config",
    "resourcepacks",
    "shaderpacks",
    "saves",
    "screenshots",
];
const STAGE_PREFIX: &str = ".glaze-clone-";
const COPY_CHUNK: usize = 64 * 1024;
const RECONFIRM: &str = "克隆计划已过期：源实例或目标发生变化，请重新预览";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloneItem {
    pub key: String,
    pub label: String,
    pub files: u64,
    pub bytes: u64,
    pub selected: bool,
}

#[derive(Debug)]
pub(crate) struct ClonePlan {
    game_root: PathBuf,
    source: String,
    target: String,
    isolated: bool,
    required_bytes: u64,
    items: Vec<CloneItem>,
    warnings: Vec<String>,
    snap: Snapshot,
}

impl ClonePlan {
    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    pub(crate) fn target(&self) -> &str {
        &self.target
    }

    pub(crate) fn game_root(&self) -> &Path {
        &self.game_root
    }

    pub(crate) fn isolated(&self) -> bool {
        self.isolated
    }

    pub(crate) fn required_bytes(&self) -> u64 {
        self.required_bytes
    }

    pub(crate) fn items(&self) -> &[CloneItem] {
        &self.items
    }

    pub(crate) fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CloneError {
    Cancelled,
    Changed(String),
    Failed(String),
}

fn failed(msg: impl Into<String>) -> CloneError {
    CloneError::Failed(msg.into())
}

fn changed(msg: impl Into<String>) -> CloneError {
    CloneError::Changed(msg.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileId {
    pub(super) volume: u64,
    pub(super) index: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileSnap {
    pub(super) size: u64,
    pub(super) sha: [u8; 32],
    pub(super) id: FileId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TreeEntry {
    Dir,
    File(FileSnap),
}

#[derive(Debug)]
struct DirRef {
    path: PathBuf,
    canonical: PathBuf,
    id: (u64, u64),
    handle: fs::File,
}

#[derive(Debug)]
pub(super) enum DirErr {
    Link(String),
    Gone(String),
    Other(String),
}

impl DirRef {
    fn open(path: &Path, what: &str) -> Result<Self, String> {
        match open_plain_dir(path, what) {
            Ok((handle, id, canonical)) => Ok(Self {
                path: path.to_path_buf(),
                canonical,
                id,
                handle,
            }),
            Err(DirErr::Link(m)) | Err(DirErr::Gone(m)) | Err(DirErr::Other(m)) => Err(m),
        }
    }

    fn verify(&self, what: &str) -> Result<(), CloneError> {
        let held = directory_id(&self.handle)
            .map_err(|e| failed(format!("无法确认{what}身份 {}：{e}", self.path.display())))?;
        if held != self.id {
            return Err(changed(format!("{RECONFIRM}（{what}已替换）")));
        }
        match open_plain_dir(&self.path, what) {
            Ok((_, id, canonical)) => {
                if id == self.id && canonical == self.canonical {
                    Ok(())
                } else {
                    Err(changed(format!("{RECONFIRM}（{what}已替换）")))
                }
            }
            Err(DirErr::Link(m)) => Err(failed(m)),
            Err(DirErr::Gone(_)) | Err(DirErr::Other(_)) => {
                Err(changed(format!("{RECONFIRM}（{what}已变化）")))
            }
        }
    }
}

#[derive(Debug)]
struct InputSnap {
    path: PathBuf,
    snap: FileSnap,
    what: &'static str,
}

#[derive(Debug)]
enum FileSource {
    Copy { path: PathBuf, snap: FileSnap },
    Bytes(Vec<u8>),
}

#[derive(Debug)]
struct OutFile {
    rel: String,
    group: Option<&'static str>,
    source: FileSource,
    size: u64,
    sha: [u8; 32],
    in_tree: bool,
}

#[derive(Debug)]
struct OutDir {
    rel: String,
    group: Option<&'static str>,
}

#[derive(Debug)]
struct DirTreeSnap {
    group: Option<&'static str>,
    root_rel: String,
    dir: DirRef,
    entries: BTreeMap<String, TreeEntry>,
}

#[derive(Debug)]
struct Snapshot {
    root_canon: PathBuf,
    versions_path: PathBuf,
    versions_canon: PathBuf,
    source_path: PathBuf,
    dir_refs: Vec<DirRef>,
    inputs: Vec<InputSnap>,
    outputs: Vec<OutFile>,
    dirs: Vec<OutDir>,
    trees: Vec<DirTreeSnap>,
    top_entries: Vec<(String, bool)>,
    glaze_entries: Option<Vec<(String, bool)>>,
    pcl_entries: Option<Vec<(String, bool)>>,
}

impl Snapshot {
    fn root_ref(&self) -> &DirRef {
        &self.dir_refs[0]
    }

    fn versions_ref(&self) -> &DirRef {
        &self.dir_refs[1]
    }
}

struct PendingCopy {
    rel: String,
    group: Option<&'static str>,
    path: PathBuf,
    size: u64,
    what: &'static str,
}

struct TreeMeta {
    dirs: Vec<String>,
    files: Vec<(String, u64)>,
}

struct PendingTree {
    group: Option<&'static str>,
    root_rel: String,
    root_path: PathBuf,
    dir: DirRef,
    meta: TreeMeta,
}

struct ChainNode {
    id: String,
    value: Value,
}

pub(super) fn is_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
pub(super) fn file_identity_links(file: &fs::File) -> std::io::Result<(FileId, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file 在调用期间持有有效句柄，成功时系统完整填充信息结构。
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        FileId {
            volume: u64::from(info.dwVolumeSerialNumber),
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        },
        info.nNumberOfLinks,
    ))
}

#[cfg(unix)]
pub(super) fn file_identity_links(file: &fs::File) -> std::io::Result<(FileId, u32)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((
        FileId {
            volume: m.dev(),
            index: m.ino(),
        },
        m.nlink() as u32,
    ))
}

pub(super) fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
    let (id, _) = file_identity_links(file)?;
    Ok((id.volume, id.index))
}

pub(super) fn open_plain_dir(
    path: &Path,
    what: &str,
) -> Result<(fs::File, (u64, u64), PathBuf), DirErr> {
    open_plain_dir_mode(path, what, true)
}

pub(super) fn open_plain_dir_locked(
    path: &Path,
    what: &str,
) -> Result<(fs::File, (u64, u64), PathBuf), DirErr> {
    open_plain_dir_mode(path, what, false)
}

fn open_plain_dir_mode(
    path: &Path,
    what: &str,
    allow_delete: bool,
) -> Result<(fs::File, (u64, u64), PathBuf), DirErr> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DirErr::Gone(format!("找不到{what}：{}", path.display())))
        }
        Err(e) => return Err(DirErr::Other(format!("检查{what}失败 {}：{e}", path.display()))),
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(DirErr::Link(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(DirErr::Other(format!(
            "{what} {} 不是目录",
            path.display()
        )));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        let mut share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        if allow_delete {
            share |= FILE_SHARE_DELETE;
        }
        options.share_mode(share);
    }
    #[cfg(not(windows))]
    let _ = allow_delete;
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DirErr::Gone(format!("找不到{what}：{}", path.display())))
        }
        Err(e) => return Err(DirErr::Other(format!("打开{what}失败 {}：{e}", path.display()))),
    };
    let meta2 = file
        .metadata()
        .map_err(|e| DirErr::Other(format!("检查{what}失败 {}：{e}", path.display())))?;
    if is_reparse(&meta2) {
        return Err(DirErr::Link(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        )));
    }
    if !meta2.is_dir() {
        return Err(DirErr::Other(format!(
            "{what} {} 不是目录",
            path.display()
        )));
    }
    let id = directory_id(&file)
        .map_err(|e| DirErr::Other(format!("无法确认{what}身份 {}：{e}", path.display())))?;
    let canonical = match fs::canonicalize(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DirErr::Gone(format!("找不到{what}：{}", path.display())))
        }
        Err(e) => {
            return Err(DirErr::Other(format!(
                "无法解析{what}路径 {}：{e}",
                path.display()
            )))
        }
    };
    Ok((file, id, canonical))
}

#[derive(Debug)]
pub(super) enum FsErr {
    Link(String),
    Missing(String),
    Other(String),
    Cancelled,
}

pub(super) fn open_plain_file(path: &Path, what: &str) -> Result<(fs::File, u64), FsErr> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FsErr::Missing(format!(
                "找不到{what}：{}",
                path.display()
            )))
        }
        Err(e) => return Err(FsErr::Other(format!("检查{what}失败 {}：{e}", path.display()))),
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(FsErr::Link(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(FsErr::Other(format!(
            "{what} {} 不是普通文件",
            path.display()
        )));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FsErr::Missing(format!(
                "找不到{what}：{}",
                path.display()
            )))
        }
        Err(e) => return Err(FsErr::Other(format!("打开{what}失败 {}：{e}", path.display()))),
    };
    let meta2 = file
        .metadata()
        .map_err(|e| FsErr::Other(format!("检查{what}失败 {}：{e}", path.display())))?;
    if is_reparse(&meta2) {
        return Err(FsErr::Link(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        )));
    }
    if !meta2.is_file() {
        return Err(FsErr::Other(format!(
            "{what} {} 不是普通文件",
            path.display()
        )));
    }
    Ok((file, meta2.len()))
}

pub(super) fn read_plain_file_with_snap(
    path: &Path,
    what: &str,
) -> Result<(Vec<u8>, FileSnap), FsErr> {
    let (mut file, _) = open_plain_file(path, what)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|e| FsErr::Other(format!("读取{what}失败 {}：{e}", path.display())))?;
    let (id, _) = file_identity_links(&file)
        .map_err(|e| FsErr::Other(format!("读取{what}身份失败 {}：{e}", path.display())))?;
    let snap = FileSnap {
        size: buf.len() as u64,
        sha: sha256_bytes(&buf),
        id,
    };
    Ok((buf, snap))
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn snapshot_plain_full(
    path: &Path,
    what: &str,
    prog: &Progress,
    track: bool,
) -> Result<(FileSnap, u32), FsErr> {
    if prog.cancelled() {
        return Err(FsErr::Cancelled);
    }
    let (mut file, _) = open_plain_file(path, what)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; COPY_CHUNK];
    let mut total = 0u64;
    loop {
        if prog.cancelled() {
            return Err(FsErr::Cancelled);
        }
        let n = file
            .read(&mut buf)
            .map_err(|e| FsErr::Other(format!("读取{what}失败 {}：{e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
        if track {
            prog.add_bytes(n as u64);
        }
    }
    let sha: [u8; 32] = hasher.finalize().into();
    let (id, links) = file_identity_links(&file)
        .map_err(|e| FsErr::Other(format!("读取{what}身份失败 {}：{e}", path.display())))?;
    Ok((
        FileSnap {
            size: total,
            sha,
            id,
        },
        links,
    ))
}

fn snapshot_plain(
    path: &Path,
    what: &str,
    prog: &Progress,
    track: bool,
) -> Result<FileSnap, FsErr> {
    snapshot_plain_full(path, what, prog, track).map(|(snap, _)| snap)
}

fn map_plan_fs(err: FsErr) -> CloneError {
    match err {
        FsErr::Cancelled => CloneError::Cancelled,
        FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => failed(m),
    }
}

fn map_verify_fs(err: FsErr, what: &str) -> CloneError {
    match err {
        FsErr::Cancelled => CloneError::Cancelled,
        FsErr::Link(m) => failed(m),
        FsErr::Missing(_) => changed(format!("{RECONFIRM}（{what}缺失）")),
        FsErr::Other(m) => failed(m),
    }
}

fn snapshot_plain_verify(
    path: &Path,
    what: &str,
    prog: &Progress,
) -> Result<FileSnap, CloneError> {
    snapshot_plain(path, what, prog, false).map_err(|e| map_verify_fs(e, what))
}

fn verify_file_snap(
    path: &Path,
    expected: &FileSnap,
    what: &str,
    prog: &Progress,
) -> Result<(), CloneError> {
    let actual = snapshot_plain_verify(path, what, prog)?;
    if &actual != expected {
        return Err(changed(format!(
            "{RECONFIRM}（{what} {} 内容已变化）",
            path.display()
        )));
    }
    Ok(())
}

fn safe_component(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '\0'])
    {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_)))
        && comps.next().is_none()
        && Path::new(name).file_name() == Some(OsStr::new(name))
}

fn validate_source_name(name: &str) -> Result<(), String> {
    if !safe_component(name) {
        return Err(format!("源实例名无效：{name}"));
    }
    Ok(())
}

fn validate_target_name(name: &str) -> Result<(), String> {
    if !safe_component(name) {
        return Err(format!("目标实例名无效：{name}"));
    }
    if name != name.trim() {
        return Err("目标实例名不能包含首尾空白".into());
    }
    validate_name(name)?;
    crate::mc::modpack::missing::validate_segment(name)?;
    Ok(())
}

fn absolute_root(game_root: &Path) -> Result<PathBuf, String> {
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

fn check_target_available_plan(versions: &Path, target: &str) -> Result<(), String> {
    let target_lower = target.to_lowercase();
    let rd = fs::read_dir(versions)
        .map_err(|e| format!("读取版本目录失败 {}：{e}", versions.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("读取版本目录失败 {}：{e}", versions.display()))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.to_lowercase() == target_lower {
            return Err(format!("已经存在同名版本：{name}"));
        }
    }
    let target_path = versions.join(target);
    match fs::symlink_metadata(&target_path) {
        Ok(_) => Err(format!("目标路径已存在：{}", target_path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "无法检查目标路径 {}：{e}",
            target_path.display()
        )),
    }
}

pub(super) fn rel_to_path(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel.split('/') {
        out.push(seg);
    }
    out
}

fn validate_rel_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
}

fn list_entries_raw(dir: &Path) -> Result<Vec<(String, bool)>, FsErr> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FsErr::Missing(format!("找不到目录：{}", dir.display())))
        }
        Err(e) => return Err(FsErr::Other(format!("检查目录失败 {}：{e}", dir.display()))),
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(FsErr::Link(format!(
            "目录 {} 是符号链接或联接点，已拒绝",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(FsErr::Other(format!("路径 {} 不是目录", dir.display())));
    }
    let rd = fs::read_dir(dir).map_err(|e| FsErr::Other(format!("读取目录失败 {}：{e}", dir.display())))?;
    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| FsErr::Other(format!("读取目录失败 {}：{e}", dir.display())))?;
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| FsErr::Other(format!("目录包含无法识别的文件名：{}", dir.display())))?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(FsErr::Missing(format!("条目已消失：{}", path.display())))
            }
            Err(e) => return Err(FsErr::Other(format!("检查条目失败 {}：{e}", path.display()))),
        };
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(FsErr::Link(format!(
                "目录包含符号链接或联接点，已拒绝：{}",
                path.display()
            )));
        }
        if meta.is_dir() {
            entries.push((name, true));
        } else if meta.is_file() {
            entries.push((name, false));
        } else {
            return Err(FsErr::Other(format!("不支持的条目类型：{}", path.display())));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn list_entries_plan(
    dir: &Path,
    what: &str,
    prog: &Progress,
) -> Result<Vec<(String, bool)>, CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    list_entries_raw(dir).map_err(|e| match e {
        FsErr::Cancelled => CloneError::Cancelled,
        FsErr::Link(m) | FsErr::Missing(m) | FsErr::Other(m) => {
            failed(format!("{what}：{m}"))
        }
    })
}

fn walk_meta(
    dir: &Path,
    rel: &str,
    out: &mut TreeMeta,
    what: &str,
    prog: &Progress,
) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let rd = fs::read_dir(dir)
        .map_err(|e| failed(format!("读取{what}失败 {}：{e}", dir.display())))?;
    let mut entries = Vec::new();
    for entry in rd {
        let entry =
            entry.map_err(|e| failed(format!("读取{what}失败 {}：{e}", dir.display())))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let os_name = entry.file_name();
        let name = os_name
            .to_str()
            .ok_or_else(|| failed(format!("{what}包含无法识别的文件名：{}", entry.path().display())))?;
        if !validate_rel_name(name) {
            return Err(failed(format!(
                "{what}包含非法文件名：{}",
                entry.path().display()
            )));
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| failed(format!("检查{what}条目失败 {}：{e}", path.display())))?;
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(failed(format!(
                "{what}包含符号链接或联接点，已拒绝：{}",
                path.display()
            )));
        }
        let child_rel = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        if meta.is_dir() {
            out.dirs.push(child_rel.clone());
            walk_meta(&path, &child_rel, out, what, prog)?;
        } else if meta.is_file() {
            out.files.push((child_rel, meta.len()));
        } else {
            return Err(failed(format!(
                "{what}包含不支持的条目类型：{}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn scan_tree_meta(root: &Path, what: &str, prog: &Progress) -> Result<TreeMeta, CloneError> {
    let mut meta = TreeMeta {
        dirs: Vec::new(),
        files: Vec::new(),
    };
    walk_meta(root, "", &mut meta, what, prog)?;
    meta.dirs.sort();
    meta.files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(meta)
}

fn optional_plain_dir_ref(path: &Path, what: &str) -> Result<Option<DirRef>, CloneError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(format!("检查{what}失败 {}：{e}", path.display()))),
        Ok(meta) => {
            if is_reparse(&meta) || meta.file_type().is_symlink() {
                return Err(failed(format!(
                    "{what} {} 是符号链接或联接点，已拒绝",
                    path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(failed(format!("{what} {} 不是目录", path.display())));
            }
            DirRef::open(path, what).map(Some).map_err(failed)
        }
    }
}

fn optional_plain_file_info(path: &Path, what: &str) -> Result<Option<u64>, CloneError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(format!("检查{what}失败 {}：{e}", path.display()))),
        Ok(meta) => {
            if is_reparse(&meta) || meta.file_type().is_symlink() {
                return Err(failed(format!(
                    "{what} {} 是符号链接或联接点，已拒绝",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(failed(format!(
                    "{what} {} 不是普通文件",
                    path.display()
                )));
            }
            Ok(Some(meta.len()))
        }
    }
}

fn prepare_dir_tree(
    root_path: &Path,
    root_rel: &str,
    group: Option<&'static str>,
    what: &str,
    prog: &Progress,
    dirs: &mut Vec<OutDir>,
    pending_trees: &mut Vec<PendingTree>,
) -> Result<bool, CloneError> {
    let Some(dir) = optional_plain_dir_ref(root_path, what)? else {
        return Ok(false);
    };
    let meta = scan_tree_meta(root_path, what, prog)?;
    dirs.push(OutDir {
        rel: root_rel.to_string(),
        group,
    });
    for d in &meta.dirs {
        dirs.push(OutDir {
            rel: format!("{root_rel}/{d}"),
            group,
        });
    }
    pending_trees.push(PendingTree {
        group,
        root_rel: root_rel.to_string(),
        root_path: root_path.to_path_buf(),
        dir,
        meta,
    });
    Ok(true)
}

fn push_generated(
    outputs: &mut Vec<OutFile>,
    rel: String,
    group: Option<&'static str>,
    bytes: Vec<u8>,
) {
    let sha = sha256_bytes(&bytes);
    let size = bytes.len() as u64;
    outputs.push(OutFile {
        rel,
        group,
        source: FileSource::Bytes(bytes),
        size,
        sha,
        in_tree: false,
    });
}

fn extract_inherits(value: &Value) -> Result<Option<String>, CloneError> {
    match value.get("inheritsFrom") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(failed("版本 JSON 的 inheritsFrom 字段无效")),
    }
}

fn push_mc_candidate(candidates: &mut Vec<String>, s: &str) {
    let t = s.trim();
    if !t.is_empty() {
        candidates.push(t.to_string());
    }
}

fn resolve_mc_version(
    source_value: &Value,
    chain: &[ChainNode],
    manifest: Option<&Value>,
) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(s) = source_value.get("clientVersion").and_then(Value::as_str) {
        push_mc_candidate(&mut candidates, s);
    }
    if chain.len() > 1 {
        for node in chain.iter().skip(1).rev() {
            if let Some(s) = node.value.get("clientVersion").and_then(Value::as_str) {
                push_mc_candidate(&mut candidates, s);
            }
            if let Some(s) = node.value.get("id").and_then(Value::as_str) {
                push_mc_candidate(&mut candidates, s);
            }
        }
        if let Some(s) = source_value.get("inheritsFrom").and_then(Value::as_str) {
            push_mc_candidate(&mut candidates, s);
        }
    }
    if let Some(s) = manifest
        .and_then(|m| m.get("mc_version"))
        .and_then(Value::as_str)
    {
        push_mc_candidate(&mut candidates, s);
    }
    if let Some(s) = source_value.get("id").and_then(Value::as_str) {
        push_mc_candidate(&mut candidates, s);
    }
    candidates.into_iter().next()
}

fn name_eq_ci(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn rewrite_manifest_path(path: &str, old: &str, new: &str, chosen_jar_id: &str) -> String {
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    if parts.len() < 3 || !name_eq_ci(parts[0], "versions") {
        return path.to_string();
    }
    let old_dir = parts[1];
    let file_name = parts[2];
    let is_self = name_eq_ci(old_dir, old);
    let is_chosen_jar = name_eq_ci(old_dir, chosen_jar_id);
    if !is_self && !is_chosen_jar {
        return path.to_string();
    }
    let jar_name = format!("{old_dir}.jar");
    if name_eq_ci(file_name, &jar_name) {
        let mut parts: Vec<String> = parts.iter().map(|s| s.to_string()).collect();
        parts[1] = new.to_string();
        parts[2] = format!("{new}.jar");
        return parts.join("/");
    }
    let json_name = format!("{old_dir}.json");
    if is_self && name_eq_ci(file_name, &json_name) {
        let mut parts: Vec<String> = parts.iter().map(|s| s.to_string()).collect();
        parts[1] = new.to_string();
        parts[2] = format!("{new}.json");
        return parts.join("/");
    }
    path.to_string()
}

fn rewrite_manifest(
    value: &mut Value,
    source: &str,
    target: &str,
    resolved_mc: &str,
    chosen_jar_id: &str,
) -> Result<(), String> {
    let Some(obj) = value.as_object_mut() else {
        return Err("安装清单格式无效".into());
    };
    if let Some(files_val) = obj.get_mut("files") {
        match files_val.as_array_mut() {
            Some(files) => {
                for file in files {
                    if let Some(item) = file.as_object_mut() {
                        if let Some(p) = item.get("path").and_then(Value::as_str) {
                            let rewritten =
                                rewrite_manifest_path(p, source, target, chosen_jar_id);
                            item.insert("path".to_string(), Value::String(rewritten));
                        }
                    }
                }
            }
            None => return Err("安装清单 files 字段格式无效".into()),
        }
    }
    obj.insert("schema".to_string(), Value::Number(1.into()));
    let mc_missing = obj
        .get("mc_version")
        .and_then(Value::as_str)
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if mc_missing {
        obj.insert(
            "mc_version".to_string(),
            Value::String(resolved_mc.to_string()),
        );
    }
    Ok(())
}

pub(crate) fn plan_clone(
    game_root: &Path,
    source: &str,
    target: &str,
    isolated: bool,
    prog: &Progress,
) -> Result<ClonePlan, CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let source = source.to_string();
    let target = target.to_string();
    validate_source_name(&source).map_err(failed)?;
    validate_target_name(&target).map_err(failed)?;
    let game_root = absolute_root(game_root).map_err(failed)?;
    prog.set_label("读取实例信息");

    let root_dir = DirRef::open(&game_root, "游戏目录").map_err(failed)?;
    let versions_path = game_root.join("versions");
    let versions_dir = DirRef::open(&versions_path, "版本目录").map_err(failed)?;
    let root_canon = root_dir.canonical.clone();
    let versions_canon = versions_dir.canonical.clone();
    if versions_canon.parent() != Some(root_canon.as_path())
        || versions_canon.file_name() != Some(OsStr::new("versions"))
    {
        return Err(failed(format!("版本目录路径异常：{}", versions_path.display())));
    }

    let source_path = versions_path.join(&source);
    let source_dir = DirRef::open(&source_path, "源实例目录")
        .map_err(|e| failed(format!("找不到源实例 {source}：{e}")))?;
    let source_canon = source_dir.canonical.clone();
    if source_canon.parent() != Some(versions_canon.as_path())
        || source_canon.file_name() != Some(OsStr::new(source.as_str()))
    {
        return Err(failed(format!(
            "源实例目录路径异常：{}",
            source_path.display()
        )));
    }
    check_target_available_plan(&versions_path, &target).map_err(failed)?;

    match crate::mc::mods::batch::has_unfinished_transaction(&source_path) {
        Ok(true) => {
            return Err(failed(
                "该实例存在未完成的 Mod 批量更新事务，请先恢复后再克隆",
            ))
        }
        Ok(false) => {}
        Err(e) => {
            return Err(failed(format!(
                "无法检查 Mod 批量事务，请先恢复后再克隆：{e}"
            )))
        }
    }

    let mut outputs: Vec<OutFile> = Vec::new();
    let mut pending_files: Vec<PendingCopy> = Vec::new();
    let mut pending_trees: Vec<PendingTree> = Vec::new();
    let mut dir_refs: Vec<DirRef> = vec![root_dir, versions_dir, source_dir];
    let mut inputs: Vec<InputSnap> = Vec::new();
    let mut dirs: Vec<OutDir> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut group_exists = [false; 6];
    if !isolated {
        warnings.push(
            "共享目录模式：Mod、配置、存档、资源包、光影与截图仍共用游戏目录，游戏内修改会彼此影响；本次只复制版本私有的 JSON、JAR 与公共元数据。"
                .to_string(),
        );
    }

    // ---- 版本 JSON 与继承链 ----
    let source_json_path = source_path.join(format!("{source}.json"));
    let (source_bytes, source_json_snap) =
        read_plain_file_with_snap(&source_json_path, "版本文件").map_err(map_plan_fs)?;
    let source_value: Value = serde_json::from_slice(&source_bytes)
        .map_err(|e| failed(format!("解析版本 JSON 失败：{e}")))?;
    if !source_value.is_object() {
        return Err(failed("版本 JSON 格式无效：顶层不是对象"));
    }
    inputs.push(InputSnap {
        path: source_json_path,
        snap: source_json_snap,
        what: "版本文件",
    });
    let mut chain: Vec<ChainNode> = vec![ChainNode {
        id: source.clone(),
        value: source_value.clone(),
    }];
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(source.to_lowercase());
    let mut current_value = source_value.clone();
    loop {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let Some(parent_id) = extract_inherits(&current_value)? else {
            break;
        };
        if chain.len() > 128 {
            return Err(failed("版本继承层数过多，已拒绝克隆"));
        }
        if !safe_component(&parent_id) {
            return Err(failed(format!("版本继承路径无效：{parent_id}")));
        }
        if let Err(e) = crate::mc::modpack::missing::validate_segment(&parent_id) {
            return Err(failed(format!("版本继承路径无效（{parent_id}）：{e}")));
        }
        if !visited.insert(parent_id.to_lowercase()) {
            return Err(failed(format!("版本继承存在循环：{parent_id}")));
        }
        let parent_path = versions_path.join(&parent_id);
        let parent_dir = DirRef::open(&parent_path, "继承父版本目录")
            .map_err(|e| failed(format!("继承的父版本缺失或无效 {parent_id}：{e}")))?;
        if parent_dir.canonical.parent() != Some(versions_canon.as_path())
            || parent_dir.canonical.file_name() != Some(OsStr::new(parent_id.as_str()))
        {
            return Err(failed(format!("继承父版本路径异常：{}", parent_path.display())));
        }
        dir_refs.push(parent_dir);
        let parent_json_path = parent_path.join(format!("{parent_id}.json"));
        let (parent_bytes, snap) =
            read_plain_file_with_snap(&parent_json_path, "继承父版本文件")
                .map_err(map_plan_fs)?;
        let parent_value: Value = serde_json::from_slice(&parent_bytes)
            .map_err(|e| failed(format!("解析继承父版本 {parent_id} 失败：{e}")))?;
        if !parent_value.is_object() {
            return Err(failed(format!("继承父版本 {parent_id} 的 JSON 无效")));
        }
        inputs.push(InputSnap {
            path: parent_json_path,
            snap,
            what: "继承父版本文件",
        });
        chain.push(ChainNode {
            id: parent_id,
            value: parent_value.clone(),
        });
        current_value = parent_value;
    }
    let is_thin = chain.len() > 1;

    // ---- glaze / PCL 目录与安装清单 ----
    let glaze_path = source_path.join("glaze");
    let glaze_ref = optional_plain_dir_ref(&glaze_path, "glaze 目录")?;
    let glaze_exists = glaze_ref.is_some();
    if let Some(r) = glaze_ref {
        dir_refs.push(r);
    }
    let glaze_entries = if glaze_exists {
        Some(list_entries_plan(&glaze_path, "glaze 目录", prog)?)
    } else {
        None
    };

    let manifest_path = glaze_path.join("install.json");
    let manifest_exists = if glaze_exists {
        optional_plain_file_info(&manifest_path, "安装清单")?.is_some()
    } else {
        false
    };
    let mut manifest_value: Option<Value> = None;
    if manifest_exists {
        let (raw, snap) =
            read_plain_file_with_snap(&manifest_path, "安装清单").map_err(map_plan_fs)?;
        let val: Value = serde_json::from_slice(&raw)
            .map_err(|e| failed(format!("解析安装清单失败：{e}")))?;
        if !val.is_object() {
            return Err(failed("安装清单格式无效"));
        }
        inputs.push(InputSnap {
            path: manifest_path,
            snap,
            what: "安装清单",
        });
        manifest_value = Some(val);
    }

    let resolved_mc = resolve_mc_version(&source_value, &chain, manifest_value.as_ref())
        .ok_or_else(|| failed("无法确定真实的 Minecraft 版本，已拒绝克隆"))?;

    // ---- 生成目标版本 JSON ----
    let mut out_json = if is_thin {
        let mut merged = chain.last().expect("继承链非空").value.clone();
        for node in chain[..chain.len() - 1].iter().rev() {
            merged = crate::mc::loader::merge_json(
                &node.value,
                &merged,
                &target,
                &resolved_mc,
            );
        }
        merged
    } else {
        source_value.clone()
    };
    if !out_json.is_object() {
        return Err(failed("版本 JSON 合并结果无效"));
    }
    if let Some(obj) = out_json.as_object_mut() {
        obj.insert("id".to_string(), Value::String(target.clone()));
        let has_client = obj
            .get("clientVersion")
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_client {
            obj.insert(
                "clientVersion".to_string(),
                Value::String(resolved_mc.clone()),
            );
        }
        obj.remove("inheritsFrom");
        obj.remove("jar");
    }
    let json_bytes = serde_json::to_vec_pretty(&out_json)
        .map_err(|e| failed(format!("序列化版本 JSON 失败：{e}")))?;
    push_generated(&mut outputs, format!("{target}.json"), None, json_bytes);

    // ---- 客户端 JAR ----
    let mut chain_jar: Option<(String, PathBuf)> = None;
    for node in &chain {
        let jar_path = versions_path.join(&node.id).join(format!("{}.jar", node.id));
        match fs::symlink_metadata(&jar_path) {
            Ok(meta) => {
                if is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err(failed(format!(
                        "客户端 JAR {} 是符号链接或联接点，已拒绝",
                        jar_path.display()
                    )));
                }
                if !meta.is_file() {
                    return Err(failed(format!(
                        "客户端 JAR {} 不是普通文件",
                        jar_path.display()
                    )));
                }
                chain_jar = Some((node.id.clone(), jar_path));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(failed(format!(
                    "检查客户端 JAR 失败 {}：{e}",
                    jar_path.display()
                )))
            }
        }
    }
    let mut explicit_jar: Option<String> = None;
    for node in &chain {
        match node.value.get("jar") {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) if s.trim().is_empty() => continue,
            Some(Value::String(s)) => {
                if explicit_jar.is_none() {
                    explicit_jar = Some(s.trim().to_string());
                }
            }
            Some(_) => return Err(failed("版本 JSON 的 jar 字段无效")),
        }
    }
    let explicit_result: Option<(String, PathBuf)> = if let Some(jar_id) = explicit_jar {
        if !safe_component(&jar_id) {
            return Err(failed(format!("客户端 JAR 引用路径无效：{jar_id}")));
        }
        if let Err(e) = crate::mc::modpack::missing::validate_segment(&jar_id) {
            return Err(failed(format!(
                "客户端 JAR 引用路径无效（{jar_id}）：{e}"
            )));
        }
        let jar_dir_path = versions_path.join(&jar_id);
        match fs::symlink_metadata(&jar_dir_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if chain_jar.is_some() {
                    None
                } else {
                    return Err(failed(format!(
                        "找不到引用的客户端 JAR：{}",
                        jar_dir_path.join(format!("{jar_id}.jar")).display()
                    )));
                }
            }
            Err(e) => {
                return Err(failed(format!(
                    "检查客户端 JAR 目录失败 {}：{e}",
                    jar_dir_path.display()
                )))
            }
            Ok(meta) => {
                if is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err(failed(format!(
                        "客户端 JAR 目录 {} 是符号链接或联接点，已拒绝",
                        jar_dir_path.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(failed(format!(
                        "客户端 JAR 目录 {} 不是目录",
                        jar_dir_path.display()
                    )));
                }
                let jar_dir = DirRef::open(&jar_dir_path, "客户端 JAR 目录")
                    .map_err(|e| failed(format!("客户端 JAR 引用无效 {jar_id}：{e}")))?;
                if jar_dir.canonical.parent() != Some(versions_canon.as_path())
                    || jar_dir.canonical.file_name() != Some(OsStr::new(jar_id.as_str()))
                {
                    return Err(failed(format!(
                        "客户端 JAR 引用路径异常：{}",
                        jar_dir_path.display()
                    )));
                }
                dir_refs.push(jar_dir);
                let p = jar_dir_path.join(format!("{jar_id}.jar"));
                match fs::symlink_metadata(&p) {
                    Ok(meta) => {
                        if is_reparse(&meta) || meta.file_type().is_symlink() {
                            return Err(failed(format!(
                                "客户端 JAR {} 是符号链接或联接点，已拒绝",
                                p.display()
                            )));
                        }
                        if !meta.is_file() {
                            return Err(failed(format!(
                                "客户端 JAR {} 不是普通文件",
                                p.display()
                            )));
                        }
                        if let Some((_, cj)) = &chain_jar {
                            let a = fs::canonicalize(cj).unwrap_or_else(|_| cj.clone());
                            let b = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                            if a != b {
                                return Err(failed("客户端 JAR 存在歧义，已拒绝克隆"));
                            }
                        }
                        Some((jar_id.clone(), p))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if chain_jar.is_some() {
                            None
                        } else {
                            return Err(failed(format!(
                                "找不到引用的客户端 JAR：{}",
                                p.display()
                            )));
                        }
                    }
                    Err(e) => {
                        return Err(failed(format!(
                            "检查客户端 JAR 失败 {}：{e}",
                            p.display()
                        )))
                    }
                }
            }
        }
    } else {
        None
    };
    let (chosen_jar_id, chosen_jar) = match (chain_jar, explicit_result) {
        (Some(cj), _) => cj,
        (None, Some(p)) => p,
        (None, None) => return Err(failed("找不到有效的客户端 JAR，无法克隆")),
    };
    if let Some(mut mval) = manifest_value {
        rewrite_manifest(
            &mut mval,
            &source,
            &target,
            &resolved_mc,
            &chosen_jar_id,
        )
        .map_err(failed)?;
        let bytes = serde_json::to_vec_pretty(&mval)
            .map_err(|e| failed(format!("序列化安装清单失败：{e}")))?;
        push_generated(&mut outputs, "glaze/install.json".to_string(), None, bytes);
    }
    let jar_size = match fs::symlink_metadata(&chosen_jar) {
        Ok(meta) if meta.is_file() && !is_reparse(&meta) => meta.len(),
        _ => return Err(failed("客户端 JAR 在预览期间发生变化")),
    };
    pending_files.push(PendingCopy {
        rel: format!("{target}.jar"),
        group: None,
        path: chosen_jar,
        size: jar_size,
        what: "客户端 JAR",
    });

    // ---- natives ----
    prepare_dir_tree(
        &source_path.join("natives"),
        "natives",
        None,
        "natives 目录",
        prog,
        &mut dirs,
        &mut pending_trees,
    )?;

    // ---- glaze/config.json、缺件记录、锁文件 ----
    let config_path = glaze_path.join("config.json");
    let config_size = if glaze_exists {
        optional_plain_file_info(&config_path, "实例配置")?
    } else {
        None
    };
    if let Some(size) = config_size {
        pending_files.push(PendingCopy {
            rel: "glaze/config.json".to_string(),
            group: None,
            path: config_path,
            size,
            what: "实例配置",
        });
    }
    let mod_lock_path = glaze_path.join("mod-locks.json");
    let mod_lock_size = if glaze_exists {
        optional_plain_file_info(&mod_lock_path, "Mod 锁定文件")?
    } else {
        None
    };

    let missing_json_path = glaze_path.join("missing-files.json");
    let missing_txt_path = glaze_path.join("missing-files.txt");
    let missing_json_exists = if glaze_exists {
        optional_plain_file_info(&missing_json_path, "缺件记录")?.is_some()
    } else {
        false
    };
    let missing_txt_exists = if glaze_exists {
        optional_plain_file_info(&missing_txt_path, "缺件清单")?.is_some()
    } else {
        false
    };
    if missing_json_exists || missing_txt_exists {
        if !isolated {
            warnings.push("缺件记录指向共享游戏目录，无法安全迁移，已排除".to_string());
        } else if missing_json_exists {
            let (raw, raw_snap) =
                read_plain_file_with_snap(&missing_json_path, "缺件记录")
                    .map_err(map_plan_fs)?;
            let mut migrated: Option<Value> = None;
            if let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(&raw) {
                let schema_ok = obj.get("schema").and_then(Value::as_u64) == Some(1);
                let iso_ok = matches!(
                    obj.get("isolated"),
                    None | Some(Value::Bool(true))
                );
                let mut items_ok = true;
                match obj.get("items") {
                    None => {}
                    Some(Value::Array(items)) => {
                        for item in items {
                            match item.get("relative_path") {
                                None | Some(Value::Null) => {}
                                Some(Value::String(rel)) => {
                                    if crate::mc::modpack::missing::validate_relative(rel).is_err() {
                                        items_ok = false;
                                    }
                                }
                                Some(_) => items_ok = false,
                            }
                        }
                    }
                    Some(_) => items_ok = false,
                }
                if schema_ok && iso_ok && items_ok {
                    obj.insert("name".to_string(), Value::String(target.clone()));
                    obj.insert("isolated".to_string(), Value::Bool(true));
                    obj.insert("schema".to_string(), Value::Number(1.into()));
                    migrated = Some(Value::Object(obj));
                }
            }
            if let Some(value) = migrated {
                inputs.push(InputSnap {
                    path: missing_json_path.clone(),
                    snap: raw_snap,
                    what: "缺件记录",
                });
                let bytes = serde_json::to_vec_pretty(&value)
                    .map_err(|e| failed(format!("序列化缺件记录失败：{e}")))?;
                push_generated(
                    &mut outputs,
                    "glaze/missing-files.json".to_string(),
                    None,
                    bytes,
                );
                let txt_size = if missing_txt_exists {
                    optional_plain_file_info(&missing_txt_path, "缺件清单")?
                } else {
                    None
                };
                if let Some(size) = txt_size {
                    pending_files.push(PendingCopy {
                        rel: "glaze/missing-files.txt".to_string(),
                        group: None,
                        path: missing_txt_path.clone(),
                        size,
                        what: "缺件清单",
                    });
                }
            } else {
                warnings.push(
                    "缺件记录无法安全迁移（隔离归属或路径无效），已排除".to_string(),
                );
            }
        } else if let Some(size) = optional_plain_file_info(&missing_txt_path, "缺件清单")? {
            pending_files.push(PendingCopy {
                rel: "glaze/missing-files.txt".to_string(),
                group: None,
                path: missing_txt_path.clone(),
                size,
                what: "缺件清单",
            });
        }
    }

    // ---- PCL ----
    let pcl_path = source_path.join("PCL");
    let pcl_ref = optional_plain_dir_ref(&pcl_path, "PCL 目录")?;
    let pcl_exists = pcl_ref.is_some();
    if let Some(r) = pcl_ref {
        dir_refs.push(r);
    }
    let pcl_entries = if pcl_exists {
        Some(list_entries_plan(&pcl_path, "PCL 目录", prog)?)
    } else {
        None
    };
    let setup_path = pcl_path.join("Setup.ini");
    let setup_size = if pcl_exists {
        optional_plain_file_info(&setup_path, "PCL 配置")?
    } else {
        None
    };
    if let Some(size) = setup_size {
        pending_files.push(PendingCopy {
            rel: "PCL/Setup.ini".to_string(),
            group: None,
            path: setup_path,
            size,
            what: "PCL 配置",
        });
    }

    // ---- 隔离模式的资源共享项 ----
    if isolated {
        if prepare_dir_tree(
            &source_path.join("mods"),
            "mods",
            Some("mods"),
            "mods 目录",
            prog,
            &mut dirs,
            &mut pending_trees,
        )? {
            group_exists[0] = true;
            if let Some(size) = mod_lock_size {
                pending_files.push(PendingCopy {
                    rel: "glaze/mod-locks.json".to_string(),
                    group: Some("mods"),
                    path: mod_lock_path.clone(),
                    size,
                    what: "Mod 锁定文件",
                });
            }
        }

        let mut config_exists = false;
        if prepare_dir_tree(
            &source_path.join("config"),
            "config",
            Some("config"),
            "config 目录",
            prog,
            &mut dirs,
            &mut pending_trees,
        )? {
            config_exists = true;
        }
        if prepare_dir_tree(
            &source_path.join("defaultconfigs"),
            "defaultconfigs",
            Some("config"),
            "defaultconfigs 目录",
            prog,
            &mut dirs,
            &mut pending_trees,
        )? {
            config_exists = true;
        }
        let options_path = source_path.join("options.txt");
        if let Some(size) = optional_plain_file_info(&options_path, "options.txt")? {
            config_exists = true;
            pending_files.push(PendingCopy {
                rel: "options.txt".to_string(),
                group: Some("config"),
                path: options_path,
                size,
                what: "options.txt",
            });
        }
        group_exists[1] = config_exists;

        for (idx, &key) in GROUP_KEYS.iter().enumerate().skip(2) {
            let what = format!("{key} 目录");
            if prepare_dir_tree(
                &source_path.join(key),
                key,
                Some(key),
                &what,
                prog,
                &mut dirs,
                &mut pending_trees,
            )? {
                group_exists[idx] = true;
            }
        }
    }

    // ---- 收集额外内容提示 ----
    let top_entries = list_entries_plan(&source_path, "源实例目录", prog)?;
    let mut known_top: HashSet<String> = HashSet::new();
    known_top.insert(format!("{source}.json").to_lowercase());
    known_top.insert(format!("{source}.jar").to_lowercase());
    if isolated {
        for k in [
            "natives",
            "glaze",
            "pcl",
            "mods",
            "config",
            "defaultconfigs",
            "options.txt",
            "resourcepacks",
            "shaderpacks",
            "saves",
            "screenshots",
        ] {
            known_top.insert(k.to_string());
        }
    } else {
        for k in ["natives", "glaze", "pcl"] {
            known_top.insert(k.to_string());
        }
    }
    let mut extras: Vec<String> = top_entries
        .iter()
        .filter(|(name, _)| !known_top.contains(name.to_lowercase().as_str()))
        .map(|(name, _)| name.to_string())
        .collect();
    extras.sort();
    if !extras.is_empty() {
        warnings.push(format!(
            "以下内容不在克隆范围内，未复制：{}",
            extras.join("、")
        ));
    }
    if let Some(entries) = &glaze_entries {
        let known_glaze = [
            "install.json",
            "config.json",
            "mod-locks.json",
            "missing-files.json",
            "missing-files.txt",
            "mod-batches",
        ];
        let mut unknown = Vec::new();
        let mut has_batches = false;
        for (name, _) in entries {
            let lower = name.to_lowercase();
            if lower == "mod-batches" {
                has_batches = true;
            }
            if !known_glaze.contains(&lower.as_str()) {
                unknown.push(name.to_string());
            }
        }
        if has_batches {
            warnings.push("批量更新事务目录 glaze/mod-batches 不会复制".to_string());
        }
        if !unknown.is_empty() {
            unknown.sort();
            warnings.push(format!(
                "glaze 目录中以下内容不在克隆范围，未复制：{}",
                unknown.join("、")
            ));
        }
    }
    if mod_lock_size.is_some() && (!isolated || !group_exists[0]) {
        warnings.push(
            "Mod 锁定文件 glaze/mod-locks.json 未复制（未选择 Mod 或处于共享模式）".to_string(),
        );
    }
    if let Some(entries) = &pcl_entries {
        let mut unknown: Vec<String> = entries
            .iter()
            .filter(|(name, _)| !name_eq_ci(name.as_str(), "Setup.ini"))
            .map(|(name, _)| name.to_string())
            .collect();
        if !unknown.is_empty() {
            unknown.sort();
            warnings.push(format!(
                "PCL 目录中除 Setup.ini 外的内容未复制：{}",
                unknown.join("、")
            ));
        }
    }

    // ---- 校验并固定待复制文件摘要 ----
    prog.set_label("校验文件内容");
    let pending_file_count = pending_files.len() as u64
        + pending_trees
            .iter()
            .map(|t| t.meta.files.len() as u64)
            .sum::<u64>();
    let mut total_pending_bytes: u64 = 0;
    for p in &pending_files {
        total_pending_bytes = total_pending_bytes
            .checked_add(p.size)
            .ok_or_else(|| failed("克隆内容总大小溢出"))?;
    }
    for t in &pending_trees {
        for (_, size) in &t.meta.files {
            total_pending_bytes = total_pending_bytes
                .checked_add(*size)
                .ok_or_else(|| failed("克隆内容总大小溢出"))?;
        }
    }
    prog.files_total.fetch_add(pending_file_count, Ordering::Relaxed);
    prog.bytes_total
        .fetch_add(total_pending_bytes, Ordering::Relaxed);

    for p in pending_files {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let snap = snapshot_plain(&p.path, p.what, prog, true).map_err(map_plan_fs)?;
        if snap.size != p.size {
            return Err(changed(format!(
                "{RECONFIRM}（{}在预览期间发生变化）",
                p.what
            )));
        }
        outputs.push(OutFile {
            rel: p.rel,
            group: p.group,
            source: FileSource::Copy {
                path: p.path,
                snap: snap.clone(),
            },
            size: snap.size,
            sha: snap.sha,
            in_tree: false,
        });
        prog.add_done_file();
    }

    let mut trees: Vec<DirTreeSnap> = Vec::new();
    for tree in pending_trees {
        let mut entries: BTreeMap<String, TreeEntry> = BTreeMap::new();
        for d in &tree.meta.dirs {
            entries.insert(d.clone(), TreeEntry::Dir);
        }
        for (rel, size) in &tree.meta.files {
            if prog.cancelled() {
                return Err(CloneError::Cancelled);
            }
            let path = rel_to_path(&tree.root_path, rel);
            let snap = snapshot_plain(&path, "实例文件", prog, true).map_err(map_plan_fs)?;
            if snap.size != *size {
                return Err(changed(format!(
                    "{RECONFIRM}（{} 在预览期间发生变化）",
                    tree.root_rel
                )));
            }
            entries.insert(rel.clone(), TreeEntry::File(snap.clone()));
            outputs.push(OutFile {
                rel: format!("{}/{}", tree.root_rel, rel),
                group: tree.group,
                source: FileSource::Copy {
                    path,
                    snap: snap.clone(),
                },
                size: snap.size,
                sha: snap.sha,
                in_tree: true,
            });
            prog.add_done_file();
        }
        trees.push(DirTreeSnap {
            group: tree.group,
            root_rel: tree.root_rel,
            dir: tree.dir,
            entries,
        });
    }

    outputs.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut seen_rel: HashSet<String> = HashSet::new();
    for out in &outputs {
        if out.rel.is_empty()
            || out.rel.starts_with('/')
            || out.rel.contains('\\')
            || out.rel.contains('\0')
        {
            return Err(failed(format!("克隆输出路径无效：{}", out.rel)));
        }
        for seg in out.rel.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
                return Err(failed(format!("克隆输出路径无效：{}", out.rel)));
            }
        }
        if !seen_rel.insert(out.rel.to_lowercase()) {
            return Err(failed(format!("克隆内容存在重复路径：{}", out.rel)));
        }
    }

    let mut group_files = [0u64; 6];
    let mut group_bytes = [0u64; 6];
    let mut required_bytes: u64 = 0;
    for out in &outputs {
        if let Some(k) = out.group {
            let idx = GROUP_KEYS
                .iter()
                .position(|g| *g == k)
                .ok_or_else(|| failed("内部错误：未知克隆分组"))?;
            group_files[idx] = group_files[idx]
                .checked_add(1)
                .ok_or_else(|| failed("克隆内容总大小溢出"))?;
            group_bytes[idx] = group_bytes[idx]
                .checked_add(out.size)
                .ok_or_else(|| failed("克隆内容总大小溢出"))?;
        } else {
            required_bytes = required_bytes
                .checked_add(out.size)
                .ok_or_else(|| failed("克隆内容总大小溢出"))?;
        }
    }
    let mut items = Vec::new();
    for (idx, key) in GROUP_KEYS.iter().enumerate() {
        if group_exists[idx] {
            items.push(CloneItem {
                key: (*key).to_string(),
                label: group_label(key).to_string(),
                files: group_files[idx],
                bytes: group_bytes[idx],
                selected: group_default_selected(key),
            });
        }
    }

    let snap = Snapshot {
        root_canon,
        versions_path,
        versions_canon,
        source_path,
        dir_refs,
        inputs,
        outputs,
        dirs,
        trees,
        top_entries,
        glaze_entries,
        pcl_entries,
    };
    Ok(ClonePlan {
        game_root,
        source,
        target,
        isolated,
        required_bytes,
        items,
        warnings,
        snap,
    })
}

fn group_label(key: &str) -> &'static str {
    match key {
        "mods" => "Mod",
        "config" => "配置",
        "resourcepacks" => "资源包",
        "shaderpacks" => "光影包",
        "saves" => "存档",
        "screenshots" => "截图",
        _ => "其他",
    }
}

fn group_default_selected(key: &str) -> bool {
    matches!(key, "mods" | "config" | "resourcepacks" | "shaderpacks")
}

fn clone_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn out_selected(group: Option<&str>, selected_groups: &HashSet<String>) -> bool {
    match group {
        None => true,
        Some(g) => selected_groups.contains(g),
    }
}

fn verify_source_snapshot(
    plan: &ClonePlan,
    selected_groups: &HashSet<String>,
    prog: &Progress,
) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    for dir in &plan.snap.dir_refs {
        dir.verify("实例路径")?;
    }
    for input in &plan.snap.inputs {
        verify_file_snap(&input.path, &input.snap, input.what, prog)?;
    }
    let mut unique: BTreeMap<PathBuf, FileSnap> = BTreeMap::new();
    for out in &plan.snap.outputs {
        if !out_selected(out.group, selected_groups) || out.in_tree {
            continue;
        }
        if let FileSource::Copy { path, snap } = &out.source {
            if let Some(existing) = unique.get(path) {
                if existing != snap {
                    return Err(failed("内部错误：同一源文件存在不同快照"));
                }
            } else {
                unique.insert(path.clone(), snap.clone());
            }
        }
    }
    for (path, snap) in &unique {
        verify_file_snap(path, snap, "源文件", prog)?;
    }
    for tree in &plan.snap.trees {
        if !out_selected(tree.group, selected_groups) {
            continue;
        }
        tree.dir.verify("实例目录")?;
        let current = scan_tree_verify(&tree.dir.path, prog)?;
        if current != tree.entries {
            return Err(changed(format!(
                "{RECONFIRM}（{} 内容已变化）",
                tree.root_rel
            )));
        }
    }
    let current_top = list_entries_verify(&plan.snap.source_path, "源实例目录", prog)?;
    if current_top != plan.snap.top_entries {
        return Err(changed(format!(
            "{RECONFIRM}（源实例目录条目已变化）"
        )));
    }
    verify_dir_entries_opt(
        &plan.snap.source_path.join("glaze"),
        plan.snap.glaze_entries.as_deref(),
        "glaze 目录",
        prog,
    )?;
    verify_dir_entries_opt(
        &plan.snap.source_path.join("PCL"),
        plan.snap.pcl_entries.as_deref(),
        "PCL 目录",
        prog,
    )?;
    match crate::mc::mods::batch::has_unfinished_transaction(&plan.snap.source_path) {
        Ok(true) => {
            return Err(failed(
                "该实例存在未完成的 Mod 批量更新事务，请先恢复后再克隆",
            ))
        }
        Ok(false) => {}
        Err(e) => {
            return Err(failed(format!(
                "无法检查 Mod 批量事务，请先恢复后再克隆：{e}"
            )))
        }
    }
    Ok(())
}

fn verify_target_free(plan: &ClonePlan, prog: &Progress) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let target_lower = plan.target.to_lowercase();
    let rd = fs::read_dir(&plan.snap.versions_path).map_err(|e| {
        failed(format!(
            "读取版本目录失败 {}：{e}",
            plan.snap.versions_path.display()
        ))
    })?;
    for entry in rd {
        let entry = entry.map_err(|e| {
            failed(format!(
                "读取版本目录失败 {}：{e}",
                plan.snap.versions_path.display()
            ))
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.to_lowercase() == target_lower {
            return Err(changed(format!(
                "{RECONFIRM}（目标版本已存在：{name}）"
            )));
        }
    }
    let target_path = plan.snap.versions_path.join(&plan.target);
    match fs::symlink_metadata(&target_path) {
        Ok(_) => Err(changed(format!(
            "{RECONFIRM}（目标路径已存在：{}）",
            target_path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(failed(format!(
            "无法检查目标路径 {}：{e}",
            target_path.display()
        ))),
    }
}

fn scan_tree_verify(root: &Path, prog: &Progress) -> Result<BTreeMap<String, TreeEntry>, CloneError> {
    let mut out = BTreeMap::new();
    walk_verify_tree(root, "", &mut out, prog)?;
    Ok(out)
}

fn walk_verify_tree(
    dir: &Path,
    rel: &str,
    out: &mut BTreeMap<String, TreeEntry>,
    prog: &Progress,
) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(changed(format!(
                "{RECONFIRM}（目录缺失 {}）",
                dir.display()
            )))
        }
        Err(e) => {
            return Err(failed(format!("读取目录失败 {}：{e}", dir.display())))
        }
    };
    let mut entries = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => return Err(failed(format!("读取目录失败 {}：{e}", dir.display()))),
        };
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let os_name = entry.file_name();
        let name = os_name
            .to_str()
            .ok_or_else(|| failed(format!("目录包含无法识别的文件名：{}", dir.display())))?;
        if !validate_rel_name(name) {
            return Err(failed(format!(
                "目录包含非法文件名：{}",
                entry.path().display()
            )));
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(changed(format!(
                    "{RECONFIRM}（条目已消失 {}）",
                    path.display()
                )))
            }
            Err(e) => {
                return Err(failed(format!(
                    "检查条目失败 {}：{e}",
                    path.display()
                )))
            }
        };
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(failed(format!(
                "实例目录包含符号链接或联接点，已拒绝：{}",
                path.display()
            )));
        }
        let child_rel = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        if meta.is_dir() {
            out.insert(child_rel.clone(), TreeEntry::Dir);
            walk_verify_tree(&path, &child_rel, out, prog)?;
        } else if meta.is_file() {
            let snap = snapshot_plain_verify(&path, "实例文件", prog)?;
            out.insert(child_rel, TreeEntry::File(snap));
        } else {
            return Err(failed(format!(
                "实例目录包含不支持的条目类型：{}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn list_entries_verify(
    dir: &Path,
    what: &str,
    prog: &Progress,
) -> Result<Vec<(String, bool)>, CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    match list_entries_raw(dir) {
        Ok(v) => Ok(v),
        Err(FsErr::Cancelled) => Err(CloneError::Cancelled),
        Err(FsErr::Link(m)) => Err(failed(m)),
        Err(FsErr::Missing(_)) => Err(changed(format!("{RECONFIRM}（{what}已缺失）"))),
        Err(FsErr::Other(m)) => Err(failed(format!("{what}：{m}"))),
    }
}

fn verify_dir_entries_opt(
    dir: &Path,
    expected: Option<&[(String, bool)]>,
    what: &str,
    prog: &Progress,
) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    match expected {
        Some(exp) => {
            let current = list_entries_verify(dir, what, prog)?;
            if current.as_slice() != exp {
                return Err(changed(format!(
                    "{RECONFIRM}（{what}内容已变化）"
                )));
            }
        }
        None => match fs::symlink_metadata(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(failed(format!("检查{what}失败 {}：{e}", dir.display())))
            }
            Ok(meta) => {
                if is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err(failed(format!(
                        "{what} {} 是符号链接或联接点，已拒绝",
                        dir.display()
                    )));
                }
                return Err(changed(format!(
                    "{RECONFIRM}（{what}已出现）"
                )));
            }
        },
    }
    Ok(())
}

type Hook = Box<dyn FnOnce(&Path, &Path)>;
type StageHook = Box<dyn FnOnce(&Path)>;

#[derive(Default)]
struct Faults {
    free_bytes: Option<u64>,
    write_fail_at: Option<usize>,
    after_parent_check: Option<StageHook>,
    during_cleanup: Option<StageHook>,
    after_copy: Option<Hook>,
    before_final_verify: Option<Hook>,
    cancel_after_last_chunk: bool,
    cancel_before_publish: bool,
    cancel_after_publish: bool,
}

#[derive(Debug, Default)]
pub(super) struct StageOwnership {
    pub(super) root: Option<(u64, u64)>,
    pub(super) dirs: BTreeMap<String, (u64, u64)>,
    pub(super) files: BTreeMap<String, FileId>,
}

pub(super) struct StagingGuard {
    pub(super) path: PathBuf,
    pub(super) canonical: PathBuf,
    pub(super) owned: StageOwnership,
    pub(super) armed: bool,
}

impl StagingGuard {
    pub(super) fn new(path: PathBuf, canonical: PathBuf, id: (u64, u64)) -> Self {
        Self {
            path,
            canonical,
            owned: StageOwnership {
                root: Some(id),
                dirs: BTreeMap::new(),
                files: BTreeMap::new(),
            },
            armed: true,
        }
    }

    pub(super) fn cleanup_owned(&mut self) -> Option<PathBuf> {
        self.cleanup(None)
    }

    pub(super) fn cleanup(&mut self, cleanup_hook: Option<StageHook>) -> Option<PathBuf> {
        if !self.armed {
            return None;
        }
        self.armed = false;
        match fs::symlink_metadata(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return Some(self.path.clone()),
            Ok(meta) => {
                if is_reparse(&meta) || !meta.is_dir() {
                    return Some(self.path.clone());
                }
            }
        }
        cleanup_stage_owned(&self.path, &self.canonical, &self.owned, cleanup_hook)
    }

    pub(super) fn disarm(mut self) -> PathBuf {
        self.armed = false;
        self.path.clone()
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.cleanup(None);
        }
    }
}

pub(super) fn canonical_child(root_canonical: &Path, rel: &str) -> PathBuf {
    let mut out = root_canonical.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() {
            out.push(seg);
        }
    }
    out
}

pub(super) fn verify_locked_parent(
    stage_path: &Path,
    stage_canonical: &Path,
    owned: &StageOwnership,
    locked: &BTreeMap<String, fs::File>,
    rel: &str,
) -> Result<(), CloneError> {
    let parent_rel = match rel.rfind('/') {
        Some(pos) => &rel[..pos],
        None => "",
    };
    let expected_id = if parent_rel.is_empty() {
        owned.root
    } else {
        owned.dirs.get(parent_rel).copied()
    };
    let Some(expected_id) = expected_id else {
        return Err(failed("暂存目录父路径未固定，已停止发布"));
    };
    let Some(handle) = locked.get(parent_rel) else {
        return Err(failed(format!(
            "暂存目录父路径未持有保护句柄（{parent_rel}）"
        )));
    };
    let held_id = directory_id(handle)
        .map_err(|e| failed(format!("读取暂存目录父句柄身份失败：{e}")))?;
    if held_id != expected_id {
        return Err(failed("暂存目录父路径句柄身份异常，已停止发布"));
    }
    let parent_path = if parent_rel.is_empty() {
        stage_path.to_path_buf()
    } else {
        rel_to_path(stage_path, parent_rel)
    };
    let (probe, probe_id, probe_canonical) =
        open_plain_dir_locked(&parent_path, "暂存目录").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                failed(format!("暂存目录路径异常（{parent_rel}）：{m}"))
            }
        })?;
    drop(probe);
    let expected_canonical = if parent_rel.is_empty() {
        stage_canonical.to_path_buf()
    } else {
        canonical_child(stage_canonical, parent_rel)
    };
    if probe_id != expected_id || probe_canonical != expected_canonical {
        return Err(failed(format!(
            "暂存目录路径被替换（{parent_rel}），已停止发布"
        )));
    }
    Ok(())
}

#[cfg(windows)]
const ACCESS_DELETE: u32 = 0x0001_0000;
#[cfg(windows)]
const ACCESS_READ_ATTRIBUTES: u32 = 0x0080;

#[cfg(windows)]
fn mark_delete_handle(file: &fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    // FILE_DISPOSITION_INFO { DeleteFile: BOOLEAN }
    let info = [1u8; 1];
    // FileDispositionInfo = 4（FILE_INFO_BY_HANDLE_CLASS）
    // SAFETY: info 在调用期间有效，句柄由调用方保持打开。
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            4,
            &info as *const [u8; 1] as *const core::ffi::c_void,
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn delete_file_checked(path: &Path, expected: FileId) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let mut options = fs::OpenOptions::new();
    options.access_mode(ACCESS_DELETE | ACCESS_READ_ATTRIBUTES);
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options
        .open(path)
        .map_err(|e| format!("打开暂存文件失败：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("检查暂存文件失败：{e}"))?;
    if is_reparse(&meta) || !meta.is_file() {
        return Err("暂存条目不是普通文件".into());
    }
    let (id, links) = file_identity_links(&file)
        .map_err(|e| format!("读取暂存文件身份失败：{e}"))?;
    if id != expected {
        return Err("暂存文件身份已变化".into());
    }
    if links != 1 {
        return Err("暂存文件链接数异常".into());
    }
    mark_delete_handle(&file).map_err(|e| format!("标记删除暂存文件失败：{e}"))?;
    drop(file);
    Ok(())
}

#[cfg(windows)]
fn delete_dir_checked(path: &Path, expected: (u64, u64)) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let mut options = fs::OpenOptions::new();
    options.access_mode(ACCESS_DELETE | ACCESS_READ_ATTRIBUTES);
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let dir = options
        .open(path)
        .map_err(|e| format!("打开暂存目录失败：{e}"))?;
    let meta = dir
        .metadata()
        .map_err(|e| format!("检查暂存目录失败：{e}"))?;
    if is_reparse(&meta) || !meta.is_dir() {
        return Err("暂存条目不是普通目录".into());
    }
    let id = directory_id(&dir).map_err(|e| format!("读取暂存目录身份失败：{e}"))?;
    if id != expected {
        return Err("暂存目录身份已变化".into());
    }
    mark_delete_handle(&dir).map_err(|e| format!("标记删除暂存目录失败：{e}"))?;
    drop(dir);
    Ok(())
}

#[cfg(windows)]
fn cleanup_dir_contents(
    dir_path: &Path,
    dir_rel: &str,
    owned: &StageOwnership,
    stage_canonical: &Path,
    hook: &mut Option<StageHook>,
) -> Result<(), ()> {
    let rd = fs::read_dir(dir_path).map_err(|_| ())?;
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|_| ())?;
        let os_name = entry.file_name();
        let name = os_name.to_str().ok_or(())?.to_string();
        if !validate_rel_name(&name) {
            return Err(());
        }
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in &entries {
        let rel = if dir_rel.is_empty() {
            name.clone()
        } else {
            format!("{dir_rel}/{name}")
        };
        let meta = fs::symlink_metadata(path).map_err(|_| ())?;
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(());
        }
        if meta.is_dir() {
            if !owned.dirs.contains_key(&rel) {
                return Err(());
            }
        } else if meta.is_file() {
            if !owned.files.contains_key(&rel) {
                return Err(());
            }
        } else {
            return Err(());
        }
    }
    if let Some(h) = hook.take() {
        h(dir_path);
    }
    for (name, path) in &entries {
        let rel = if dir_rel.is_empty() {
            name.clone()
        } else {
            format!("{dir_rel}/{name}")
        };
        let meta = fs::symlink_metadata(path).map_err(|_| ())?;
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(());
        }
        if meta.is_dir() {
            let expected = *owned.dirs.get(&rel).ok_or(())?;
            let (child_handle, child_id, child_canonical) =
                open_plain_dir_locked(path, "暂存目录").map_err(|_| ())?;
            if child_id != expected
                || child_canonical != canonical_child(stage_canonical, &rel)
            {
                return Err(());
            }
            cleanup_dir_contents(path, &rel, owned, stage_canonical, hook)?;
            if directory_id(&child_handle).ok() != Some(child_id) {
                return Err(());
            }
            let empty = match fs::read_dir(path) {
                Ok(mut rd) => rd.next().is_none(),
                Err(_) => false,
            };
            if !empty {
                return Err(());
            }
            drop(child_handle);
            delete_dir_checked(path, child_id).map_err(|_| ())?;
        } else if meta.is_file() {
            let expected = *owned.files.get(&rel).ok_or(())?;
            delete_file_checked(path, expected).map_err(|_| ())?;
        } else {
            return Err(());
        }
    }
    let mut remaining = fs::read_dir(dir_path).map_err(|_| ())?;
    if remaining.next().is_some() {
        return Err(());
    }
    Ok(())
}

#[cfg(windows)]
fn cleanup_stage_owned(
    stage_path: &Path,
    stage_canonical: &Path,
    owned: &StageOwnership,
    cleanup_hook: Option<StageHook>,
) -> Option<PathBuf> {
    let (root_handle, root_id, root_canonical) =
        match open_plain_dir_locked(stage_path, "暂存目录") {
            Ok(v) => v,
            Err(DirErr::Gone(_)) => return None,
            Err(_) => return Some(stage_path.to_path_buf()),
        };
    if Some(root_id) != owned.root || root_canonical != stage_canonical {
        return Some(stage_path.to_path_buf());
    }
    let mut hook = cleanup_hook;
    if cleanup_dir_contents(stage_path, "", owned, stage_canonical, &mut hook).is_err() {
        return Some(stage_path.to_path_buf());
    }
    if directory_id(&root_handle).ok() != Some(root_id) {
        return Some(stage_path.to_path_buf());
    }
    let empty = match fs::read_dir(stage_path) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => false,
    };
    if !empty {
        return Some(stage_path.to_path_buf());
    }
    drop(root_handle);
    if delete_dir_checked(stage_path, root_id).is_ok() {
        None
    } else {
        Some(stage_path.to_path_buf())
    }
}

#[cfg(not(windows))]
fn cleanup_stage_owned(
    stage_path: &Path,
    _stage_canonical: &Path,
    _owned: &StageOwnership,
    _cleanup_hook: Option<StageHook>,
) -> Option<PathBuf> {
    Some(stage_path.to_path_buf())
}

fn create_staging_dir(
    root: &Path,
    root_canon: &Path,
    versions_canon: &Path,
    prog: &Progress,
) -> Result<(PathBuf, PathBuf, (u64, u64)), CloneError> {
    create_staging_dir_with_prefix(root, root_canon, versions_canon, STAGE_PREFIX, prog)
}

fn create_staging_dir_with_prefix(
    root: &Path,
    root_canon: &Path,
    versions_canon: &Path,
    prefix: &str,
    prog: &Progress,
) -> Result<(PathBuf, PathBuf, (u64, u64)), CloneError> {
    for _ in 0..32 {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let path = root.join(format!(
            "{prefix}{}",
            uuid::Uuid::new_v4().simple()
        ));
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(failed(format!(
                    "创建暂存目录失败 {}：{e}",
                    path.display()
                )))
            }
        }
        let (handle, id, canonical) = match open_plain_dir(&path, "暂存目录") {
            Ok(v) => v,
            Err(DirErr::Link(m)) | Err(DirErr::Gone(m)) | Err(DirErr::Other(m)) => {
                let _ = fs::remove_dir(&path);
                return Err(failed(m));
            }
        };
        drop(handle);
        if canonical.parent() != Some(root_canon)
            || canonical.starts_with(versions_canon)
        {
            let _ = fs::remove_dir(&path);
            return Err(failed(format!(
                "暂存目录路径异常：{}",
                path.display()
            )));
        }
        return Ok((path, canonical, id));
    }
    Err(failed("无法创建唯一的暂存目录"))
}

fn map_write_err(rel: &str, e: std::io::Error) -> CloneError {
    let space = matches!(e.raw_os_error(), Some(39) | Some(112))
        || (cfg!(unix) && e.raw_os_error() == Some(28));
    if space {
        failed(format!(
            "磁盘空间不足，写入暂存文件失败（{rel}）：{e}"
        ))
    } else {
        failed(format!("写入暂存文件失败（{rel}）：{e}"))
    }
}

fn record_created_file(
    file: &fs::File,
    rel: &str,
    owned: &mut StageOwnership,
) -> Result<(), CloneError> {
    let (id, links) = file_identity_links(file)
        .map_err(|e| failed(format!("读取暂存文件身份失败（{rel}）：{e}")))?;
    if links != 1 {
        return Err(failed(format!(
            "暂存文件链接数异常（{rel}），已拒绝发布"
        )));
    }
    owned.files.insert(rel.to_string(), id);
    Ok(())
}

fn copy_outputs_to_stage(
    guard: &mut StagingGuard,
    chosen_outputs: &[&OutFile],
    expected_dirs: &BTreeSet<String>,
    total_bytes: u64,
    prog: &Progress,
    faults: &mut Faults,
) -> Result<(), CloneError> {
    let stage_path = guard.path.clone();
    let stage_canonical = guard.canonical.clone();
    let stage_path = stage_path.as_path();
    let stage_canonical = stage_canonical.as_path();
    prog.set_label("复制实例文件");
    prog.files_total
        .fetch_add(chosen_outputs.len() as u64, Ordering::Relaxed);
    prog.bytes_total.fetch_add(total_bytes, Ordering::Relaxed);
    let root_id = guard
        .owned
        .root
        .ok_or_else(|| failed("内部错误：暂存目录身份缺失"))?;
    let (root_handle, actual_root_id, actual_root_canonical) =
        open_plain_dir_locked(stage_path, "暂存目录").map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                failed(format!("暂存目录路径异常：{m}"))
            }
        })?;
    if actual_root_id != root_id || actual_root_canonical != stage_canonical {
        return Err(failed("暂存目录已被替换，已停止发布"));
    }
    let mut locked_dirs: BTreeMap<String, fs::File> = BTreeMap::new();
    locked_dirs.insert(String::new(), root_handle);
    for rel in expected_dirs {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        verify_locked_parent(stage_path, stage_canonical, &guard.owned, &locked_dirs, rel)?;
        let dir_path = rel_to_path(stage_path, rel);
        if let Some(&existing_id) = guard.owned.dirs.get(rel) {
            let (handle, id, canonical) = open_plain_dir_locked(&dir_path, "暂存目录")
                .map_err(|e| match e {
                    DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                        failed(format!("检查暂存目录失败（{rel}）：{m}"))
                    }
                })?;
            if id != existing_id || canonical != canonical_child(stage_canonical, rel) {
                return Err(failed(format!(
                    "暂存目录已被替换（{rel}），已停止发布"
                )));
            }
            locked_dirs.insert(rel.clone(), handle);
            continue;
        }
        match fs::create_dir(&dir_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(failed(format!(
                    "暂存目录出现意外条目（{rel}），已拒绝发布"
                )));
            }
            Err(e) => {
                return Err(failed(format!(
                    "创建暂存目录失败（{rel}）：{e}"
                )))
            }
        }
        let (handle, id, canonical) = open_plain_dir_locked(&dir_path, "暂存目录")
            .map_err(|e| match e {
                DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                    failed(format!("检查暂存目录失败（{rel}）：{m}"))
                }
            })?;
        if canonical != canonical_child(stage_canonical, rel) {
            return Err(failed(format!(
                "暂存目录路径异常（{rel}），已停止发布"
            )));
        }
        guard.owned.dirs.insert(rel.clone(), id);
        locked_dirs.insert(rel.clone(), handle);
    }
    let mut bytes_written_total = 0u64;
    for (write_idx, out) in chosen_outputs.iter().copied().enumerate() {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        if faults.write_fail_at == Some(write_idx) {
            return Err(failed(format!(
                "写入暂存文件失败（模拟）：{}",
                out.rel
            )));
        }
        verify_locked_parent(
            stage_path,
            stage_canonical,
            &guard.owned,
            &locked_dirs,
            &out.rel,
        )?;
        if let Some(hook) = faults.after_parent_check.take() {
            hook(stage_path);
        }
        verify_locked_parent(
            stage_path,
            stage_canonical,
            &guard.owned,
            &locked_dirs,
            &out.rel,
        )?;
        let dst = rel_to_path(stage_path, &out.rel);
        match &out.source {
            FileSource::Bytes(bytes) => {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dst)
                    .map_err(|e| map_write_err(&out.rel, e))?;
                record_created_file(&file, &out.rel, &mut guard.owned)?;
                verify_locked_parent(
                    stage_path,
                    stage_canonical,
                    &guard.owned,
                    &locked_dirs,
                    &out.rel,
                )?;
                file.write_all(bytes)
                    .map_err(|e| map_write_err(&out.rel, e))?;
                file.sync_all()
                    .map_err(|e| map_write_err(&out.rel, e))?;
                let n = bytes.len() as u64;
                bytes_written_total = bytes_written_total
                    .checked_add(n)
                    .ok_or_else(|| failed("克隆内容总大小溢出"))?;
                prog.add_bytes(n);
            }
            FileSource::Copy { path, snap } => {
                let (mut input, _) = open_plain_file(path, "源文件").map_err(|e| match e {
                    FsErr::Cancelled => CloneError::Cancelled,
                    FsErr::Link(m) => failed(m),
                    FsErr::Missing(_) => {
                        changed(format!("{RECONFIRM}（源文件缺失）"))
                    }
                    FsErr::Other(m) => failed(m),
                })?;
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dst)
                    .map_err(|e| map_write_err(&out.rel, e))?;
                record_created_file(&output, &out.rel, &mut guard.owned)?;
                verify_locked_parent(
                    stage_path,
                    stage_canonical,
                    &guard.owned,
                    &locked_dirs,
                    &out.rel,
                )?;
                let mut buf = [0u8; COPY_CHUNK];
                let mut copied = 0u64;
                loop {
                    if prog.cancelled() {
                        return Err(CloneError::Cancelled);
                    }
                    let n = input.read(&mut buf).map_err(|e| {
                        failed(format!("读取源文件失败（{}）：{e}", out.rel))
                    })?;
                    if n == 0 {
                        break;
                    }
                    copied = copied
                        .checked_add(n as u64)
                        .ok_or_else(|| failed("克隆内容总大小溢出"))?;
                    if copied > snap.size {
                        return Err(changed(format!(
                            "{RECONFIRM}（{} 在复制时发生变化）",
                            out.rel
                        )));
                    }
                    output
                        .write_all(&buf[..n])
                        .map_err(|e| map_write_err(&out.rel, e))?;
                    bytes_written_total = bytes_written_total
                        .checked_add(n as u64)
                        .ok_or_else(|| failed("克隆内容总大小溢出"))?;
                    prog.add_bytes(n as u64);
                    if faults.cancel_after_last_chunk
                        && bytes_written_total >= total_bytes
                    {
                        prog.cancel.store(true, Ordering::Relaxed);
                    }
                    if prog.cancelled() {
                        return Err(CloneError::Cancelled);
                    }
                }
                if copied != snap.size {
                    return Err(changed(format!(
                        "{RECONFIRM}（{} 在复制时发生变化）",
                        out.rel
                    )));
                }
                output
                    .sync_all()
                    .map_err(|e| map_write_err(&out.rel, e))?;
            }
        }
        if faults.cancel_after_last_chunk && bytes_written_total >= total_bytes {
            prog.cancel.store(true, Ordering::Relaxed);
        }
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        prog.add_done_file();
    }
    Ok(())
}

struct StageSnapshot {
    dirs: BTreeMap<String, (u64, u64)>,
    files: BTreeMap<String, FileSnap>,
}

fn scan_stage_snapshot(
    root: &Path,
    root_canonical: &Path,
    prog: &Progress,
) -> Result<StageSnapshot, CloneError> {
    let mut out = StageSnapshot {
        dirs: BTreeMap::new(),
        files: BTreeMap::new(),
    };
    walk_stage_snapshot(root, "", root_canonical, &mut out, prog)?;
    Ok(out)
}

fn walk_stage_snapshot(
    dir: &Path,
    rel: &str,
    root_canonical: &Path,
    out: &mut StageSnapshot,
    prog: &Progress,
) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let rd = fs::read_dir(dir)
        .map_err(|e| failed(format!("读取暂存目录失败 {}：{e}", dir.display())))?;
    let mut entries = Vec::new();
    for entry in rd {
        let entry = entry
            .map_err(|e| failed(format!("读取暂存目录失败 {}：{e}", dir.display())))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let os_name = entry.file_name();
        let name = os_name.to_str().ok_or_else(|| {
            failed(format!("暂存目录包含无法识别的文件名：{}", dir.display()))
        })?;
        if !validate_rel_name(name) {
            return Err(failed(format!(
                "暂存目录包含非法文件名：{}",
                entry.path().display()
            )));
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| failed(format!("检查暂存条目失败 {}：{e}", path.display())))?;
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(failed(format!(
                "暂存目录包含符号链接或联接点，已拒绝发布：{}",
                path.display()
            )));
        }
        let child_rel = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        if meta.is_dir() {
            let (handle, id, canonical) = open_plain_dir(&path, "暂存目录")
                .map_err(|e| match e {
                    DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                        failed(format!("暂存目录路径异常（{child_rel}）：{m}"))
                    }
                })?;
            drop(handle);
            if canonical != canonical_child(root_canonical, &child_rel) {
                return Err(failed(format!(
                    "暂存目录路径异常（{child_rel}），已停止发布"
                )));
            }
            out.dirs.insert(child_rel.clone(), id);
            walk_stage_snapshot(&path, &child_rel, root_canonical, out, prog)?;
        } else if meta.is_file() {
            let (snap, links) =
                snapshot_plain_full(&path, "暂存文件", prog, false).map_err(|e| match e {
                    FsErr::Cancelled => CloneError::Cancelled,
                    FsErr::Link(m) => failed(m),
                    FsErr::Missing(_) => {
                        failed(format!("暂存文件缺失：{}", path.display()))
                    }
                    FsErr::Other(m) => failed(format!("校验暂存文件失败：{m}")),
                })?;
            if links != 1 {
                return Err(failed(format!(
                    "暂存文件链接数异常（{child_rel}），已拒绝发布"
                )));
            }
            out.files.insert(child_rel, snap);
        } else {
            return Err(failed(format!(
                "暂存目录包含不支持的条目类型：{}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn verify_staging(
    stage_path: &Path,
    guard: &StagingGuard,
    chosen_outputs: &[&OutFile],
    expected_dirs: &BTreeSet<String>,
    prog: &Progress,
) -> Result<(), CloneError> {
    prog.set_label("校验暂存内容");
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let stage_canonical = guard.canonical.as_path();
    let stage_id = guard
        .owned
        .root
        .ok_or_else(|| failed("内部错误：暂存目录身份缺失"))?;
    let (handle, id, canonical) = match open_plain_dir(stage_path, "暂存目录") {
        Ok(v) => v,
        Err(DirErr::Link(m)) => return Err(failed(m)),
        Err(DirErr::Gone(_)) => {
            return Err(failed("暂存目录已被移除或替换，已停止发布"))
        }
        Err(DirErr::Other(m)) => {
            return Err(failed(format!("暂存目录校验失败：{m}")))
        }
    };
    drop(handle);
    if id != stage_id || canonical != stage_canonical {
        return Err(failed("暂存目录已被替换，已停止发布"));
    }
    let current = scan_stage_snapshot(stage_path, stage_canonical, prog)?;
    let current_dirs: BTreeSet<String> = current.dirs.keys().cloned().collect();
    if &current_dirs != expected_dirs {
        return Err(failed("暂存内容校验失败：目录与计划不一致"));
    }
    if current.dirs != guard.owned.dirs {
        return Err(failed(
            "暂存内容校验失败：目录身份与本事务创建记录不一致",
        ));
    }
    let expected_files: BTreeSet<String> =
        chosen_outputs.iter().map(|o| o.rel.clone()).collect();
    let current_files: BTreeSet<String> = current.files.keys().cloned().collect();
    let owned_files: BTreeSet<String> = guard.owned.files.keys().cloned().collect();
    if current_files != expected_files || owned_files != expected_files {
        return Err(failed("暂存内容校验失败：文件集合与计划不一致"));
    }
    for out in chosen_outputs {
        let Some(snap) = current.files.get(&out.rel) else {
            return Err(failed(format!(
                "暂存文件校验失败：{} 缺失",
                out.rel
            )));
        };
        if guard.owned.files.get(&out.rel) != Some(&snap.id) {
            return Err(failed(format!(
                "暂存文件身份校验失败：{} 已被替换",
                out.rel
            )));
        }
        if snap.size != out.size || snap.sha != out.sha {
            return Err(failed(format!(
                "暂存文件校验失败：{} 与计划不一致",
                out.rel
            )));
        }
    }
    let (handle, id2, canonical2) = match open_plain_dir(stage_path, "暂存目录") {
        Ok(v) => v,
        Err(_) => return Err(failed("暂存目录已被替换，已停止发布")),
    };
    drop(handle);
    if id2 != stage_id || canonical2 != stage_canonical {
        return Err(failed("暂存目录已被替换，已停止发布"));
    }
    Ok(())
}

pub(super) fn is_already_exists_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(e.raw_os_error(), Some(80) | Some(183))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
pub(super) fn rename_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn rename_dir_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台无法保证无覆盖目录改名，已安全失败",
    ))
}

#[cfg(windows)]
fn platform_publish_supported() -> Result<(), CloneError> {
    Ok(())
}

#[cfg(not(windows))]
fn platform_publish_supported() -> Result<(), CloneError> {
    Err(failed(
        "当前平台无法保证无覆盖目录改名，已安全拒绝克隆",
    ))
}

fn publish_stage(
    plan: &ClonePlan,
    stage_path: &Path,
    stage_canonical: &Path,
    stage_id: (u64, u64),
    target_path: &Path,
    prog: &Progress,
) -> Result<(), CloneError> {
    prog.set_label("发布实例");
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    plan.snap.root_ref().verify("游戏目录")?;
    plan.snap.versions_ref().verify("版本目录")?;
    if target_path.parent() != Some(plan.snap.versions_path.as_path()) {
        return Err(failed(format!(
            "目标路径异常：{}",
            target_path.display()
        )));
    }
    let (handle, id, canonical) = match open_plain_dir(stage_path, "暂存目录") {
        Ok(v) => v,
        Err(DirErr::Link(m)) => return Err(failed(m)),
        Err(DirErr::Gone(_)) => {
            return Err(failed("暂存目录已被移除或替换，已停止发布"))
        }
        Err(DirErr::Other(m)) => {
            return Err(failed(format!("暂存目录校验失败：{m}")))
        }
    };
    if id != stage_id || canonical != stage_canonical {
        return Err(failed("暂存目录已被替换，已停止发布"));
    }
    let result = rename_dir_no_replace(stage_path, target_path);
    drop(handle);
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            let target_exists = fs::symlink_metadata(target_path).is_ok();
            if target_exists || is_already_exists_error(&e) {
                Err(changed(format!(
                    "{RECONFIRM}（目标路径已被占用：{}）",
                    target_path.display()
                )))
            } else {
                Err(failed(format!(
                    "发布克隆实例失败（{}）：{e}",
                    target_path.display()
                )))
            }
        }
    }
}

fn attach_residual(err: CloneError, residual: PathBuf) -> CloneError {
    let note = format!(
        "；暂存目录清理失败，残留路径：{}",
        residual.display()
    );
    match err {
        CloneError::Cancelled => failed(format!(
            "已取消{note}"
        )),
        CloneError::Failed(mut m) => {
            m.push_str(&note);
            CloneError::Failed(m)
        }
        CloneError::Changed(mut m) => {
            m.push_str(&note);
            CloneError::Changed(m)
        }
    }
}

pub(crate) fn clone_version(
    plan: ClonePlan,
    selected: &[String],
    prog: &Progress,
) -> Result<(), CloneError> {
    clone_version_with(plan, selected, prog, Faults::default())
}

fn clone_version_with(
    plan: ClonePlan,
    selected: &[String],
    prog: &Progress,
    mut faults: Faults,
) -> Result<(), CloneError> {
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    validate_source_name(&plan.source).map_err(failed)?;
    validate_target_name(&plan.target).map_err(failed)?;
    platform_publish_supported()?;
    let mut chosen_keys: HashSet<String> = HashSet::new();
    for key in selected {
        if !chosen_keys.insert(key.clone()) {
            return Err(failed(format!("重复的可选项：{key}")));
        }
    }
    let item_keys: HashSet<&str> = plan.items.iter().map(|i| i.key.as_str()).collect();
    for key in &chosen_keys {
        if !item_keys.contains(key.as_str()) {
            return Err(failed(format!("未知的可选项：{key}")));
        }
    }
    let guard_lock = clone_mutex()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if prog.cancelled() {
        return Err(CloneError::Cancelled);
    }
    let selected_groups: HashSet<String> = plan
        .items
        .iter()
        .filter(|i| chosen_keys.contains(&i.key))
        .map(|i| i.key.clone())
        .collect();
    let source_path = plan.snap.source_path.clone();
    let root_canon = plan.snap.root_canon.clone();
    let versions_path = plan.snap.versions_path.clone();
    let versions_canon = plan.snap.versions_canon.clone();

    prog.set_label("检查源实例");
    verify_source_snapshot(&plan, &selected_groups, prog)?;
    verify_target_free(&plan, prog)?;

    let chosen_outputs: Vec<&OutFile> = plan
        .snap
        .outputs
        .iter()
        .filter(|o| out_selected(o.group, &selected_groups))
        .collect();
    let mut total_bytes: u64 = 0;
    for out in &chosen_outputs {
        total_bytes = total_bytes
            .checked_add(out.size)
            .ok_or_else(|| failed("克隆内容总大小溢出"))?;
    }
    let free = faults
        .free_bytes
        .or_else(|| crate::util::free_space(&plan.game_root));
    if let Some(free) = free.filter(|&free| free < total_bytes) {
        return Err(failed(format!(
            "磁盘空间不足，无法克隆实例：需要 {total_bytes} 字节，可用 {free} 字节"
        )));
    }

    let mut expected_dirs: BTreeSet<String> = BTreeSet::new();
    for d in &plan.snap.dirs {
        if out_selected(d.group, &selected_groups) {
            expected_dirs.insert(d.rel.clone());
        }
    }
    for out in &chosen_outputs {
        let mut cur = out.rel.as_str();
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            if cur.is_empty() {
                break;
            }
            expected_dirs.insert(cur.to_string());
        }
    }
    let snapshot_dirs: Vec<String> = expected_dirs.iter().cloned().collect();
    for dir in snapshot_dirs {
        let mut cur = dir.as_str();
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            if !cur.is_empty() {
                expected_dirs.insert(cur.to_string());
            }
        }
    }

    let (stage_path, stage_canonical, stage_id) =
        create_staging_dir(&plan.game_root, &root_canon, &versions_canon, prog)?;
    let mut stage_guard =
        StagingGuard::new(stage_path.clone(), stage_canonical.clone(), stage_id);
    let body = (|| -> Result<(), CloneError> {
        copy_outputs_to_stage(
            &mut stage_guard,
            &chosen_outputs,
            &expected_dirs,
            total_bytes,
            prog,
            &mut faults,
        )?;
        if let Some(hook) = faults.after_copy.take() {
            hook(&source_path, &stage_path);
        }
        verify_source_snapshot(&plan, &selected_groups, prog)?;
        verify_staging(
            &stage_path,
            &stage_guard,
            &chosen_outputs,
            &expected_dirs,
            prog,
        )?;
        if let Some(hook) = faults.before_final_verify.take() {
            hook(&source_path, &stage_path);
        }
        verify_source_snapshot(&plan, &selected_groups, prog)?;
        verify_staging(
            &stage_path,
            &stage_guard,
            &chosen_outputs,
            &expected_dirs,
            prog,
        )?;
        verify_target_free(&plan, prog)?;
        if faults.cancel_before_publish {
            prog.cancel.store(true, Ordering::Relaxed);
        }
        if prog.cancelled() {
            return Err(CloneError::Cancelled);
        }
        let target_path = versions_path.join(&plan.target);
        publish_stage(
            &plan,
            &stage_path,
            &stage_canonical,
            stage_id,
            &target_path,
            prog,
        )?;
        if faults.cancel_after_publish {
            prog.cancel.store(true, Ordering::Relaxed);
        }
        Ok(())
    })();
    match body {
        Ok(()) => {
            let _ = stage_guard.disarm();
            drop(guard_lock);
            Ok(())
        }
        Err(err) => {
            let residual =
                stage_guard.cleanup(faults.during_cleanup.take());
            drop(guard_lock);
            Err(if let Some(p) = residual {
                attach_residual(err, p)
            } else {
                err
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(tag: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("仓库根目录")
            .join("Temp");
        fs::create_dir_all(&base).unwrap();
        let root = base.join(format!("g08-clone-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    fn write_json(path: &Path, value: &Value) {
        write(
            path,
            serde_json::to_string_pretty(value).unwrap().as_bytes(),
        );
    }

    fn vanilla_json(id: &str) -> Value {
        json!({
            "id": id,
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "assets": "5",
            "assetIndex": {"id": "5", "url": "https://example.invalid/5.json"},
            "downloads": {"client": {"url": "https://example.invalid/client.jar"}},
            "libraries": [{"name": "com.example:lib:1.0"}],
            "releaseTime": "2024-01-01T00:00:00+00:00",
            "time": "2024-01-01T00:00:00+00:00"
        })
    }

    fn make_vanilla(root: &Path, id: &str, jar: &[u8]) -> PathBuf {
        let dir = root.join("versions").join(id);
        write_json(&dir.join(format!("{id}.json")), &vanilla_json(id));
        write(&dir.join(format!("{id}.jar")), jar);
        dir
    }

    fn prog() -> Progress {
        Progress::new("克隆")
    }

    fn snapshot_tree(base: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
            let mut entries: Vec<_> = fs::read_dir(dir)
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
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.insert(rel, None);
                    walk(base, &path, out);
                } else {
                    out.insert(rel, Some(fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(base, base, &mut out);
        out
    }

    fn copy_dir_all(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let to = dst.join(entry.file_name());
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.is_dir() {
                copy_dir_all(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), &to).unwrap();
            }
        }
    }

    #[test]
    fn clone_plan_is_send_and_static() {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<ClonePlan>();
    }

    fn staging_none(root: &Path) -> bool {
        match fs::read_dir(root) {
            Ok(rd) => rd.filter_map(Result::ok).all(|e| {
                !e.file_name()
                    .to_string_lossy()
                    .starts_with(STAGE_PREFIX)
            }),
            Err(_) => true,
        }
    }

    #[test]
    fn clone_isolated_full_contents_and_independence() {
        let root = fixture("full");
        write(&root.join("libraries/shared.jar"), b"shared-lib");
        let src = root.join("versions/我的实例");
        write_json(&src.join("我的实例.json"), &vanilla_json("1.20.1"));
        write(&src.join("我的实例.jar"), b"client-jar-bytes");
        write_json(
            &src.join("glaze/install.json"),
            &json!({
                "schema": 1,
                "source": "modpack",
                "loader": {"kind": "fabric", "version": "0.16.0"},
                "base_id": "1.20.1",
                "mc_version": "1.20.1",
                "installed_at": "2026-01-01T00:00:00Z",
                "asset_index": "5",
                "asset_count": 1,
                "pack_name": "包",
                "pack_version": "1.0",
                "files": [
                    {"path": "versions/我的实例/我的实例.jar", "sha1": "aa", "size": 17},
                    {"path": "libraries/com/example/lib/1.0/lib-1.0.jar", "sha1": "bb", "size": 9},
                    {"path": "libraries/nested/versions/我的实例/我的实例.jar", "sha1": "cc", "size": 3}
                ],
                "unknown_future": {"keep": true}
            }),
        );
        write(&src.join("glaze/config.json"), b"{\"memory_mb\":4096}");
        write(&src.join("PCL/Setup.ini"), "CustomInfo:备注\r\n".as_bytes());
        write(&src.join("natives/sub/native.dll"), b"native");
        fs::create_dir_all(src.join("natives/空目录")).unwrap();
        write(&src.join("mods/sodium.jar"), b"sodium");
        write(&src.join("mods/disabled.jar.disabled"), b"disabled");
        write(&src.join("mods/nested/deep.jar"), b"deep");
        fs::create_dir_all(src.join("mods/empty-dir")).unwrap();
        write(
            &src.join("glaze/mod-locks.json"),
            b"{\"schema\":1,\"locks\":[\"mod:sodium\"]}",
        );
        write(&src.join("config/a.toml"), b"a");
        fs::create_dir_all(src.join("config/empty-config-dir")).unwrap();
        write(&src.join("defaultconfigs/b.toml"), b"b");
        write(&src.join("options.txt"), b"fov:90\n");
        write(&src.join("resourcepacks/rp.zip"), b"rp");
        write(&src.join("shaderpacks/sh.zip"), b"sh");
        write(&src.join("saves/世界/level.dat"), b"level");
        write(&src.join("screenshots/s1.png"), b"png");
        write(&src.join("logs/latest.log"), b"log");
        write(&src.join("logs/extra.txt"), b"log2");
        write(&src.join("glaze/mod-batches/tx/backup/x"), b"hist");

        let plan = plan_clone(&root, "我的实例", "副本", true, &prog()).unwrap();
        assert_eq!(plan.source(), "我的实例");
        assert_eq!(plan.target(), "副本");
        assert_eq!(plan.game_root(), root.as_path());
        assert!(plan.isolated());
        assert!(plan.required_bytes() > 0);
        let keys: Vec<&str> = plan.items().iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "mods",
                "config",
                "resourcepacks",
                "shaderpacks",
                "saves",
                "screenshots"
            ]
        );
        let mods = plan.items().iter().find(|i| i.key == "mods").unwrap();
        assert_eq!(mods.files, 4);
        assert!(mods.selected);
        assert_eq!(mods.label, "Mod");
        assert!(!plan.items().iter().find(|i| i.key == "saves").unwrap().selected);
        assert!(!plan.items().iter().find(|i| i.key == "screenshots").unwrap().selected);
        assert!(plan.warnings().iter().any(|w| w.contains("logs")), "{:?}", plan.warnings());
        assert!(
            plan.warnings().iter().any(|w| w.contains("mod-batches")),
            "{:?}",
            plan.warnings()
        );

        let selected: Vec<String> = plan.items().iter().map(|i| i.key.clone()).collect();
        clone_version(plan, &selected, &prog()).unwrap();
        let dst = root.join("versions/副本");
        let target_json: Value =
            serde_json::from_slice(&fs::read(dst.join("副本.json")).unwrap()).unwrap();
        assert_eq!(target_json["id"], "副本");
        assert_eq!(target_json["clientVersion"], "1.20.1");
        assert!(target_json.get("inheritsFrom").is_none());
        assert!(target_json.get("jar").is_none());
        assert_eq!(fs::read(dst.join("副本.jar")).unwrap(), b"client-jar-bytes");
        assert_eq!(fs::read(dst.join("natives/sub/native.dll")).unwrap(), b"native");
        assert!(dst.join("natives/空目录").is_dir());
        assert!(dst.join("mods/empty-dir").is_dir());
        assert_eq!(
            fs::read(dst.join("mods/disabled.jar.disabled")).unwrap(),
            b"disabled"
        );
        assert_eq!(fs::read(dst.join("mods/nested/deep.jar")).unwrap(), b"deep");
        assert_eq!(
            fs::read(dst.join("glaze/mod-locks.json")).unwrap(),
            b"{\"schema\":1,\"locks\":[\"mod:sodium\"]}"
        );
        assert_eq!(fs::read(dst.join("config/a.toml")).unwrap(), b"a");
        assert!(dst.join("config/empty-config-dir").is_dir());
        assert_eq!(fs::read(dst.join("defaultconfigs/b.toml")).unwrap(), b"b");
        assert_eq!(fs::read(dst.join("options.txt")).unwrap(), b"fov:90\n");
        assert_eq!(fs::read(dst.join("resourcepacks/rp.zip")).unwrap(), b"rp");
        assert_eq!(fs::read(dst.join("shaderpacks/sh.zip")).unwrap(), b"sh");
        assert_eq!(fs::read(dst.join("saves/世界/level.dat")).unwrap(), b"level");
        assert_eq!(fs::read(dst.join("screenshots/s1.png")).unwrap(), b"png");
        assert!(!dst.join("logs").exists());
        assert!(!dst.join("glaze/mod-batches").exists());
        assert_eq!(
            fs::read(dst.join("glaze/config.json")).unwrap(),
            b"{\"memory_mb\":4096}"
        );
        assert_eq!(
            fs::read(dst.join("PCL/Setup.ini")).unwrap(),
            "CustomInfo:备注\r\n".as_bytes()
        );
        let m: Value =
            serde_json::from_slice(&fs::read(dst.join("glaze/install.json")).unwrap()).unwrap();
        assert_eq!(m["base_id"], "1.20.1");
        assert_eq!(m["loader"]["kind"], "fabric");
        assert_eq!(m["pack_name"], "包");
        assert_eq!(m["pack_version"], "1.0");
        assert_eq!(m["schema"], 1);
        assert_eq!(m["unknown_future"]["keep"].as_bool(), Some(true));
        let files = m["files"].as_array().unwrap();
        assert_eq!(files[0]["path"], "versions/副本/副本.jar");
        assert_eq!(
            files[1]["path"],
            "libraries/com/example/lib/1.0/lib-1.0.jar"
        );
        assert_eq!(
            files[2]["path"],
            "libraries/nested/versions/我的实例/我的实例.jar"
        );
        assert_eq!(files[0]["sha1"], "aa");
        assert_eq!(files[0]["size"], 17);
        assert!(staging_none(&root));

        let before = crate::model::scan_versions(&root, &[]);
        assert!(before
            .iter()
            .any(|v| v.name == "我的实例" && v.mc == "1.20.1"));
        assert!(before
            .iter()
            .any(|v| v.name == "副本" && v.mc == "1.20.1" && v.loader_kind == "fabric"));

        let src_snap = snapshot_tree(&src);
        write(&dst.join("副本.jar"), b"changed-jar");
        write(&dst.join("mods/sodium.jar"), b"changed-mod");
        write(&dst.join("saves/世界/level.dat"), b"changed-level");
        write_json(
            &dst.join("副本.json"),
            &json!({"id": "副本", "clientVersion": "1.20.1"}),
        );
        assert_eq!(snapshot_tree(&src), src_snap);

        fs::remove_dir_all(&src).unwrap();
        let after = crate::model::scan_versions(&root, &[]);
        let found = after.iter().find(|v| v.name == "副本").unwrap();
        assert_eq!(found.mc, "1.20.1");
        assert_eq!(found.loader_kind, "fabric");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_empty_and_shared_modes() {
        let root = fixture("modes");
        let src = make_vanilla(&root, "源", b"jar");
        write(&src.join("mods/a.jar"), b"a");
        write(&src.join("glaze/mod-locks.json"), b"{}");
        write(&src.join("config/c.txt"), b"c");
        write(&src.join("options.txt"), b"o");
        write(&src.join("saves/w/l.dat"), b"s");

        let plan = plan_clone(&root, "源", "空选", true, &prog()).unwrap();
        clone_version(plan, &[], &prog()).unwrap();
        let dst = root.join("versions/空选");
        assert!(dst.join("空选.json").is_file());
        assert!(dst.join("空选.jar").is_file());
        assert!(!dst.join("mods").exists());
        assert!(!dst.join("config").exists());
        assert!(!dst.join("options.txt").exists());
        assert!(!dst.join("saves").exists());
        assert!(!dst.join("glaze/mod-locks.json").exists());

        let plan = plan_clone(&root, "源", "部分", true, &prog()).unwrap();
        clone_version(plan, &["config".to_string()], &prog()).unwrap();
        let dst = root.join("versions/部分");
        assert_eq!(fs::read(dst.join("config/c.txt")).unwrap(), b"c");
        assert_eq!(fs::read(dst.join("options.txt")).unwrap(), b"o");
        assert!(!dst.join("mods").exists());
        assert!(!dst.join("glaze/mod-locks.json").exists());

        let plan = plan_clone(&root, "源", "带锁", true, &prog()).unwrap();
        clone_version(plan, &["mods".to_string()], &prog()).unwrap();
        assert_eq!(
            fs::read(root.join("versions/带锁/glaze/mod-locks.json")).unwrap(),
            b"{}"
        );
        assert!(!root.join("versions/带锁/config").exists());

        let plan = plan_clone(&root, "源", "坏选择", true, &prog()).unwrap();
        let err = clone_version(plan, &["mods".to_string(), "mods".to_string()], &prog())
            .unwrap_err();
        assert!(matches!(err, CloneError::Failed(ref m) if m.contains("重复")));
        let plan = plan_clone(&root, "源", "坏选择2", true, &prog()).unwrap();
        let err = clone_version(plan, &["nope".to_string()], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Failed(ref m) if m.contains("未知")));
        assert!(!root.join("versions/坏选择").exists());
        assert!(!root.join("versions/坏选择2").exists());

        write(&root.join("mods/shared.jar"), b"shared");
        write(&root.join("saves/shared/l.dat"), b"sh");
        write(&root.join("config/shared.txt"), b"sc");
        write(&root.join("options.txt"), b"so");
        let shared_mods_before = snapshot_tree(&root.join("mods"));
        let shared_saves_before = snapshot_tree(&root.join("saves"));
        let plan = plan_clone(&root, "源", "共享副本", false, &prog()).unwrap();
        assert!(!plan.isolated());
        assert!(plan.items().is_empty());
        assert!(plan.warnings().iter().any(|w| w.contains("共享")), "{:?}", plan.warnings());
        assert!(plan.required_bytes() > 0);
        clone_version(plan, &[], &prog()).unwrap();
        let dst = root.join("versions/共享副本");
        assert!(dst.join("共享副本.json").is_file());
        assert_eq!(fs::read(dst.join("共享副本.jar")).unwrap(), b"jar");
        assert!(!dst.join("mods").exists());
        assert!(!dst.join("saves").exists());
        assert_eq!(snapshot_tree(&root.join("mods")), shared_mods_before);
        assert_eq!(snapshot_tree(&root.join("saves")), shared_saves_before);

        let plan = plan_clone(&root, "源", "共享2", false, &prog()).unwrap();
        let err = clone_version(plan, &["mods".to_string()], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Failed(ref m) if m.contains("未知")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn thin_inheritance_merges_and_no_manifest_supported() {
        let root = fixture("inherit");
        let base = root.join("versions/1.20.1");
        let mut bj = vanilla_json("1.20.1");
        bj["libraries"] = json!([{"name": "base:lib:1.0"}]);
        write_json(&base.join("1.20.1.json"), &bj);
        write(&base.join("1.20.1.jar"), b"base-jar");
        let child = root.join("versions/Chosen");
        write_json(
            &child.join("Chosen.json"),
            &json!({
                "id": "Chosen",
                "type": "release",
                "inheritsFrom": "1.20.1",
                "jar": "1.20.1",
                "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.16.0"}],
                "arguments": {"game": ["--fabric"], "jvm": ["-Dx=1"]},
                "unknownField": {"x": 1}
            }),
        );

        let plan = plan_clone(&root, "Chosen", "克隆体", true, &prog()).unwrap();
        assert!(plan.required_bytes() > 0);
        clone_version(plan, &[], &prog()).unwrap();
        let dst = root.join("versions/克隆体");
        let tj: Value =
            serde_json::from_slice(&fs::read(dst.join("克隆体.json")).unwrap()).unwrap();
        assert_eq!(tj["id"], "克隆体");
        assert_eq!(tj["clientVersion"], "1.20.1");
        assert!(tj.get("inheritsFrom").is_none());
        assert!(tj.get("jar").is_none());
        assert_eq!(
            tj["mainClass"],
            "net.fabricmc.loader.impl.launch.knot.KnotClient"
        );
        assert_eq!(tj["unknownField"]["x"], 1);
        let libs = tj["libraries"].as_array().unwrap();
        assert!(libs
            .iter()
            .any(|l| l["name"] == "net.fabricmc:fabric-loader:0.16.0"));
        assert!(libs.iter().any(|l| l["name"] == "base:lib:1.0"));
        assert_eq!(fs::read(dst.join("克隆体.jar")).unwrap(), b"base-jar");
        assert!(!dst.join("glaze/install.json").exists());

        let scanned = crate::model::scan_versions(&root, &[]);
        assert!(scanned
            .iter()
            .any(|v| v.name == "克隆体" && v.mc == "1.20.1" && v.loader_kind == "fabric"));
        fs::remove_dir_all(&child).unwrap();
        fs::remove_dir_all(&base).unwrap();
        let scanned = crate::model::scan_versions(&root, &[]);
        let v = scanned.iter().find(|v| v.name == "克隆体").unwrap();
        assert_eq!(v.mc, "1.20.1");
        assert_eq!(v.loader_kind, "fabric");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_invalid_names_and_existing_targets() {
        let root = fixture("names");
        make_vanilla(&root, "源", b"jar");
        let invalid = [
            "",
            " ",
            " 源",
            "源 ",
            ".隐藏",
            "a.",
            "a/b",
            "a\\b",
            "a:b",
            "CON",
            "con.txt",
            "COM¹",
            "LPT².log",
            "NUL .txt",
        ];
        for name in invalid {
            let err = plan_clone(&root, "源", name, true, &prog()).err().unwrap();
            assert!(
                matches!(err, CloneError::Failed(_)),
                "目标 {name:?} 应被拒绝：{err:?}"
            );
        }
        for src in ["", "../x", "a/b", ".."] {
            let err = plan_clone(&root, src, "新名字", true, &prog()).err().unwrap();
            assert!(matches!(err, CloneError::Failed(_)));
        }
        let dup = root.join("versions/AbC");
        fs::create_dir_all(&dup).unwrap();
        let err = plan_clone(&root, "源", "abc", true, &prog()).err().unwrap();
        assert!(matches!(err, CloneError::Failed(ref m) if m.contains("同名")), "{err:?}");
        let _ = fs::remove_dir_all(&dup);
        write(&root.join("versions/占位文件"), b"x");
        let err = plan_clone(&root, "源", "占位文件", true, &prog()).err().unwrap();
        assert!(matches!(err, CloneError::Failed(_)));
        fs::create_dir_all(root.join("versions/空占位")).unwrap();
        let err = plan_clone(&root, "源", "空占位", true, &prog()).err().unwrap();
        assert!(matches!(err, CloneError::Failed(_)));
        let err = plan_clone(&root, "源", "源", true, &prog()).err().unwrap();
        assert!(matches!(err, CloneError::Failed(_)));
        let long = "版".repeat(65);
        let err = plan_clone(&root, "源", &long, true, &prog()).err().unwrap();
        assert!(matches!(err, CloneError::Failed(_)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_record_migrates_only_when_isolated_owned() {
        let root = fixture("missing");
        let src = make_vanilla(&root, "源", b"jar");
        let rec = json!({
            "schema": 1,
            "name": "源",
            "isolated": true,
            "source": "modrinth",
            "pack": "包",
            "pack_version": "1",
            "mc": "1.20.1",
            "loader": "fabric",
            "loader_version": "0.16",
            "updated_at": "2026-01-01T00:00:00Z",
            "items": [{
                "key": "k",
                "source": "modrinth",
                "relative_path": "mods/a.jar",
                "reason": "缺失",
                "retryable": true
            }],
            "future": [1, 2]
        });
        write_json(&src.join("glaze/missing-files.json"), &rec);
        write(
            &src.join("glaze/missing-files.txt"),
            "以下文件没能自动下载，需要自己下载后放到对应位置：\n\nmods/a.jar\n".as_bytes(),
        );
        let plan = plan_clone(&root, "源", "副本", true, &prog()).unwrap();
        clone_version(plan, &[], &prog()).unwrap();
        let dst = root.join("versions/副本");
        let out: Value =
            serde_json::from_slice(&fs::read(dst.join("glaze/missing-files.json")).unwrap())
                .unwrap();
        assert_eq!(out["name"], "副本");
        assert_eq!(out["isolated"].as_bool(), Some(true));
        assert_eq!(out["schema"], 1);
        assert_eq!(out["pack"], "包");
        assert_eq!(out["future"][0], 1);
        assert_eq!(out["items"][0]["relative_path"], "mods/a.jar");
        assert!(dst.join("glaze/missing-files.txt").is_file());

        let src2 = make_vanilla(&root, "源2", b"jar2");
        write_json(
            &src2.join("glaze/missing-files.json"),
            &json!({"schema": 1, "name": "源2", "isolated": false, "items": []}),
        );
        let plan = plan_clone(&root, "源2", "副本2", true, &prog()).unwrap();
        assert!(
            plan.warnings().iter().any(|w| w.contains("缺件记录")),
            "{:?}",
            plan.warnings()
        );
        clone_version(plan, &[], &prog()).unwrap();
        assert!(!root.join("versions/副本2/glaze/missing-files.json").exists());

        let src3 = make_vanilla(&root, "源3", b"jar3");
        write_json(
            &src3.join("glaze/missing-files.json"),
            &json!({
                "schema": 1,
                "name": "源3",
                "isolated": true,
                "items": [{
                    "key": "k",
                    "relative_path": "../escape.jar",
                    "reason": "x",
                    "retryable": false
                }]
            }),
        );
        let plan = plan_clone(&root, "源3", "副本3", true, &prog()).unwrap();
        assert!(plan.warnings().iter().any(|w| w.contains("缺件记录")));
        clone_version(plan, &[], &prog()).unwrap();
        assert!(!root.join("versions/副本3/glaze/missing-files.json").exists());

        let src4 = make_vanilla(&root, "源4", b"jar4");
        write_json(
            &src4.join("glaze/missing-files.json"),
            &json!({"schema": 1, "name": "源4", "isolated": true, "items": []}),
        );
        let plan = plan_clone(&root, "源4", "副本4", false, &prog()).unwrap();
        assert!(plan.warnings().iter().any(|w| w.contains("缺件记录")));
        clone_version(plan, &[], &prog()).unwrap();
        assert!(!root.join("versions/副本4/glaze/missing-files.json").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn changed_source_target_and_staging_are_rejected() {
        let root = fixture("changed");
        let src = make_vanilla(&root, "源", b"jar");
        write(&src.join("mods/a.jar"), b"aaaa");
        write(&src.join("natives/n.dat"), b"nn");

        let plan = plan_clone(&root, "源", "副本1", true, &prog()).unwrap();
        write(&src.join("mods/a.jar"), b"bbbb");
        let err = clone_version(plan, &["mods".to_string()], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert!(!root.join("versions/副本1").exists());
        assert!(staging_none(&root));

        write(&src.join("mods/a.jar"), b"aaaa");
        let plan = plan_clone(&root, "源", "副本2", true, &prog()).unwrap();
        write(&src.join("mods/new.jar"), b"new");
        let err = clone_version(plan, &["mods".to_string()], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert!(!root.join("versions/副本2").exists());
        fs::remove_file(src.join("mods/new.jar")).unwrap();

        let plan = plan_clone(&root, "源", "副本3", true, &prog()).unwrap();
        write(&src.join("natives/extra.dat"), b"x");
        let err = clone_version(plan, &[], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert!(!root.join("versions/副本3").exists());
        fs::remove_file(src.join("natives/extra.dat")).unwrap();

        let plan = plan_clone(&root, "源", "副本4", true, &prog()).unwrap();
        let old = root.join("versions/源-old");
        match fs::rename(&src, &old) {
            Ok(()) => {
                copy_dir_all(&old, &src);
                let err = clone_version(plan, &[], &prog()).unwrap_err();
                assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
                let _ = fs::remove_dir_all(&old);
            }
            Err(e) => {
                // Windows 可能因该计划持有子目录句柄而拒绝重命名源目录。
                assert!(e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(32), "{e}");
                assert!(src.is_dir() && !old.exists());
                assert_eq!(fs::read(src.join("mods/a.jar")).unwrap(), b"aaaa");
                drop(plan);
            }
        }
        assert!(!root.join("versions/副本4").exists());

        let plan = plan_clone(&root, "源", "副本5", true, &prog()).unwrap();
        write(&root.join("versions/副本5/marker.txt"), b"external");
        let err = clone_version(plan, &[], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert_eq!(
            fs::read(root.join("versions/副本5/marker.txt")).unwrap(),
            b"external"
        );
        assert!(staging_none(&root));

        let plan = plan_clone(&root, "源", "副本6", true, &prog()).unwrap();
        let faults = Faults {
            after_copy: Some(Box::new(|_src, stage| {
                let f = stage.join("mods/a.jar");
                let len = fs::metadata(&f).unwrap().len();
                fs::write(&f, vec![b'z'; len as usize]).unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &["mods".to_string()], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("暂存")),
            "{err:?}"
        );
        assert!(!root.join("versions/副本6").exists());
        assert!(staging_none(&root));

        let plan = plan_clone(&root, "源", "副本7", true, &prog()).unwrap();
        let moved = root.join("moved-stage");
        let moved2 = moved.clone();
        let faults = Faults {
            after_copy: Some(Box::new(move |_src, stage| {
                fs::rename(stage, &moved2).unwrap();
                fs::create_dir(stage).unwrap();
                fs::write(stage.join("external.txt"), b"external").unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("残留路径")),
            "{err:?}"
        );
        assert!(!root.join("versions/副本7").exists());
        let external_kept = fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name().to_string_lossy().starts_with(STAGE_PREFIX)
                    && e.path().join("external.txt").is_file()
            });
        assert!(external_kept, "外部抢占的暂存目录不能被清理");
        assert!(moved.is_dir());

        let target8 = root.join("versions/副本8");
        let target8_hook = target8.clone();
        let plan = plan_clone(&root, "源", "副本8", true, &prog()).unwrap();
        let faults = Faults {
            before_final_verify: Some(Box::new(move |_src, _stage| {
                fs::create_dir_all(&target8_hook).unwrap();
                fs::write(target8_hook.join("marker.txt"), b"external").unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert_eq!(
            fs::read(target8.join("marker.txt")).unwrap(),
            b"external"
        );

        let mod_path = src.join("mods/a.jar");
        let plan = plan_clone(&root, "源", "副本9", true, &prog()).unwrap();
        let faults = Faults {
            before_final_verify: Some(Box::new(move |_src, _stage| {
                fs::write(&mod_path, b"zzzz").unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &["mods".to_string()], &prog(), faults).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert!(!root.join("versions/副本9").exists());

        let new_final = src.join("mods/new-final.jar");
        let plan = plan_clone(&root, "源", "副本9b", true, &prog()).unwrap();
        let faults = Faults {
            before_final_verify: Some(Box::new(move |_src, _stage| {
                fs::write(&new_final, b"new").unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &["mods".to_string()], &prog(), faults).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert!(!root.join("versions/副本9b").exists());
        fs::remove_file(src.join("mods/new-final.jar")).unwrap();

        let base = make_vanilla(&root, "1.20.1", b"base-jar");
        let child = root.join("versions/ParentChild");
        write_json(
            &child.join("ParentChild.json"),
            &json!({
                "id": "ParentChild",
                "inheritsFrom": "1.20.1",
                "libraries": []
            }),
        );
        let plan = plan_clone(&root, "ParentChild", "副本10", true, &prog()).unwrap();
        let old_base = root.join("versions/1.20.1-old");
        match fs::rename(&base, &old_base) {
            Ok(()) => {
                copy_dir_all(&old_base, &base);
                let err = clone_version(plan, &[], &prog()).unwrap_err();
                assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
            }
            Err(e) => {
                assert!(e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(32), "{e}");
                assert!(base.is_dir() && !old_base.exists());
                assert_eq!(fs::read(base.join("1.20.1.jar")).unwrap(), b"base-jar");
                drop(plan);
            }
        }
        assert!(!root.join("versions/副本10").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancellation_space_write_failure_and_concurrency() {
        let root = fixture("tx");
        let src = make_vanilla(&root, "源", b"jar-bytes");
        write(&src.join("mods/a.jar"), b"mod");

        let pr = prog();
        pr.cancel.store(true, Ordering::Relaxed);
        let err = plan_clone(&root, "源", "取消预览", true, &pr).unwrap_err();
        assert_eq!(err, CloneError::Cancelled);

        let plan = plan_clone(&root, "源", "取消复制", true, &prog()).unwrap();
        let pr = prog();
        let faults = Faults {
            cancel_after_last_chunk: true,
            ..Default::default()
        };
        let err =
            clone_version_with(plan, &["mods".to_string()], &pr, faults).unwrap_err();
        assert_eq!(err, CloneError::Cancelled);
        assert!(!root.join("versions/取消复制").exists());
        assert!(staging_none(&root));

        let plan = plan_clone(&root, "源", "取消发布", true, &prog()).unwrap();
        let faults = Faults {
            cancel_before_publish: true,
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert_eq!(err, CloneError::Cancelled);
        assert!(!root.join("versions/取消发布").exists());
        assert!(staging_none(&root));

        let plan = plan_clone(&root, "源", "发布后取消", true, &prog()).unwrap();
        let faults = Faults {
            cancel_after_publish: true,
            ..Default::default()
        };
        clone_version_with(plan, &[], &prog(), faults).unwrap();
        assert!(root.join("versions/发布后取消").is_dir());

        let plan = plan_clone(&root, "源", "空间不足", true, &prog()).unwrap();
        let faults = Faults {
            free_bytes: Some(1),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("空间")),
            "{err:?}"
        );
        assert!(!root.join("versions/空间不足").exists());

        let plan = plan_clone(&root, "源", "写入失败", true, &prog()).unwrap();
        let faults = Faults {
            write_fail_at: Some(0),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("写入")),
            "{err:?}"
        );
        assert!(!root.join("versions/写入失败").exists());
        assert!(staging_none(&root));

        let plan = plan_clone(&root, "源", "预取消", true, &prog()).unwrap();
        let pr = prog();
        pr.cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            clone_version(plan, &[], &pr).unwrap_err(),
            CloneError::Cancelled
        );

        let p1 = plan_clone(&root, "源", "并发", true, &prog()).unwrap();
        let p2 = plan_clone(&root, "源", "并发", true, &prog()).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier.clone();
        let t1 = std::thread::spawn(move || {
            b1.wait();
            clone_version(p1, &[], &prog())
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            clone_version(p2, &[], &prog())
        });
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert!(r1.is_ok() ^ r2.is_ok(), "{r1:?} / {r2:?}");
        assert!(root.join("versions/并发/并发.json").is_file());
        assert!(staging_none(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_inheritance_chains_are_rejected() {
        let root = fixture("chain");
        let a = root.join("versions/Child");
        write_json(
            &a.join("Child.json"),
            &json!({"id": "Child", "inheritsFrom": "NoSuch", "libraries": []}),
        );
        let err = plan_clone(&root, "Child", "CopyA", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("父版本") || m.contains("缺失")),
            "{err:?}"
        );
        let b = root.join("versions/Evil");
        write_json(
            &b.join("Evil.json"),
            &json!({"id": "Evil", "inheritsFrom": "../outside", "libraries": []}),
        );
        let err = plan_clone(&root, "Evil", "CopyB", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("路径") || m.contains("无效")),
            "{err:?}"
        );
        let c1 = root.join("versions/A");
        let c2 = root.join("versions/B");
        write_json(
            &c1.join("A.json"),
            &json!({"id": "A", "inheritsFrom": "B", "libraries": []}),
        );
        write_json(
            &c2.join("B.json"),
            &json!({"id": "B", "inheritsFrom": "A", "libraries": []}),
        );
        let err = plan_clone(&root, "A", "CopyC", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("循环")),
            "{err:?}"
        );
        let d = root.join("versions/NoJar");
        write_json(
            &d.join("NoJar.json"),
            &json!({"id": "1.20.1", "libraries": []}),
        );
        let err = plan_clone(&root, "NoJar", "CopyD", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("JAR") || m.contains("jar")),
            "{err:?}"
        );
        let e = root.join("versions/Amb");
        write_json(
            &e.join("Amb.json"),
            &json!({"id": "1.20.1", "jar": "Other", "libraries": []}),
        );
        write(&e.join("Amb.jar"), b"own");
        let o = root.join("versions/Other");
        write(&o.join("Other.jar"), b"other");
        let err = plan_clone(&root, "Amb", "CopyE", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("歧义")),
            "{err:?}"
        );
        let f = root.join("versions/BadJarRef");
        write_json(
            &f.join("BadJarRef.json"),
            &json!({"id": "1.20.1", "jar": "CON", "libraries": []}),
        );
        write(&f.join("BadJarRef.jar"), b"own");
        let err = plan_clone(&root, "BadJarRef", "CopyF", true, &prog())
            .err()
            .unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("路径无效")),
            "{err:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mc_version_equal_to_target_is_not_dropped() {
        let root = fixture("mc-target");
        let dir = root.join("versions/旧名");
        let mut j = vanilla_json("1.20.1");
        j["id"] = json!("旧名");
        j["clientVersion"] = json!("1.20.1");
        write_json(&dir.join("旧名.json"), &j);
        write(&dir.join("旧名.jar"), b"jar");
        let plan = plan_clone(&root, "旧名", "1.20.1", true, &prog()).unwrap();
        clone_version(plan, &[], &prog()).unwrap();
        let dst = root.join("versions/1.20.1");
        let tj: Value = serde_json::from_slice(&fs::read(dst.join("1.20.1.json")).unwrap())
            .unwrap();
        assert_eq!(tj["id"], "1.20.1");
        assert_eq!(tj["clientVersion"], "1.20.1");
        let scanned = crate::model::scan_versions(&root, &[]);
        assert!(scanned
            .iter()
            .any(|v| v.name == "1.20.1" && v.mc == "1.20.1"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_rewrites_exact_self_and_selected_parent_jar_only() {
        let root = fixture("manifest");
        let base = root.join("versions/1.20.1");
        write_json(&base.join("1.20.1.json"), &vanilla_json("1.20.1"));
        write(&base.join("1.20.1.jar"), b"base");
        let child = root.join("versions/Thin");
        write_json(
            &child.join("Thin.json"),
            &json!({"id": "Thin", "inheritsFrom": "1.20.1", "libraries": []}),
        );
        write_json(
            &child.join("glaze/install.json"),
            &json!({
                "schema": 1,
                "source": "modpack",
                "loader": {"kind": "fabric", "version": "1"},
                "base_id": "1.20.1",
                "mc_version": "1.20.1",
                "installed_at": "x",
                "asset_index": "5",
                "asset_count": 1,
                "pack_name": "包",
                "pack_version": "1",
                "files": [
                    {"path": "versions/1.20.1/1.20.1.jar", "sha1": "aa", "size": 4},
                    {"path": "versions/sub/versions/1.20.1/1.20.1.jar", "sha1": "bb", "size": 4},
                    {"path": "versions/Thin/Thin.json", "sha1": "cc", "size": 4},
                    {"path": "libraries/com/foo.jar", "sha1": "dd", "size": 4}
                ]
            }),
        );
        let plan = plan_clone(&root, "Thin", "薄副本", true, &prog()).unwrap();
        clone_version(plan, &[], &prog()).unwrap();
        let dst = root.join("versions/薄副本");
        let m: Value =
            serde_json::from_slice(&fs::read(dst.join("glaze/install.json")).unwrap()).unwrap();
        assert_eq!(m["base_id"], "1.20.1");
        assert_eq!(m["loader"]["kind"], "fabric");
        assert_eq!(m["source"], "modpack");
        assert_eq!(m["pack_name"], "包");
        let files = m["files"].as_array().unwrap();
        assert_eq!(files[0]["path"], "versions/薄副本/薄副本.jar");
        assert_eq!(files[1]["path"], "versions/sub/versions/1.20.1/1.20.1.jar");
        assert_eq!(files[2]["path"], "versions/薄副本/薄副本.json");
        assert_eq!(files[3]["path"], "libraries/com/foo.jar");
        assert_eq!(fs::read(dst.join("薄副本.jar")).unwrap(), b"base");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_content_replacement_and_hardlink_are_rejected() {
        let root = fixture("identity");
        let src = make_vanilla(&root, "源", b"jar");
        write(&src.join("mods/a.jar"), b"aaaa");
        let plan = plan_clone(&root, "源", "同内容替换", true, &prog()).unwrap();
        let old = root.join("a-old.jar");
        fs::rename(src.join("mods/a.jar"), &old).unwrap();
        write(&src.join("mods/a.jar"), b"aaaa");
        let err = clone_version(plan, &["mods".to_string()], &prog()).unwrap_err();
        assert!(matches!(err, CloneError::Changed(_)), "{err:?}");
        assert!(!root.join("versions/同内容替换").exists());
        fs::remove_file(&old).unwrap();

        let src_jar = src.join("源.jar");
        let plan = plan_clone(&root, "源", "硬链接", true, &prog()).unwrap();
        let faults = Faults {
            after_copy: Some(Box::new(move |_src, stage| {
                let dst = stage.join("硬链接.jar");
                fs::remove_file(&dst).unwrap();
                fs::hard_link(&src_jar, &dst).unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("暂存")),
            "{err:?}"
        );
        assert!(!root.join("versions/硬链接").exists());
        assert!(root.join("versions/源/源.jar").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn external_stage_entries_are_preserved_during_cleanup() {
        let root = fixture("cleanup");
        make_vanilla(&root, "源", b"jar");
        let faults = Faults {
            after_copy: Some(Box::new(|_src, stage| {
                fs::write(stage.join("external.txt"), b"external").unwrap();
            })),
            ..Default::default()
        };
        let plan = plan_clone(&root, "源", "外部条目", true, &prog()).unwrap();
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("残留路径")),
            "{err:?}"
        );
        assert!(!root.join("versions/外部条目").exists());
        let stage_path = fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(STAGE_PREFIX)
            })
            .map(|e| e.path())
            .expect("应保留暂存目录");
        assert_eq!(
            fs::read(stage_path.join("external.txt")).unwrap(),
            b"external"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn final_verify_rechecks_staged_set_after_hook() {
        let root = fixture("final");
        make_vanilla(&root, "源", b"jar");
        let plan = plan_clone(&root, "源", "最终篡改", true, &prog()).unwrap();
        let faults = Faults {
            before_final_verify: Some(Box::new(|_src, stage| {
                let f = stage.join("最终篡改.json");
                let len = fs::metadata(&f).unwrap().len() as usize;
                fs::write(&f, vec![b' '; len]).unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("暂存")),
            "{err:?}"
        );
        assert!(!root.join("versions/最终篡改").exists());
        assert!(staging_none(&root));

        let plan = plan_clone(&root, "源", "最终插入", true, &prog()).unwrap();
        let faults = Faults {
            before_final_verify: Some(Box::new(|_src, stage| {
                fs::write(stage.join("inserted.txt"), b"x").unwrap();
            })),
            ..Default::default()
        };
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("残留路径")),
            "{err:?}"
        );
        assert!(!root.join("versions/最终插入").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn parent_replacement_between_check_and_create_is_blocked() {
        let root = fixture("stage-locked");
        let src = make_vanilla(&root, "源", b"jar");
        write(&src.join("mods/a.jar"), b"mod");
        let outside = root.join("outside-stage");
        write(&outside.join("marker.txt"), b"marker");
        let outside2 = outside.clone();
        let attempt_blocked = std::sync::Arc::new(std::sync::Mutex::new(None));
        let attempt_blocked2 = attempt_blocked.clone();
        let faults = Faults {
            after_parent_check: Some(Box::new(move |stage| {
                let mods = stage.join("mods");
                if !mods.is_dir() {
                    *attempt_blocked2.lock().unwrap() = Some(false);
                    return;
                }
                let moved = stage.join("mods-moved");
                let result = fs::rename(&mods, &moved);
                if result.is_ok() {
                    make_junction(&mods, &outside2);
                }
                *attempt_blocked2.lock().unwrap() = Some(result.is_err());
            })),
            ..Default::default()
        };
        let plan = plan_clone(&root, "源", "父路径保护", true, &prog()).unwrap();
        clone_version_with(plan, &["mods".to_string()], &prog(), faults).unwrap();
        assert!(
            matches!(*attempt_blocked.lock().unwrap(), Some(true)),
            "校验与创建之间替换父目录的尝试必须被保护句柄阻止"
        );
        assert_eq!(
            fs::read(root.join("versions/父路径保护/mods/a.jar")).unwrap(),
            b"mod"
        );
        assert!(outside.join("marker.txt").is_file());
        assert!(!outside.join("a.jar").exists());
        assert!(!outside.join("mods").exists());
        assert!(staging_none(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_race_external_entry_is_preserved() {
        let root = fixture("cleanup-race");
        make_vanilla(&root, "源", b"jar");
        let stage_seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let stage_seen2 = stage_seen.clone();
        let faults = Faults {
            cancel_before_publish: true,
            during_cleanup: Some(Box::new(move |stage| {
                fs::write(stage.join("race.txt"), b"racy").unwrap();
                *stage_seen2.lock().unwrap() = Some(stage.to_path_buf());
            })),
            ..Default::default()
        };
        let plan = plan_clone(&root, "源", "清理竞态", true, &prog()).unwrap();
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("残留路径")),
            "{err:?}"
        );
        assert!(!root.join("versions/清理竞态").exists());
        let stage = stage_seen.lock().unwrap().clone().unwrap();
        assert_eq!(fs::read(stage.join("race.txt")).unwrap(), b"racy");
        assert!(stage.is_dir());

        let stage_seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let stage_seen2 = stage_seen.clone();
        let faults = Faults {
            cancel_before_publish: true,
            during_cleanup: Some(Box::new(move |stage| {
                let p = stage.join("清理替换竞态.json");
                fs::remove_file(&p).unwrap();
                fs::write(&p, b"external-json").unwrap();
                *stage_seen2.lock().unwrap() = Some(stage.to_path_buf());
            })),
            ..Default::default()
        };
        let plan = plan_clone(&root, "源", "清理替换竞态", true, &prog()).unwrap();
        let err = clone_version_with(plan, &[], &prog(), faults).unwrap_err();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("残留路径")),
            "{err:?}"
        );
        assert!(!root.join("versions/清理替换竞态").exists());
        let stage = stage_seen.lock().unwrap().clone().unwrap();
        assert_eq!(
            fs::read(stage.join("清理替换竞态.json")).unwrap(),
            b"external-json"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unfinished_mod_batch_blocks_preview_without_recovering() {
        let root = fixture("g07");
        let src = make_vanilla(&root, "源", b"jar");
        fs::create_dir_all(src.join("mods")).unwrap();
        write(&src.join("mods/a.jar"), b"mod");
        let tx_id = uuid::Uuid::new_v4().to_string();
        let tx = src.join("glaze/mod-batches").join(&tx_id);
        let instance_key = fs::canonicalize(&src)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mods_key = fs::canonicalize(src.join("mods"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        write_json(
            &tx.join("manifest.json"),
            &json!({
                "schema": 1,
                "tx_id": tx_id,
                "instance": instance_key.clone(),
                "mods_dir": mods_key.clone(),
                "mc": "1.20.1",
                "loader": "fabric",
                "status": "applying",
                "created_at": 1,
                "locks": [],
                "items": [],
                "after": []
            }),
        );
        let err = plan_clone(&root, "源", "副本", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("恢复")),
            "{err:?}"
        );
        assert!(tx.join("manifest.json").is_file());
        assert!(!root.join("versions/副本").exists());

        fs::remove_dir_all(&tx).unwrap();
        let committed_id = uuid::Uuid::new_v4().to_string();
        let committed = src.join("glaze/mod-batches").join(&committed_id);
        write_json(
            &committed.join("manifest.json"),
            &json!({
                "schema": 1,
                "tx_id": committed_id,
                "instance": instance_key,
                "mods_dir": mods_key,
                "mc": "1.20.1",
                "loader": "fabric",
                "status": "committed",
                "created_at": 2,
                "locks": [],
                "items": [],
                "after": []
            }),
        );
        let plan = plan_clone(&root, "源", "副本", true, &prog()).unwrap();
        assert!(plan
            .warnings()
            .iter()
            .any(|w| w.contains("mod-batches")));
        clone_version(plan, &[], &prog()).unwrap();
        assert!(!root.join("versions/副本/glaze/mod-batches").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    fn make_junction(link: &Path, target: &Path) {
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
    fn junctions_in_source_groups_target_and_parent_are_rejected() {
        let root = fixture("junction");
        make_vanilla(&root, "源", b"jar");
        let outside = root.join("outside");
        write(&outside.join("evil.txt"), b"evil");
        let mods = root.join("versions/源/mods");
        make_junction(&mods, &outside);
        let err = plan_clone(&root, "源", "副本", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("联接点") || m.contains("链接")),
            "{err:?}"
        );
        fs::remove_dir(&mods).unwrap();

        let saves = root.join("versions/源/saves");
        fs::create_dir_all(&saves).unwrap();
        let nested = saves.join("link");
        make_junction(&nested, &outside);
        let err = plan_clone(&root, "源", "副本", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("联接点") || m.contains("链接")),
            "{err:?}"
        );
        fs::remove_dir(&nested).unwrap();
        let _ = fs::remove_dir_all(&saves);

        let link_src = root.join("versions/链接源");
        make_junction(&link_src, &outside);
        let err = plan_clone(&root, "链接源", "副本2", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("联接点") || m.contains("链接")),
            "{err:?}"
        );
        fs::remove_dir(&link_src).unwrap();

        let target_link = root.join("versions/目标链接");
        make_junction(&target_link, &outside);
        let err = plan_clone(&root, "源", "目标链接", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("同名") || m.contains("存在")),
            "{err:?}"
        );
        assert!(outside.join("evil.txt").is_file());
        fs::remove_dir(&target_link).unwrap();

        let outside_base = root.join("outside-base");
        write(&outside_base.join("1.20.1.json"), br#"{"id":"1.20.1","libraries":[]}"#);
        write(&outside_base.join("1.20.1.jar"), b"jar");
        make_junction(&root.join("versions/1.20.1"), &outside_base);
        let child = root.join("versions/Thin");
        write_json(
            &child.join("Thin.json"),
            &json!({"id": "Thin", "inheritsFrom": "1.20.1", "libraries": []}),
        );
        let err = plan_clone(&root, "Thin", "ThinCopy", true, &prog()).err().unwrap();
        assert!(
            matches!(err, CloneError::Failed(ref m) if m.contains("联接点") || m.contains("链接") || m.contains("无效")),
            "{err:?}"
        );
        assert!(outside_base.join("1.20.1.jar").is_file());
        fs::remove_dir(root.join("versions/1.20.1")).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
