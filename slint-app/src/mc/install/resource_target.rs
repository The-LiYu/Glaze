//! Identity held across queue waits, confirmations and retries. Never resolve a
//! destination from the current selection after admission.
use super::cloning::{self, DirErr};
use crate::{paths, settings::Settings};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Identity {
    volume: u64,
    index: u64,
    creation_time: u64,
}

#[derive(Clone, Copy)]
enum FileMode {
    Proof,
    Inspect,
    Strict,
}

fn reason(e: DirErr) -> String {
    match e {
        DirErr::Gone(m) | DirErr::Link(m) | DirErr::Other(m) => m,
    }
}

pub(crate) fn is_reparse(meta: &fs::Metadata) -> bool {
    cloning::is_reparse(meta)
}

pub(crate) fn open_regular_file_identity(file: &File) -> std::io::Result<(Identity, u32)> {
    handle_identity(file)
}

#[cfg(windows)]
fn handle_identity(file: &File) -> std::io::Result<(Identity, u32)> {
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
    let creation_time = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    Ok((
        Identity {
            volume: u64::from(info.dwVolumeSerialNumber),
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            creation_time,
        },
        info.nNumberOfLinks,
    ))
}

#[cfg(unix)]
fn handle_identity(file: &File) -> std::io::Result<(Identity, u32)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    let creation_time =
        ((meta.ctime() as u64) << 32) | (meta.ctime_nsec() as u64 & 0xffff_ffff);
    Ok((
        Identity {
            volume: meta.dev(),
            index: meta.ino(),
            creation_time: creation_time.max(1),
        },
        meta.nlink() as u32,
    ))
}

pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
}

pub(crate) fn sha1_hex_handle(file: &File) -> Result<String, String> {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0u64;
    loop {
        let n = read_at(file, &mut buf, offset).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        offset = offset
            .checked_add(n as u64)
            .ok_or_else(|| "文件大小溢出".to_string())?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(windows)]
fn open_regular_file_mode(
    path: &Path,
    what: &str,
    mode: FileMode,
) -> Result<(File, Identity, u32), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };
    const GENERIC_READ: u32 = 0x8000_0000;
    const ACCESS_DELETE: u32 = 0x0001_0000;
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("找不到{what}：{}", path.display()))
        }
        Err(e) => return Err(format!("检查{what}失败：{e}")),
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!("{what} {} 不是普通文件", path.display()));
    }
    let (access, share) = match mode {
        FileMode::Proof => (GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE),
        FileMode::Inspect => (GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE),
        FileMode::Strict => (GENERIC_READ | ACCESS_DELETE, FILE_SHARE_READ),
    };
    let mut options = fs::OpenOptions::new();
    options.access_mode(access);
    options.share_mode(share);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("找不到{what}：{}", path.display()))
        }
        Err(e) => return Err(format!("打开{what}失败：{e}")),
    };
    let meta2 = file
        .metadata()
        .map_err(|e| format!("检查{what}失败：{e}"))?;
    if is_reparse(&meta2) || !meta2.is_file() {
        return Err(format!(
            "{what} {} 不是普通文件或重解析点，已拒绝",
            path.display()
        ));
    }
    let (identity, links) =
        handle_identity(&file).map_err(|e| format!("读取{what}身份失败：{e}"))?;
    Ok((file, identity, links))
}

#[cfg(not(windows))]
fn open_regular_file_mode(
    path: &Path,
    what: &str,
    mode: FileMode,
) -> Result<(File, Identity, u32), String> {
    let _ = mode;
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("找不到{what}：{}", path.display()))
        }
        Err(e) => return Err(format!("检查{what}失败：{e}")),
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!("{what} {} 不是普通文件", path.display()));
    }
    let file = match fs::OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("找不到{what}：{}", path.display()))
        }
        Err(e) => return Err(format!("打开{what}失败：{e}")),
    };
    let meta2 = file
        .metadata()
        .map_err(|e| format!("检查{what}失败：{e}"))?;
    if is_reparse(&meta2) || !meta2.is_file() {
        return Err(format!(
            "{what} {} 不是普通文件或重解析点，已拒绝",
            path.display()
        ));
    }
    let (identity, links) =
        handle_identity(&file).map_err(|e| format!("读取{what}身份失败：{e}"))?;
    Ok((file, identity, links))
}

