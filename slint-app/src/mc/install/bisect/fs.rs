//! G12 安全文件原语：目录锁、同句柄身份/摘要、无覆盖改名、日志原子发布。
//!
//! 所有执行路径只使用本地普通目录与普通文件；拒绝联接点、符号链接、
//! 非普通条目、硬链接（链接数必须为 1）和跨卷文件。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::Error;
use crate::mc::install::cloning::{self, DirErr};
use crate::net::Progress;

pub(crate) const MAX_MOD_FILES: usize = 4096;
/// 首版可执行的 Journal 文件总数与候选（已启用可分组的 Mod）数量上限。
/// 日志每条都是完整快照；限制首版规模以保证最坏情况下的日志与恢复预算有界。
pub(crate) const MAX_BISECT_FILES: usize = 128;
pub(crate) const MAX_BISECT_CANDIDATES: usize = 48;
pub(crate) const MAX_JOURNAL_RECORDS: usize = 8192;
/// 单条日志文件上限。
pub(crate) const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
/// 单个事务日志总字节上限（读取流式校验并受此约束）。
pub(crate) const MAX_JOURNAL_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct DirId {
    pub(crate) volume: u64,
    pub(crate) index: u64,
}

impl From<cloning::FileId> for DirId {
    fn from(id: cloning::FileId) -> Self {
        Self {
            volume: id.volume,
            index: id.index,
        }
    }
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    crate::mc::install::safe_fs::same_path(a, b)
}

pub(crate) fn path_to_string(path: &Path, what: &str) -> Result<String, Error> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::UnsafePath(format!("{what}路径包含无法安全记录的非 UTF-8 字符")))
}

pub(crate) fn absolutize(path: &Path) -> Result<PathBuf, Error> {
    if path.as_os_str().is_empty() {
        return Err(Error::InvalidState("路径为空".into()));
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| Error::Failed(format!("无法解析当前目录：{e}")))
    }
}

pub(crate) fn pin_local(path: &Path) -> Result<Vec<fs::File>, Error> {
    let abs = absolutize(path)?;
    crate::mc::install::safe_fs::local_dir_pins(&abs)
        .ok_or_else(|| Error::UnsafePath(format!("路径或上级目录不安全：{}", abs.display())))
}

pub(crate) fn map_dir_err(err: DirErr, what: &str) -> Error {
    match err {
        DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
            Error::UnsafePath(format!("{what}：{}", crate::mc::install::safe_fs::sanitize_text(&m, 180)))
        }
    }
}

pub(crate) fn open_dir_locked(
    path: &Path,
    what: &str,
) -> Result<(fs::File, DirId, PathBuf), Error> {
    let (handle, id, canonical) =
        cloning::open_plain_dir_locked(path, what).map_err(|e| map_dir_err(e, what))?;
    Ok((handle, DirId { volume: id.0, index: id.1 }, canonical))
}

/// 读取已持有目录句柄的身份，用于确认句柄仍指向同一目录。
pub(crate) fn dir_handle_id(handle: &fs::File, what: &str) -> Result<DirId, Error> {
    let (id, _links) = cloning::file_identity_links(handle)
        .map_err(|e| Error::Failed(format!("读取{what}句柄身份失败：{e}")))?;
    Ok(DirId::from(id))
}

pub(crate) fn file_identity_links_checked(
    file: &fs::File,
    what: &str,
) -> Result<(DirId, u32), Error> {
    let (id, links) = cloning::file_identity_links(file)
        .map_err(|e| Error::Failed(format!("读取{what}文件身份失败：{e}")))?;
    Ok((DirId::from(id), links))
}

pub(crate) fn canonical_child(root: &Path, rel: &str) -> PathBuf {
    cloning::canonical_child(root, rel)
}

pub(crate) struct LockedFile {
    pub(crate) file: fs::File,
    pub(crate) identity: DirId,
    pub(crate) links: u32,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex(&h.finalize())
}