pub(crate) fn open_regular_file(
    path: &Path,
    what: &str,
    delete: bool,
) -> Result<(File, Identity, u32), String> {
    open_regular_file_mode(
        path,
        what,
        if delete {
            FileMode::Strict
        } else {
            FileMode::Inspect
        },
    )
}

#[cfg(windows)]
fn mark_delete_handle(file: &File) -> std::io::Result<()> {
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
            info.as_ptr() as *const core::ffi::c_void,
            info.len() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn create_locked_directory(
    parent: &File,
    name: &str,
    path: &Path,
) -> std::io::Result<(File, (u64, u64), PathBuf)> {
    use std::ffi::OsStr;
    use std::os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    };
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{HANDLE, RtlNtStatusToDosError, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::IO::{IO_STATUS_BLOCK, IO_STATUS_BLOCK_0};
    const ACCESS_DELETE: u32 = 0x0001_0000;
    let mut wide: Vec<u16> = OsStr::new(name).encode_wide().collect();
    let len = u16::try_from(wide.len().checked_mul(2).ok_or_else(|| {
        std::io::Error::other("directory name overflow")
    })?)
    .map_err(|_| std::io::Error::other("directory name overflow"))?;
    let unicode = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: wide.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle() as HANDLE,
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
    // SAFETY: parent handle and unicode name stay valid for the call.
    let status = unsafe {
        NtCreateFile(
            &mut raw,
            FILE_GENERIC_READ | ACCESS_DELETE,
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
        return Err(std::io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(status)
        } as i32));
    }
    if raw.is_null() {
        return Err(std::io::Error::other("no new directory handle"));
    }
    // SAFETY: successful NT create returned an owned, synchronous file handle.
    let handle = unsafe { File::from_raw_handle(raw as _) };
    let metadata = handle.metadata()?;
    if !metadata.is_dir() || is_reparse(&metadata) || status_block.Information != 2 {
        return Err(std::io::Error::other("unverified new directory"));
    }
    let (identity, _) = handle_identity(&handle)?;
    let (probe, id, canonical) =
        cloning::open_plain_dir(path, "暂存目录").map_err(|e| std::io::Error::other(reason(e)))?;
    drop(probe);
    if id != (identity.volume, identity.index) {
        return Err(std::io::Error::other("directory identity changed"));
    }
    Ok((handle, id, canonical))
}

#[cfg(windows)]
fn open_parent_for_create(path: &Path) -> Result<(File, PathBuf), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    const FILE_ADD_FILE: u32 = 0x0002;
    const FILE_ADD_SUBDIRECTORY: u32 = 0x0004;
    const FILE_TRAVERSE: u32 = 0x0020;
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("找不到资源目录".into())
        }
        Err(e) => return Err(format!("检查资源目录失败：{e}")),
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err("资源目录是符号链接或联接点，已拒绝".into());
    }
    if !meta.is_dir() {
        return Err("资源目录不是目录".into());
    }
    let mut options = fs::OpenOptions::new();
    options.access_mode(
        FILE_GENERIC_READ | FILE_TRAVERSE | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
    );
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let handle = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("找不到资源目录".into())
        }
        Err(e) => return Err(format!("打开资源目录失败：{e}")),
    };
    let meta2 = handle
        .metadata()
        .map_err(|e| format!("检查资源目录失败：{e}"))?;
    if is_reparse(&meta2) || !meta2.is_dir() {
        return Err("资源目录不是普通目录".into());
    }
    let (identity, _) =
        handle_identity(&handle).map_err(|e| format!("读取资源目录身份失败：{e}"))?;
    let (probe, id, canonical) =
        cloning::open_plain_dir(path, "资源目录").map_err(reason)?;
    drop(probe);
    if id != (identity.volume, identity.index) {
        return Err("资源目录身份已变化".into());
    }
    Ok((handle, canonical))
}

#[cfg(not(windows))]
fn open_parent_for_create(path: &Path) -> Result<(File, PathBuf), String> {
    let (handle, id, canonical) =
        cloning::open_plain_dir_locked(path, "资源目录").map_err(reason)?;
    let (identity, _) =
        handle_identity(&handle).map_err(|e| format!("读取资源目录身份失败：{e}"))?;
    if id != (identity.volume, identity.index) {
        return Err("资源目录身份已变化".into());
    }
    Ok((handle, canonical))
}

pub(crate) struct Stage {
    path: PathBuf,
    canonical: PathBuf,
    identity: Identity,
    handle: File,
    #[allow(dead_code)]
    _parent: File,
}

impl Stage {
    pub(crate) fn create(parent_path: &Path) -> Result<Self, String> {
        let (parent, parent_canonical) = open_parent_for_create(parent_path)?;
        for _ in 0..32 {
            let name = format!(".glaze-{}", uuid::Uuid::new_v4().simple());
            let path = parent_path.join(&name);
            let expected = parent_canonical.join(&name);
            #[cfg(windows)]
            let created = create_locked_directory(&parent, &name, &path);
            #[cfg(not(windows))]
            let created = fs::create_dir(&path).and_then(|()| {
                cloning::open_plain_dir_locked(&path, "暂存目录")
                    .map_err(|e| std::io::Error::other(reason(e)))
            });
            match created {
                Ok((handle, id, canonical)) => {
                    if canonical != expected {
                        return Err(format!(
                            "暂存目录路径异常，已保留：{}",
                            path.display()
                        ));
                    }
                    let (identity, _) = handle_identity(&handle)
                        .map_err(|e| format!("读取暂存目录身份失败：{e}"))?;
                    if (identity.volume, identity.index) != id {
                        return Err(format!(
                            "暂存目录身份异常，已保留：{}",
                            path.display()
                        ));
                    }
                    return Ok(Self {
                        path,
                        canonical,
                        identity,
                        handle,
                        _parent: parent,
                    });
                }
                Err(e) if cloning::is_already_exists_error(&e) => continue,
                Err(e) => return Err(format!("创建暂存目录失败：{e}")),
            }
        }
        Err("无法创建唯一的暂存目录".into())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        let (identity, _) =
            handle_identity(&self.handle).map_err(|e| format!("读取暂存目录身份失败：{e}"))?;
        if identity != self.identity {
            return Err("暂存目录句柄身份已变化，已保留".into());
        }
        let (probe, id, canonical) =
            cloning::open_plain_dir(&self.path, "暂存目录").map_err(reason)?;
        let (probe_identity, _) =
            handle_identity(&probe).map_err(|e| format!("读取暂存目录身份失败：{e}"))?;
        drop(probe);
        if probe_identity != self.identity
            || id != (self.identity.volume, self.identity.index)
            || canonical != self.canonical
        {
            return Err("暂存目录已被替换，已保留".into());
        }
        Ok(())
    }