#[cfg(windows)]
fn open_file_handle(path: &Path, what: &str, delete_access: bool) -> Result<fs::File, Error> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    const GENERIC_READ: u32 = 0x8000_0000;
    const ACCESS_DELETE: u32 = 0x0001_0000;
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::PlanStale(format!("找不到{what}：{}", path.display())))
        }
        Err(e) => return Err(Error::Failed(format!("检查{what}失败：{e}"))),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(Error::UnsafePath(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(Error::UnsafePath(format!(
            "{what} {} 不是普通文件",
            path.display()
        )));
    }
    let mut options = fs::OpenOptions::new();
    let access = if delete_access {
        GENERIC_READ | ACCESS_DELETE
    } else {
        GENERIC_READ
    };
    options.access_mode(access);
    // 拒绝共享写入与删除；句柄自身持有需要的读取/删除访问。
    options.share_mode(FILE_SHARE_READ);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::PlanStale(format!("找不到{what}：{}", path.display())))
        }
        Err(e) => {
            return Err(Error::Failed(format!(
                "无法独占只读打开{what} {}：{e}",
                path.display()
            )))
        }
    };
    let meta2 = file
        .metadata()
        .map_err(|e| Error::Failed(format!("检查{what}句柄失败：{e}")))?;
    if cloning::is_reparse(&meta2) || !meta2.is_file() {
        return Err(Error::UnsafePath(format!(
            "{what} {} 不是普通文件或重解析点",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(not(windows))]
fn open_file_handle(path: &Path, what: &str, _delete_access: bool) -> Result<fs::File, Error> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::PlanStale(format!("找不到{what}：{}", path.display())))
        }
        Err(e) => return Err(Error::Failed(format!("检查{what}失败：{e}"))),
    };
    if meta.file_type().is_symlink() {
        return Err(Error::UnsafePath(format!(
            "{what} {} 是符号链接，已拒绝",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(Error::UnsafePath(format!(
            "{what} {} 不是普通文件",
            path.display()
        )));
    }
    fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| Error::Failed(format!("打开{what}失败：{e}")))
}

fn raw_file_identity_links(file: &fs::File, what: &str) -> Result<(DirId, u32), Error> {
    let (id, links) = cloning::file_identity_links(file)
        .map_err(|e| Error::Failed(format!("读取{what}文件身份失败：{e}")))?;
    Ok((DirId::from(id), links))
}

pub(crate) fn open_locked_file(
    path: &Path,
    what: &str,
    delete_access: bool,
) -> Result<LockedFile, Error> {
    open_locked_file_impl(path, what, delete_access, None)
}

pub(crate) fn open_locked_file_progress(
    path: &Path,
    what: &str,
    delete_access: bool,
    progress: &Progress,
) -> Result<LockedFile, Error> {
    open_locked_file_impl(path, what, delete_access, Some(progress))
}

fn open_locked_file_impl(
    path: &Path,
    what: &str,
    delete_access: bool,
    progress: Option<&Progress>,
) -> Result<LockedFile, Error> {
    let mut file = open_file_handle(path, what, delete_access)?;
    let meta = file
        .metadata()
        .map_err(|e| Error::Failed(format!("检查{what}失败：{e}")))?;
    let (identity, links) = raw_file_identity_links(&file, what)?;
    let size = meta.len();
    if size > u64::MAX / 2 {
        return Err(Error::UnsafePath(format!("{what}大小异常")));
    }
    let (total, sha256) = hash_handle(&mut file, what, progress)?;
    if total != size {
        return Err(Error::PlanStale(format!(
            "{what}在读取期间大小发生变化"
        )));
    }
    let (id2, links2) = raw_file_identity_links(&file, what)?;
    if id2 != identity || links2 != links {
        return Err(Error::PlanStale(format!(
            "{what}在读取期间身份发生变化"
        )));
    }
    Ok(LockedFile {
        file,
        identity,
        links,
        size,
        sha256,
    })
}

pub(crate) fn hash_handle(
    file: &mut fs::File,
    what: &str,
    progress: Option<&Progress>,
) -> Result<(u64, String), Error> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::Failed(format!("定位{what}失败：{e}")))?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if progress.is_some_and(|p| p.cancelled()) {
            return Err(Error::Cancelled);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| Error::Failed(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| Error::Failed(format!("{what}大小溢出")))?;
        hasher.update(&chunk[..n]);
    }
    Ok((total, hex(&hasher.finalize())))
}