    pub(crate) fn cleanup(
        self,
        stems: &[String],
        backup: Option<Identity>,
    ) -> Result<(), String> {
        self.verify()?;
        let mut names = Vec::new();
        let entries = fs::read_dir(&self.path)
            .map_err(|e| format!("读取暂存目录失败：{e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "暂存目录文件名无效，已保留".to_string())?;
            let meta = fs::symlink_metadata(entry.path())
                .map_err(|e| format!("检查暂存条目 {name} 失败：{e}"))?;
            if is_reparse(&meta) || !meta.is_file() {
                return Err(format!("暂存目录包含非普通文件条目 {name}，已保留"));
            }
            names.push(name);
        }
        let mut opened: Vec<(String, File)> = Vec::new();
        for name in names {
            let expected = if name == "original" {
                Some(
                    backup.ok_or_else(|| "暂存目录存在未知原文件备份，已保留".to_string())?,
                )
            } else if owned_entry_name(&name, stems) {
                None
            } else {
                return Err(format!("暂存目录存在未知条目 {name}，已保留"));
            };
            let entry_path = self.path.join(&name);
            let (file, identity, links) = open_regular_file(&entry_path, "暂存文件", true)
                .map_err(|e| format!("暂存条目 {name} 无法验证，已保留：{e}"))?;
            if links != 1 {
                return Err(format!("暂存条目 {name} 链接数异常，已保留"));
            }
            if expected.is_some_and(|expected| expected != identity) {
                return Err(format!("暂存条目 {name} 身份已变化，已保留"));
            }
            opened.push((name, file));
        }
        #[cfg(windows)]
        {
            for (name, file) in &opened {
                mark_delete_handle(file)
                    .map_err(|e| format!("删除暂存条目 {name} 失败：{e}"))?;
            }
            drop(opened);
            // SAFETY: self.handle 指向已创建并验证的暂存目录，DELETE 权限在创建时已获取。
            mark_delete_handle(&self.handle)
                .map_err(|e| format!("删除暂存目录失败，已保留：{e}"))?;
            drop(self.handle);
        }
        #[cfg(not(windows))]
        {
            for (name, file) in opened {
                drop(file);
                fs::remove_file(self.path.join(&name))
                    .map_err(|e| format!("删除暂存条目 {name} 失败：{e}"))?;
            }
            fs::remove_dir(&self.path)
                .map_err(|e| format!("删除暂存目录失败，已保留：{e}"))?;
        }
        Ok(())
    }
}

fn owned_entry_name(name: &str, stems: &[String]) -> bool {
    for stem in stems {
        if stem.is_empty() {
            continue;
        }
        if name == stem {
            return true;
        }
        if let Some(rest) = name.strip_prefix(stem.as_str()) {
            if matches!(rest, ".part" | ".v2.part" | ".v2.part.meta") {
                return true;
            }
            if let Some(digits) = rest.strip_prefix(".part.") {
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }
    false
}

struct Directory {
    path: PathBuf,
    canonical: PathBuf,
    identity: Identity,
    handle: Mutex<Option<File>>,
}

impl Directory {
    fn capture(path: &Path) -> Result<Self, String> {
        let (handle, id, canonical) = cloning::open_plain_dir(path, "资源目标").map_err(reason)?;
        let (identity, _) =
            handle_identity(&handle).map_err(|e| format!("读取资源目标身份失败：{e}"))?;
        if (identity.volume, identity.index) != id {
            return Err(format!("目标目录身份异常：{}", path.display()));
        }
        Ok(Self {
            path: path.into(),
            canonical,
            identity,
            handle: Mutex::new(Some(handle)),
        })
    }

    fn release(&self) {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        slot.take();
    }

    fn verify(&self, lock: bool) -> Result<File, String> {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = slot.as_ref() {
            let (identity, _) =
                handle_identity(file).map_err(|e| format!("读取资源目标身份失败：{e}"))?;
            if identity != self.identity {
                return Err(format!("目标目录已被替换：{}", self.path.display()));
            }
        } else {
            let (file, id, canonical) =
                cloning::open_plain_dir(&self.path, "资源目标").map_err(reason)?;
            let (identity, _) =
                handle_identity(&file).map_err(|e| format!("读取资源目标身份失败：{e}"))?;
            if identity != self.identity
                || (identity.volume, identity.index) != id
                || canonical != self.canonical
            {
                return Err(format!("目标目录已被替换：{}", self.path.display()));
            }
            *slot = Some(file);
        }
        drop(slot);
        let open = if lock {
            cloning::open_plain_dir_locked
        } else {
            cloning::open_plain_dir
        };
        let (file, id, canonical) = open(&self.path, "资源目标").map_err(reason)?;
        let (identity, _) =
            handle_identity(&file).map_err(|e| format!("读取资源目标身份失败：{e}"))?;
        if self.identity != identity
            || (identity.volume, identity.index) != id
            || self.canonical != canonical
        {
            return Err(format!("目标目录已被替换：{}", self.path.display()));
        }
        Ok(file)
    }
}

pub(crate) struct Original {
    proof: Identity,
    what: &'static str,
    handle: Mutex<Option<File>>,
}

impl Original {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        Self::open_named(path, "旧文件")
    }

    pub(crate) fn open_named(path: &Path, what: &'static str) -> Result<Self, String> {
        let (file, proof, links) = open_regular_file_mode(path, what, FileMode::Proof)?;
        if links != 1 {
            return Err(format!("{what}存在硬链接，已保留原件"));
        }
        Ok(Self {
            proof,
            what,
            handle: Mutex::new(Some(file)),
        })
    }

    pub(crate) fn identity(&self) -> Identity {
        self.proof
    }

    pub(crate) fn release(&self) {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        slot.take();
    }

    #[cfg(test)]
    pub(crate) fn has_handle(&self) -> bool {
        self.handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn check_live(&self, file: &File) -> Result<(), String> {
        let (identity, links) =
            handle_identity(file).map_err(|e| format!("读取{}身份失败：{e}", self.what))?;
        if identity != self.proof {
            return Err(format!("{}已被替换，已保留原件", self.what));
        }
        if links != 1 {
            return Err(format!("{}存在硬链接，已保留原件", self.what));
        }
        Ok(())
    }

    fn check_path(&self, path: &Path) -> Result<(), String> {
        let (_, identity, links) = open_regular_file_mode(path, self.what, FileMode::Inspect)
            .map_err(|_| format!("{}已被替换，已保留原件", self.what))?;
        if identity != self.proof {
            return Err(format!("{}已被替换，已保留原件", self.what));
        }
        if links != 1 {
            return Err(format!("{}存在硬链接，已保留原件", self.what));
        }
        Ok(())
    }

    fn ensure_handle(&self, path: &Path) -> Result<std::sync::MutexGuard<'_, Option<File>>, String> {
        let mut slot = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let (file, identity, links) =
                open_regular_file_mode(path, self.what, FileMode::Proof).map_err(|e| {
                    format!("{}已被替换，已保留原件：{e}", self.what)
                })?;
            if identity != self.proof {
                return Err(format!("{}已被替换，已保留原件", self.what));
            }
            if links != 1 {
                return Err(format!("{}存在硬链接，已保留原件", self.what));
            }
            *slot = Some(file);
        }
        Ok(slot)
    }

    pub(crate) fn verify_checked(
        &self,
        path: &Path,
        check: impl Fn(&File) -> bool,
    ) -> Result<bool, String> {
        let slot = self.ensure_handle(path)?;
        let file = slot
            .as_ref()
            .ok_or_else(|| format!("{}保护句柄缺失", self.what))?;
        self.check_live(file)?;
        self.check_path(path)?;
        let ok = check(file);
        self.check_live(file)?;
        self.check_path(path)?;
        Ok(ok)
    }

    #[cfg(test)]
    pub(crate) fn verify(&self, path: &Path) -> Result<(), String> {
        if self.verify_checked(path, |_| true)? {
            Ok(())
        } else {
            Err(format!("{}无法核实", self.what))
        }
    }

    pub(crate) fn strict(&self, path: &Path) -> Result<StrictFile, String> {
        {
            let slot = self.ensure_handle(path)?;
            let file = slot
                .as_ref()
                .ok_or_else(|| format!("{}保护句柄缺失", self.what))?;
            self.check_live(file)?;
            self.check_path(path)?;
        }
        StrictFile::open(path, self.what, Some(self.proof))
    }
}

pub(crate) struct StrictFile {
    file: Option<File>,
    identity: Identity,
    what: &'static str,
}

impl StrictFile {
    pub(crate) fn identity(&self) -> Identity {
        self.identity
    }

    pub(crate) fn open(
        path: &Path,
        what: &'static str,
        expected: Option<Identity>,
    ) -> Result<Self, String> {
        let (file, identity, links) = open_regular_file_mode(path, what, FileMode::Strict)?;
        if links != 1 {
            return Err(format!("{what}存在硬链接，已保留原件"));
        }
        if expected.is_some_and(|expected| expected != identity) {
            return Err(format!("{what}已被替换，已保留原件"));
        }
        Ok(Self {
            file: Some(file),
            identity,
            what,
        })
    }

    fn file(&self) -> Result<&File, String> {
        self.file
            .as_ref()
            .ok_or_else(|| format!("{}句柄已释放", self.what))
    }

    fn check_live(&self, file: &File) -> Result<(), String> {
        let (identity, links) =
            handle_identity(file).map_err(|e| format!("读取{}身份失败：{e}", self.what))?;
        if identity != self.identity {
            return Err(format!("{}已被替换，已保留原件", self.what));
        }
        if links != 1 {
            return Err(format!("{}存在硬链接，已保留原件", self.what));
        }
        Ok(())
    }

    fn check_path(&self, path: &Path) -> Result<(), String> {
        let (_, identity, links) = open_regular_file_mode(path, self.what, FileMode::Inspect)
            .map_err(|_| format!("{}已被替换，已保留原件", self.what))?;
        if identity != self.identity {
            return Err(format!("{}已被替换，已保留原件", self.what));
        }
        if links != 1 {
            return Err(format!("{}存在硬链接，已保留原件", self.what));
        }
        Ok(())
    }