pub(crate) fn read_handle_bounded(
    file: &mut fs::File,
    max: u64,
    what: &str,
) -> Result<Vec<u8>, Error> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::Failed(format!("定位{what}失败：{e}")))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut chunk)
            .map_err(|e| Error::Failed(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        if buf.len() as u64 + n as u64 > max {
            return Err(Error::UnsafePath(format!("{what}超过读取上限")));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

pub(crate) fn verify_file_identity(
    path: &Path,
    expected: &super::journal::JournalFile,
    progress: Option<&Progress>,
) -> Result<(), Error> {
    let expected_id = DirId {
        volume: expected.volume,
        index: expected.index,
    };
    let mut locked = open_locked_file(path, "Mod 文件", true)?;
    if locked.links != 1 {
        return Err(Error::UnsafePath("Mod 文件链接数不是 1".into()));
    }
    if locked.identity != expected_id
        || locked.size != expected.size
        || locked.sha256 != expected.sha256
    {
        return Err(Error::PlanStale(format!(
            "文件 {} 的身份、大小或摘要已变化",
            expected.original_name
        )));
    }
    if progress.is_some_and(|p| p.cancelled()) {
        return Err(Error::Cancelled);
    }
    let (total, sha) = hash_handle(&mut locked.file, "Mod 文件", progress)?;
    let (id2, links2) = raw_file_identity_links(&locked.file, "Mod 文件")?;
    if total != expected.size
        || sha != expected.sha256
        || links2 != 1
        || id2 != expected_id
    {
        return Err(Error::PlanStale(format!(
            "文件 {} 在复核期间发生变化",
            expected.original_name
        )));
    }
    Ok(())
}

pub(crate) fn ensure_target_absent(path: &Path, what: &str) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                Err(Error::UnsafePath(format!(
                    "目标{what} {} 是符号链接或联接点，拒绝覆盖",
                    path.display()
                )))
            } else {
                Err(Error::PlanStale(format!(
                    "目标{what} {} 已存在，拒绝覆盖",
                    path.display()
                )))
            }
        }
        Err(e) => Err(Error::Failed(format!("检查目标{what}失败：{e}"))),
    }
}

fn rename_handle(file: &fs::File, target_abs: &Path) -> Result<(), Error> {
    let io = crate::mc::install::safe_fs::rename_handle_noreplace(file, target_abs);
    match io {
        Ok(()) => Ok(()),
        Err(e) => {
            let raw = e.raw_os_error();
            if e.kind() == std::io::ErrorKind::AlreadyExists || matches!(raw, Some(80) | Some(183)) {
                Err(Error::PlanStale(format!(
                    "重命名目标已存在，拒绝覆盖：{}",
                    target_abs.display()
                )))
            } else {
                Err(Error::Failed(format!(
                    "无覆盖重命名失败（{}）：{e}",
                    target_abs.display()
                )))
            }
        }
    }
}

/// 同一句柄验证身份/摘要后执行无覆盖改名，并在改名后独立复核目标身份与源路径。
#[allow(clippy::too_many_arguments)]
pub(crate) fn rename_verified(
    from_abs: &Path,
    to_abs: &Path,
    expected_volume: u64,
    expected_index: u64,
    expected_size: u64,
    expected_sha: &str,
    what: &str,
    progress: Option<&Progress>,
) -> Result<(), Error> {
    let expected_id = DirId {
        volume: expected_volume,
        index: expected_index,
    };
    let mut locked = open_locked_file(from_abs, what, true)?;
    if locked.links != 1 || locked.identity != expected_id {
        return Err(Error::PlanStale(format!(
            "{what}文件身份或链接数已变化，已拒绝改名"
        )));
    }
    if locked.size != expected_size || locked.sha256 != expected_sha {
        return Err(Error::PlanStale(format!(
            "{what}文件内容摘要已变化，已拒绝改名"
        )));
    }
    ensure_target_absent(to_abs, what)?;
    if progress.is_some_and(|p| p.cancelled()) {
        return Err(Error::Cancelled);
    }
    rename_handle(&locked.file, to_abs)?;
    let (id_after, links_after) = raw_file_identity_links(&locked.file, what)?;
    if id_after != expected_id || links_after != 1 {
        return Err(Error::RecoveryRequired(format!(
            "{what}改名后句柄身份异常，需要人工检查"
        )));
    }
    let (total_after, sha_after) = hash_handle(&mut locked.file, what, None)?;
    if total_after != expected_size || sha_after != expected_sha {
        return Err(Error::RecoveryRequired(format!(
            "{what}改名后内容摘要异常，需要人工检查"
        )));
    }
    match fs::symlink_metadata(from_abs) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                return Err(Error::RecoveryRequired(format!(
                    "改名后源路径出现链接，{}",
                    from_abs.display()
                )));
            }
            return Err(Error::RecoveryRequired(format!(
                "改名后源路径仍被占用：{}",
                from_abs.display()
            )));
        }
        Err(_) => {
            return Err(Error::RecoveryRequired(format!(
                "改名后无法确认源路径状态：{}",
                from_abs.display()
            )));
        }
    }
    drop(locked);
    let target = open_locked_file(to_abs, what, false)?;
    if target.links != 1 || target.identity != expected_id {
        return Err(Error::RecoveryRequired(format!(
            "改名后目标身份或链接数不一致：{}",
            to_abs.display()
        )));
    }
    if target.size != expected_size || target.sha256 != expected_sha {
        return Err(Error::RecoveryRequired(format!(
            "改名后目标摘要不一致：{}",
            to_abs.display()
        )));
    }
    drop(target);
    match fs::symlink_metadata(from_abs) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(Error::RecoveryRequired(format!(
            "改名完成后源路径被外来条目占用：{}",
            from_abs.display()
        ))),
    }
}