    pub(crate) fn verify_checked(
        &self,
        path: &Path,
        check: impl Fn(&File) -> bool,
    ) -> Result<bool, String> {
        let file = self.file()?;
        self.check_live(file)?;
        self.check_path(path)?;
        let ok = check(file);
        self.check_live(file)?;
        self.check_path(path)?;
        Ok(ok)
    }

    pub(crate) fn move_to(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        let file = self.file()?;
        self.check_live(file)?;
        self.check_path(from)?;
        let target = absolute_target(to)?;
        #[cfg(windows)]
        {
            super::safe_fs::rename_handle_noreplace(file, &target).map_err(|e| e.to_string())?;
            // NTFS 同名替换可能继承旧文件的创建时间。仅从仍持有的原句柄刷新时间，
            // 卷号、文件编号、链接数以及目标路径指向的身份仍须一致。
            let (after, _) = handle_identity(file).map_err(|e| e.to_string())?;
            self.identity.creation_time = after.creation_time;
        }
        #[cfg(not(windows))]
        {
            crate::mc::mods::rename_without_overwrite(from, to).map_err(|e| e.to_string())?;
        }
        self.check_live(self.file()?)?;
        self.check_path(to)?;
        Ok(())
    }

    pub(crate) fn remove_at(&mut self, path: &Path) -> Result<(), String> {
        {
            let file = self.file()?;
            self.check_live(file)?;
            self.check_path(path)?;
            #[cfg(windows)]
            mark_delete_handle(file).map_err(|e| e.to_string())?;
            #[cfg(not(windows))]
            {
                fs::remove_file(path).map_err(|e| e.to_string())?;
            }
        }
        self.file = None;
        Ok(())
    }
}

fn absolute_target(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "目标路径缺少父目录".to_string())?;
    let name = path
        .file_name()
        .ok_or_else(|| "目标文件名无效".to_string())?;
    let meta = fs::symlink_metadata(parent).map_err(|e| format!("检查目标目录失败：{e}"))?;
    if is_reparse(&meta) || !meta.is_dir() {
        return Err("目标目录不是普通目录".into());
    }
    let canonical = fs::canonicalize(parent).map_err(|e| format!("解析目标目录失败：{e}"))?;
    Ok(canonical.join(name))
}

pub(crate) struct ResourceTarget {
    context: u64,
    registration: String,
    isolation: bool,
    parents: Vec<Directory>,
    dir: PathBuf,
    destination: OnceLock<Directory>,
}