#[cfg(windows)]
fn mark_delete_handle(file: &fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    let info = [1u8; 1];
    // FileDispositionInfo = 4
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            4,
            &info as *const [u8; 1] as *const core::ffi::c_void,
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn mark_delete_handle(_file: &fs::File) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported",
    ))
}

#[cfg(windows)]
pub(crate) fn create_dir_atomic(
    parent_handle: &fs::File,
    parent_path: &Path,
    parent_canonical: &Path,
    name: &str,
) -> Result<(fs::File, DirId, PathBuf), Error> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{HANDLE, RtlNtStatusToDosError, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::IO::{IO_STATUS_BLOCK, IO_STATUS_BLOCK_0};
    crate::mc::install::safe_fs::validate_segment(name)
        .map_err(|e| Error::UnsafePath(format!("目录名不安全：{e}")))?;
    let mut wide: Vec<u16> = std::ffi::OsStr::new(name).encode_wide().collect();
    let len = u16::try_from(
        wide.len()
            .checked_mul(2)
            .ok_or_else(|| Error::Failed("目录名过长".into()))?,
    )
    .map_err(|_| Error::Failed("目录名过长".into()))?;
    let unicode = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: wide.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent_handle.as_raw_handle() as HANDLE,
        ObjectName: &unicode,
        Attributes: 0x40,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut raw: HANDLE = std::ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK {
        Anonymous: IO_STATUS_BLOCK_0 { Status: 0 },
        Information: 0,
    };
    let status = unsafe {
        NtCreateFile(
            &mut raw,
            FILE_GENERIC_READ,
            &attrs,
            &mut status_block,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status < 0 {
        let code = unsafe { RtlNtStatusToDosError(status) } as i32;
        if matches!(code, 80 | 183) {
            return Err(Error::PlanStale(format!("目录已存在：{name}")));
        }
        return Err(Error::Failed(format!(
            "创建目录失败（{}）：{}",
            name,
            std::io::Error::from_raw_os_error(code)
        )));
    }
    if raw.is_null() {
        return Err(Error::Failed("创建目录未返回句柄".into()));
    }
    // SAFETY: 成功的 NtCreateFile 返回归属当前调用的同步句柄。
    let handle = unsafe { fs::File::from_raw_handle(raw as _) };
    let meta = handle
        .metadata()
        .map_err(|e| Error::Failed(format!("检查新建目录失败：{e}")))?;
    if !meta.is_dir() || cloning::is_reparse(&meta) || status_block.Information != 2 {
        return Err(Error::UnsafePath("新建目录身份异常".into()));
    }
    let id = {
        let (id, _) = cloning::file_identity_links(&handle)
            .map_err(|e| Error::Failed(format!("读取目录身份失败：{e}")))?;
        DirId::from(id)
    };
    let path = parent_path.join(name);
    let (probe, probe_id, canonical) = open_dir_locked(&path, "新建目录")?;
    if probe_id != id || !same_path(&canonical, &canonical_child(parent_canonical, name)) {
        return Err(Error::UnsafePath("新建目录路径身份异常".into()));
    }
    drop(probe);
    Ok((handle, id, canonical))
}

#[cfg(not(windows))]
pub(crate) fn create_dir_atomic(
    _parent_handle: &fs::File,
    _parent_path: &Path,
    _parent_canonical: &Path,
    _name: &str,
) -> Result<(fs::File, DirId, PathBuf), Error> {
    Err(Error::UnsafePath(
        "当前平台无法保证安全的目录创建与文件身份".into(),
    ))
}

pub(crate) fn open_or_create_child_dir(
    parent_handle: &fs::File,
    parent_path: &Path,
    parent_canonical: &Path,
    name: &str,
) -> Result<(fs::File, DirId, PathBuf), Error> {
    let path = parent_path.join(name);
    match create_dir_atomic(parent_handle, parent_path, parent_canonical, name) {
        Ok(v) => Ok(v),
        Err(Error::PlanStale(_)) => {
            let (handle, id, canonical) = open_dir_locked(&path, "目录")?;
            if !same_path(&canonical, &canonical_child(parent_canonical, name)) {
                return Err(Error::UnsafePath("目录解析路径异常".into()));
            }
            Ok((handle, id, canonical))
        }
        Err(e) => Err(e),
    }
}

pub(crate) struct JournalBase {
    pub(crate) root_path: PathBuf,
    pub(crate) root_canonical: PathBuf,
    pub(crate) root_id: DirId,
    pub(crate) root_handle: fs::File,
    pub(crate) glaze_path: PathBuf,
    pub(crate) glaze_canonical: PathBuf,
    pub(crate) glaze_id: DirId,
    pub(crate) glaze_handle: fs::File,
    pub(crate) pins: Vec<fs::File>,
    pub(crate) bisect_path: PathBuf,
    pub(crate) bisect_canonical: PathBuf,
    pub(crate) bisect_id: DirId,
    pub(crate) bisect_handle: fs::File,
}

#[cfg(test)]
thread_local! {
    static TEST_JOURNAL_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_journal_root(root: Option<PathBuf>) {
    TEST_JOURNAL_ROOT.with(|slot| {
        *slot.borrow_mut() = root;
    });
}

#[cfg(test)]
pub(crate) fn journal_root() -> PathBuf {
    if let Some(p) = TEST_JOURNAL_ROOT.with(|slot| slot.borrow().clone()) {
        return p;
    }
    if let Some(p) =
        std::env::var_os("GLAZE_BISECT_TEST_ROOT").filter(|p| !p.is_empty())
    {
        return PathBuf::from(p);
    }
    crate::paths::root()
}

#[cfg(not(test))]
pub(crate) fn journal_root() -> PathBuf {
    crate::paths::root()
}

pub(crate) fn open_journal_base_readonly() -> Result<Option<JournalBase>, Error> {
    let root_path = absolutize(&journal_root())?;
    match fs::symlink_metadata(&root_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Failed(format!("检查启动器根目录失败：{e}"))),
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::UnsafePath("启动器根目录不是安全普通目录".into()));
            }
        }
    }
    let pins = pin_local(&root_path)?;
    let (root_handle, root_id, root_canonical) = open_dir_locked(&root_path, "启动器根目录")?;
    let glaze_path = root_path.join("glaze");
    let (glaze_handle, glaze_id, glaze_canonical) =
        match open_dir_locked(&glaze_path, "glaze 目录") {
            Ok(v) => v,
            Err(_) => match fs::symlink_metadata(&glaze_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                _ => return Err(Error::UnsafePath("glaze 目录不是安全普通目录".into())),
            },
        };
    if !same_path(&glaze_canonical, &canonical_child(&root_canonical, "glaze")) {
        return Err(Error::UnsafePath("glaze 目录解析路径异常".into()));
    }
    let bisect_path = glaze_path.join("bisect");
    let (bisect_handle, bisect_id, bisect_canonical) =
        match open_dir_locked(&bisect_path, "bisect 事务目录") {
            Ok(v) => v,
            Err(_) => match fs::symlink_metadata(&bisect_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                _ => return Err(Error::UnsafePath("bisect 事务目录不是安全普通目录".into())),
            },
        };
    if !same_path(&bisect_canonical, &canonical_child(&glaze_canonical, "bisect")) {
        return Err(Error::UnsafePath("bisect 事务目录解析路径异常".into()));
    }
    Ok(Some(JournalBase {
        root_path,
        root_canonical,
        root_id,
        root_handle,
        glaze_path,
        glaze_canonical,
        glaze_id,
        glaze_handle,
        pins,
        bisect_path,
        bisect_canonical,
        bisect_id,
        bisect_handle,
    }))
}

pub(crate) fn ensure_journal_base() -> Result<JournalBase, Error> {
    let root_path = absolutize(&journal_root())?;
    let pins = pin_local(&root_path)?;
    let (root_handle, root_id, root_canonical) = open_dir_locked(&root_path, "启动器根目录")?;
    let glaze_path = root_path.join("glaze");
    let (glaze_handle, glaze_id, glaze_canonical) =
        open_or_create_child_dir(&root_handle, &root_path, &root_canonical, "glaze")?;
    if !same_path(&glaze_canonical, &canonical_child(&root_canonical, "glaze")) {
        return Err(Error::UnsafePath("glaze 目录解析路径异常".into()));
    }
    let (bisect_handle, bisect_id, bisect_canonical) = open_or_create_child_dir(
        &glaze_handle,
        &glaze_path,
        &glaze_canonical,
        "bisect",
    )?;
    if !same_path(&bisect_canonical, &canonical_child(&glaze_canonical, "bisect")) {
        return Err(Error::UnsafePath("bisect 事务目录解析路径异常".into()));
    }
    Ok(JournalBase {
        root_path,
        root_canonical,
        root_id,
        root_handle,
        bisect_path: glaze_path.join("bisect"),
        glaze_path,
        glaze_canonical,
        glaze_id,
        glaze_handle,
        pins,
        bisect_canonical,
        bisect_id,
        bisect_handle,
    })
}