impl ResourceTarget {
    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }

    #[cfg(test)]
    pub(crate) fn synthetic(dir: &Path) -> Self {
        Self {
            context: paths::resource_context(),
            registration: String::new(),
            isolation: true,
            parents: vec![Directory::capture(dir).unwrap()],
            dir: dir.into(),
            destination: OnceLock::new(),
        }
    }

    pub(crate) fn capture(
        root: &Path,
        version: &str,
        isolation: bool,
        dir: &Path,
    ) -> Result<Arc<Self>, String> {
        let cfg = Settings::load();
        let mut parents = vec![Directory::capture(root)?];
        if !version.is_empty() {
            super::validate_name(version)?;
            if version != version.trim() {
                return Err("实例名无效".into());
            }
            let versions = root.join("versions");
            parents.push(Directory::capture(&versions)?);
            parents.push(Directory::capture(&versions.join(version))?);
        }
        let parent = if isolation && !version.is_empty() && dir != root.join("modpacks") {
            &parents[2].path
        } else {
            root
        };
        if dir.parent() != Some(parent) || !root.is_absolute() {
            return Err("资源目录与实例不匹配".into());
        }
        let target = Arc::new(Self {
            context: paths::resource_context(),
            registration: cfg.active_root,
            isolation,
            parents,
            dir: dir.into(),
            destination: OnceLock::new(),
        });
        target.verify()?;
        Ok(target)
    }

    pub(crate) fn release_handles(&self) {
        for dir in &self.parents {
            dir.release();
        }
        if let Some(dir) = self.destination.get() {
            dir.release();
        }
    }

    fn check(&self, lock: bool) -> Result<Vec<File>, String> {
        let cfg = Settings::load();
        let root = &self.parents[0].path;
        let mut entries = cfg.game_roots.iter().filter(|r| r.id == self.registration);
        let registered = entries.next().ok_or("游戏根目录已移除")?;
        let path = Path::new(registered.path.trim());
        if cfg.load_error.is_some()
            || self.registration.is_empty()
            || entries.next().is_some()
            || path.as_os_str().is_empty()
            || paths::root().join(path) != *root
            || paths::game_dir() != *root
            || paths::resource_context() != self.context
            || cfg.active_root != self.registration
            || cfg.version_isolation != self.isolation
        {
            return Err("游戏根目录或版本隔离已变化，请重新选择".into());
        }
        let mut guards = self
            .parents
            .iter()
            .map(|d| d.verify(lock))
            .collect::<Result<Vec<_>, _>>()?;
        if self.destination.get().is_none() {
            if lock && !self.dir.try_exists().map_err(|e| e.to_string())? {
                // Only the final child may be absent. Never recreate a missing instance.
                fs::create_dir(&self.dir).map_err(|e| e.to_string())?;
            }
            match fs::symlink_metadata(&self.dir) {
                Ok(_) => {
                    let _ = self.destination.set(Directory::capture(&self.dir)?);
                }
                Err(e) if !lock && e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        if let Some(dir) = self.destination.get() {
            guards.push(dir.verify(lock)?);
        }
        Ok(guards)
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        self.check(false).map(drop)
    }

    pub(crate) fn for_write(&self) -> Result<Vec<File>, String> {
        self.check(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp")
            .join(format!("g16-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn g16_directory_and_file_ids_survive_same_name_replacement() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp")
            .join(format!("g16-identity-{}", uuid::Uuid::new_v4()));
        let dir = root.join("instance");
        fs::create_dir_all(&dir).unwrap();
        let held = Directory::capture(&dir).unwrap();
        let old = dir.join("original.jar");
        fs::write(&old, b"unchanged").unwrap();
        let original = Original::open(&old).unwrap();
        original.verify(&old).unwrap();
        fs::rename(&old, dir.join("moved.jar")).unwrap();
        fs::write(&old, b"unchanged").unwrap();
        assert!(original.verify(&old).is_err());
        drop(original);
        held.verify(false).unwrap();
        fs::rename(&dir, root.join("moved")).unwrap();
        assert!(held.verify(false).is_err());
        fs::create_dir(&dir).unwrap();
        assert!(held.verify(false).is_err());
        assert_eq!(
            fs::read(root.join("moved/moved.jar")).unwrap(),
            b"unchanged"
        );
    }

    #[test]
    fn g16_released_handles_reopen_same_identity_and_reject_same_name_replacement() {
        let root = fixture("release");
        let dir = root.join("instance");
        fs::create_dir_all(&dir).unwrap();
        let original_path = dir.join("old.jar");
        fs::write(&original_path, b"old").unwrap();
        let original = Original::open(&original_path).unwrap();
        original.release();
        assert!(!original.has_handle());
        original.verify(&original_path).unwrap();
        assert!(original.has_handle());
        original.release();
        fs::rename(&original_path, dir.join("moved.jar")).unwrap();
        fs::write(&original_path, b"old").unwrap();
        assert!(original.verify(&original_path).is_err());
        assert!(!original.has_handle());
        assert_eq!(fs::read(dir.join("moved.jar")).unwrap(), b"old");
        assert_eq!(fs::read(&original_path).unwrap(), b"old");

        let held = Directory::capture(&dir).unwrap();
        held.release();
        held.verify(false).unwrap();
        held.release();
        fs::rename(&dir, root.join("moved-dir")).unwrap();
        fs::create_dir(&dir).unwrap();
        assert!(held.verify(false).is_err());
        assert_eq!(fs::read(root.join("moved-dir/old.jar")).unwrap(), b"old");
    }

    #[test]
    fn g16_reparse_and_hardlink_are_rejected() {
        let root = fixture("links");
        let target = root.join("target.jar");
        fs::write(&target, b"data").unwrap();
        let hard = root.join("hard.jar");
        fs::hard_link(&target, &hard).unwrap();
        let Err(err) = Original::open(&hard) else {
            panic!("硬链接不应通过身份核验");
        };
        assert!(err.contains("硬链接"));
        assert!(StrictFile::open(&hard, "测试文件", None).is_err());

        #[cfg(windows)]
        {
            let link = root.join("link.jar");
            if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
                assert!(Original::open(&link).is_err());
            }
            let real_dir = root.join("real-dir");
            fs::create_dir(&real_dir).unwrap();
            let dir_link = root.join("dir-link");
            if std::os::windows::fs::symlink_dir(&real_dir, &dir_link).is_ok() {
                assert!(Directory::capture(&dir_link).is_err());
            }
        }
    }

    #[test]
    fn g16_handle_move_and_remove_never_touch_external_replacement() {
        let root = fixture("move");
        let old = root.join("old.jar");
        fs::write(&old, b"old").unwrap();
        let original = Original::open(&old).unwrap();
        let mut strict = original.strict(&old).unwrap();
        let backup = root.join("backup.jar");
        strict.move_to(&old, &backup).unwrap();
        assert!(!old.exists());
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        fs::write(&old, b"external").unwrap();
        assert!(strict.move_to(&backup, &old).is_err());
        assert_eq!(fs::read(&old).unwrap(), b"external");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        assert!(strict.remove_at(&old).is_err());
        assert_eq!(fs::read(&old).unwrap(), b"external");
        original.release();
        strict.remove_at(&backup).unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn g16_stage_cleanup_preserves_unknown_or_foreign_entries() {
        let root = fixture("stage");
        let stage = Stage::create(&root).unwrap();
        let stage_path = stage.path().to_path_buf();
        fs::write(stage_path.join("incoming"), b"new").unwrap();
        let external = root.join("external.jar");
        fs::write(&external, b"external").unwrap();
        fs::hard_link(&external, stage_path.join("incoming.part")).unwrap();
        assert!(stage.cleanup(&["incoming".to_string()], None).is_err());
        assert!(stage_path.exists());
        assert_eq!(fs::read(&external).unwrap(), b"external");
        assert_eq!(fs::read(stage_path.join("incoming")).unwrap(), b"new");
        assert_eq!(
            fs::read(stage_path.join("incoming.part")).unwrap(),
            b"external"
        );

        let stage = Stage::create(&root).unwrap();
        let stage_path = stage.path().to_path_buf();
        fs::write(stage_path.join("incoming"), b"new").unwrap();
        fs::write(stage_path.join("unknown.bin"), b"unknown").unwrap();
        assert!(stage.cleanup(&["incoming".to_string()], None).is_err());
        assert!(stage_path.exists());
        assert_eq!(fs::read(stage_path.join("incoming")).unwrap(), b"new");
        assert_eq!(
            fs::read(stage_path.join("unknown.bin")).unwrap(),
            b"unknown"
        );

        let stage = Stage::create(&root).unwrap();
        let stage_path = stage.path().to_path_buf();
        fs::write(stage_path.join("incoming"), b"new").unwrap();
        stage
            .cleanup(&["incoming".to_string()], None)
            .unwrap();
        assert!(!stage_path.exists());
    }
}