pub(crate) fn verify_base_identity(base: &JournalBase) -> Result<(), Error> {
    if base.pins.is_empty() {
        return Err(Error::UnsafePath("启动器根目录祖先保护缺失".into()));
    }
    if dir_handle_id(&base.root_handle, "启动器根目录")? != base.root_id {
        return Err(Error::UnsafePath("启动器根目录句柄身份已变化".into()));
    }
    if dir_handle_id(&base.glaze_handle, "glaze 目录")? != base.glaze_id {
        return Err(Error::UnsafePath("glaze 目录句柄身份已变化".into()));
    }
    if dir_handle_id(&base.bisect_handle, "bisect 事务目录")? != base.bisect_id {
        return Err(Error::UnsafePath("事务目录句柄身份已变化".into()));
    }
    let (probe, id, canonical) = open_dir_locked(&base.root_path, "启动器根目录")?;
    drop(probe);
    if id != base.root_id || !same_path(&canonical, &base.root_canonical) {
        return Err(Error::UnsafePath("启动器根目录身份或解析路径已变化".into()));
    }
    let (probe, id, canonical) = open_dir_locked(&base.glaze_path, "glaze 目录")?;
    drop(probe);
    if id != base.glaze_id
        || !same_path(&canonical, &base.glaze_canonical)
        || !same_path(
            &canonical,
            &canonical_child(&base.root_canonical, "glaze"),
        )
    {
        return Err(Error::UnsafePath("glaze 目录身份或解析路径已变化".into()));
    }
    let (probe, id, canonical) = open_dir_locked(&base.bisect_path, "bisect 事务目录")?;
    drop(probe);
    if id != base.bisect_id
        || !same_path(&canonical, &base.bisect_canonical)
        || !same_path(
            &canonical,
            &canonical_child(&base.glaze_canonical, "bisect"),
        )
    {
        return Err(Error::UnsafePath("事务目录身份或解析路径已变化".into()));
    }
    Ok(())
}

/// 持有事务目录的拒绝删除/改名共享句柄；整个会话/恢复期间不得释放后重开。
pub(crate) struct TxnDir {
    pub(crate) path: PathBuf,
    pub(crate) canonical: PathBuf,
    pub(crate) id: DirId,
    pub(crate) handle: fs::File,
}

pub(crate) fn create_txn_dir(base: &JournalBase, id: &str) -> Result<TxnDir, Error> {
    verify_base_identity(base)?;
    let (handle, dir_id, canonical) =
        create_dir_atomic(&base.bisect_handle, &base.bisect_path, &base.bisect_canonical, id)?;
    Ok(TxnDir {
        path: base.bisect_path.join(id),
        canonical,
        id: dir_id,
        handle,
    })
}

pub(crate) fn verify_txn_dir(txn: &TxnDir) -> Result<fs::File, Error> {
    if dir_handle_id(&txn.handle, "事务目录")? != txn.id {
        return Err(Error::UnsafePath("事务目录句柄身份已变化".into()));
    }
    let (handle, id, canonical) = open_dir_locked(&txn.path, "事务目录")?;
    if id != txn.id || !same_path(&canonical, &txn.canonical) {
        return Err(Error::UnsafePath("事务目录身份或解析路径已变化".into()));
    }
    Ok(handle)
}

/// 安全边界：不在释放句柄后按路径删除空事务目录（外部可在间隙抢占同名
/// 条目造成误删）；保留空目录现场，discover/begin 会忽略尚无正式记录的目录。
pub(crate) fn cleanup_empty_txn_dir(txn: &TxnDir) {
    let _ = verify_txn_dir(txn);
}

#[cfg(windows)]
fn create_new_exclusive(path: &Path) -> Result<fs::File, Error> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const ACCESS_DELETE: u32 = 0x0001_0000;
    let mut options = fs::OpenOptions::new();
    options.create_new(true);
    options.access_mode(GENERIC_READ | GENERIC_WRITE | ACCESS_DELETE);
    options.share_mode(0);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    options
        .open(path)
        .map_err(|e| Error::Failed(format!("创建事务临时文件失败：{e}")))
}

#[cfg(not(windows))]
fn create_new_exclusive(path: &Path) -> Result<fs::File, Error> {
    fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| Error::Failed(format!("创建事务临时文件失败：{e}")))
}

/// 在受保护事务目录内独占创建临时文件、写入并 sync_all，
/// 再用同句柄无覆盖改名发布，最后重新读取校验正式记录。
/// 返回已核验并持有拒绝写入/删除共享句柄的正式记录文件。
pub(crate) fn write_file_atomic(
    txn: &TxnDir,
    final_name: &str,
    bytes: &[u8],
    progress: &Progress,
) -> Result<LockedFile, Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    if final_name.is_empty()
        || !final_name.as_bytes()[..final_name.len().min(8)]
            .iter()
            .all(|b| b.is_ascii_digit())
        || !final_name.ends_with(".json")
    {
        return Err(Error::Failed("日志文件名无效".into()));
    }
    let dir_handle = verify_txn_dir(txn)?;
    let final_abs = txn.path.join(final_name);
    let tmp_name = format!(".tmp-{}", uuid::Uuid::new_v4().simple());
    let tmp_abs = txn.path.join(&tmp_name);
    let mut file = create_new_exclusive(&tmp_abs)?;
    let meta = file
        .metadata()
        .map_err(|e| Error::Failed(format!("检查事务临时文件失败：{e}")))?;
    if cloning::is_reparse(&meta) || !meta.is_file() {
        let _ = mark_delete_handle(&file);
        return Err(Error::UnsafePath("事务临时文件不是普通文件".into()));
    }
    let (tmp_id, tmp_links) = raw_file_identity_links(&file, "事务临时文件")?;
    if tmp_links != 1 {
        let _ = mark_delete_handle(&file);
        return Err(Error::UnsafePath("事务临时文件链接数异常".into()));
    }
    let write_failed = (|| -> Result<(), Error> {
        if progress.cancelled() {
            return Err(Error::Cancelled);
        }
        file.write_all(bytes)
            .map_err(|e| Error::Failed(format!("写入事务日志失败：{e}")))?;
        file.sync_all()
            .map_err(|e| Error::Failed(format!("同步事务日志失败：{e}")))?;
        Ok(())
    })();
    if let Err(e) = write_failed {
        // 仅通过已验证的自有临时文件句柄标记删除，不按路径删除。
        let _ = mark_delete_handle(&file);
        return Err(e);
    }
    super::crash_point(&format!("before_publish:{final_name}"));
    let rename = rename_handle(&file, &final_abs);
    if let Err(e) = rename {
        // 发布失败：仍然只通过自身句柄清理临时文件；路径可能已被外部抢占。
        let _ = mark_delete_handle(&file);
        return Err(e);
    }
    drop(file);
    // 重新读取并核对正式记录，同时确认目录身份未变，保持句柄存活。
    let dir_handle2 = verify_txn_dir(txn)?;
    let mut check = open_locked_file(&final_abs, "事务日志", false)?;
    if check.links != 1 || check.identity != tmp_id || check.size != bytes.len() as u64 {
        return Err(Error::RecoveryRequired(
            "已发布事务日志的身份或大小校验失败".into(),
        ));
    }
    let read_back = read_handle_bounded(&mut check.file, MAX_JOURNAL_BYTES, "事务日志")?;
    if read_back != bytes {
        return Err(Error::RecoveryRequired(
            "已发布事务日志重新读取内容不一致".into(),
        ));
    }
    let (id2, links2) = raw_file_identity_links(&check.file, "事务日志")?;
    if id2 != tmp_id || links2 != 1 {
        return Err(Error::RecoveryRequired(
            "已发布事务日志读取期间身份变化".into(),
        ));
    }
    drop(dir_handle);
    drop(dir_handle2);
    super::crash_point(&format!("after_publish:{final_name}"));
    Ok(check)
}

/// 列出事务目录内已发布正式日志条目（忽略临时文件），校验命名、连续性与数量上限。
pub(crate) fn list_txn_record_names(txn: &TxnDir) -> Result<Vec<(u64, String)>, Error> {
    let _probe = verify_txn_dir(txn)?;
    let rd = fs::read_dir(&txn.path)
        .map_err(|e| Error::Failed(format!("读取事务目录失败：{e}")))?;
    let mut entries: Vec<(u64, String)> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| Error::Failed(format!("读取事务目录失败：{e}")))?;
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| Error::UnsafePath("事务目录包含非 UTF-8 名称".into()))?;
        let meta = fs::symlink_metadata(entry.path())
            .map_err(|e| Error::Failed(format!("检查事务目录条目失败：{e}")))?;
        if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
            return Err(Error::UnsafePath("事务目录包含链接或非普通条目".into()));
        }
        if name.starts_with(".tmp-") {
            continue;
        }
        if name.len() != 13
            || !name.ends_with(".json")
            || !name.as_bytes()[..8].iter().all(|b| b.is_ascii_digit())
        {
            return Err(Error::UnsafePath(format!(
                "事务目录包含未知条目：{}",
                crate::mc::install::safe_fs::sanitize_text(&name, 80)
            )));
        }
        let seq: u64 = name[..8]
            .parse()
            .map_err(|_| Error::UnsafePath("事务日志序号无效".into()))?;
        entries.push((seq, name));
        if entries.len() > MAX_JOURNAL_RECORDS {
            return Err(Error::UnsafePath("事务日志数量超过上限".into()));
        }
    }
    entries.sort_by_key(|(seq, _)| *seq);
    for (idx, (seq, name)) in entries.iter().enumerate() {
        if *seq != idx as u64 + 1 || *name != format!("{:08}.json", seq) {
            return Err(Error::UnsafePath("事务日志序号不连续或名称异常".into()));
        }
    }
    Ok(entries)
}

/// 以拒绝写入/删除的共享句柄读取单条正式日志，返回字节与保持打开的句柄。
pub(crate) fn read_txn_record(
    txn: &TxnDir,
    name: &str,
) -> Result<(Vec<u8>, LockedFile), Error> {
    if name.len() != 13
        || !name.ends_with(".json")
        || !name.as_bytes()[..8].iter().all(|b| b.is_ascii_digit())
    {
        return Err(Error::UnsafePath("事务日志文件名无效".into()));
    }
    let _probe = verify_txn_dir(txn)?;
    let path = txn.path.join(name);
    let mut locked = open_locked_file(&path, "事务日志", false)?;
    if locked.links != 1 || locked.size > MAX_JOURNAL_BYTES {
        return Err(Error::UnsafePath("事务日志文件不满足安全条件".into()));
    }
    let bytes = read_handle_bounded(&mut locked.file, MAX_JOURNAL_BYTES, "事务日志")?;
    let (id2, links2) = raw_file_identity_links(&locked.file, "事务日志")?;
    if id2 != locked.identity || links2 != 1 || bytes.len() as u64 != locked.size {
        return Err(Error::PlanStale("事务日志读取期间发生变化".into()));
    }
    if sha256_hex(&bytes) != locked.sha256 {
        return Err(Error::PlanStale("事务日志内容摘要复核不一致".into()));
    }
    Ok((bytes, locked))
}
