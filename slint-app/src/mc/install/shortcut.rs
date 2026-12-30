//! G15：指定实例 Windows `.lnk` 快捷启动的冻结核心。
//!
//! 只保存非秘密的最小持久身份：已注册游戏根 ID、根/版本目录的目录稳定身份、
//! 创建时间与版本原名；不包含账号、令牌、外部命令或路径回退。解析时只按目录
//! 稳定身份在同一根内唯一匹配，不按名称或默认项猜测；缺失、替换、身份重复或
//! 根未注册一律拒绝。

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Component, Path, PathBuf};

use super::cloning;
use crate::settings::Settings;

#[cfg(test)]
mod tests;

const TOKEN_SCHEMA: u32 = 1;
const MAX_TOKEN_CHARS: usize = 2048;
const MAX_TOKEN_JSON_BYTES: usize = 1024;
const MAX_VERSIONS_ENTRIES: usize = 4096;
const MAX_VERSION_NAME_BYTES: usize = 256;
const MAX_ROOT_ID_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirIdentity {
    volume: u64,
    index: u64,
    creation_time: u64,
}

impl DirIdentity {
    fn validate(self) -> Result<(), String> {
        if self.volume == 0 && self.index == 0 {
            return Err("快捷方式缺少有效的目录身份".into());
        }
        if self.creation_time == 0 {
            return Err("快捷方式缺少有效的目录创建时间".into());
        }
        Ok(())
    }
}

/// 从同一句柄读取卷、文件索引与真实创建时间（NTFS 创建/出生时间，跨改名稳定）。
#[cfg(windows)]
fn handle_identity(file: &File) -> std::io::Result<DirIdentity> {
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
    Ok(DirIdentity {
        volume: u64::from(info.dwVolumeSerialNumber),
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        creation_time: (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(info.ftCreationTime.dwLowDateTime),
    })
}

#[cfg(unix)]
fn handle_identity(file: &File) -> std::io::Result<DirIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    let creation_time = (meta.ctime() as u64) << 32 | (meta.ctime_nsec() as u64 & 0xffff_ffff);
    Ok(DirIdentity {
        volume: meta.dev(),
        index: meta.ino(),
        creation_time: creation_time.max(1),
    })
}

/// 持久化在快捷方式参数里的最小目标身份（非秘密，不含任何账号信息）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShortcutTarget {
    schema: u32,
    root_id: String,
    root_dir: DirIdentity,
    versions_dir: DirIdentity,
    version_dir: DirIdentity,
    created_at: String,
    version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // 冻结接口：根 owner 与 UI 共用
pub(crate) struct ResolvedTarget {
    pub root_id: String,
    pub root: PathBuf,
    pub version: String,
}

impl ShortcutTarget {
    /// 在当前配置与磁盘状态间固定一个已注册根下的实例身份。
    #[allow(dead_code)] // 冻结接口：UI 创建快捷方式时调用
    pub(crate) fn capture(cfg: &Settings, root: &Path, version: &str) -> Result<Self, String> {
        if cfg.load_error.is_some() {
            return Err("无法读取有效启动器配置，已拒绝创建快捷方式".into());
        }
        validate_version_name(version)?;
        let root_pin = PinnedDir::open(root, "游戏根目录")?;

        let mut matched = Vec::new();
        for entry in &cfg.game_roots {
            if entry.path.trim().is_empty() {
                continue;
            }
            let Some(canonical) = canonical_dir_hint(&registered_game_root(&entry.path)) else {
                continue;
            };
            if same_path(&canonical, &root_pin.canonical) {
                matched.push(entry);
            }
        }
        if matched.is_empty() {
            return Err("游戏根目录未在配置中注册，无法创建快捷方式".into());
        }
        if matched.len() > 1 {
            return Err("配置中存在重复的游戏根目录，无法确定快捷方式对应的根目录".into());
        }
        let entry = matched[0];
        validate_root_id(&entry.id)?;
        if cfg.game_roots.iter().filter(|r| r.id == entry.id).count() != 1 {
            return Err("配置中存在重复的游戏根目录 ID，已拒绝".into());
        }

        let cfg_root = PinnedDir::open(&registered_game_root(&entry.path), "游戏根目录")?;
        if cfg_root.id != root_pin.id {
            return Err("游戏根目录路径身份不一致，已拒绝".into());
        }
        let versions_pin = PinnedDir::open(&cfg_root.path.join("versions"), "版本目录")?;
        let version_pin = PinnedDir::open(
            &versions_pin.path.join(version),
            "实例目录",
        )?;
        verify_instance_json(&version_pin.path, version)?;

        root_pin.verify("游戏根目录")?;
        cfg_root.verify("游戏根目录")?;
        versions_pin.verify("版本目录")?;
        version_pin.verify("实例目录")?;

        let target = ShortcutTarget {
            schema: TOKEN_SCHEMA,
            root_id: entry.id.clone(),
            root_dir: cfg_root.id,
            versions_dir: versions_pin.id,
            version_dir: version_pin.id,
            created_at: crate::mc::manifest::now_iso(),
            version: version.to_string(),
        };
        target.validate()?;
        let _ = target.encode_token()?;
        Ok(target)
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema != TOKEN_SCHEMA {
            return Err("快捷方式参数版本不受支持".into());
        }
        validate_root_id(&self.root_id)?;
        self.root_dir.validate()?;
        self.versions_dir.validate()?;
        self.version_dir.validate()?;
        validate_created_at(&self.created_at)?;
        validate_version_name(&self.version)?;
        Ok(())
    }

    fn encode_token(&self) -> Result<String, String> {
        self.validate()?;
        let json =
            serde_json::to_vec(self).map_err(|e| format!("编码快捷方式参数失败：{e}"))?;
        if json.is_empty() || json.len() > MAX_TOKEN_JSON_BYTES {
            return Err("快捷方式参数超出长度限制".into());
        }
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&json);
        if token.is_empty() || token.len() > MAX_TOKEN_CHARS {
            return Err("快捷方式参数超出长度限制".into());
        }
        Ok(token)
    }

    fn decode_token(token: &str) -> Result<Self, String> {
        if token.is_empty() || token.len() > MAX_TOKEN_CHARS {
            return Err("快捷方式参数长度无效".into());
        }
        if !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("快捷方式参数格式无效".into());
        }
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.as_bytes())
            .map_err(|_| "快捷方式参数解码失败".to_string())?;
        if bytes.is_empty() || bytes.len() > MAX_TOKEN_JSON_BYTES {
            return Err("快捷方式参数长度无效".into());
        }
        if base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes) != token {
            return Err("快捷方式参数编码不规范".into());
        }
        let target: ShortcutTarget =
            serde_json::from_slice(&bytes).map_err(|_| "快捷方式参数内容无效".to_string())?;
        target.validate()?;
        Ok(target)
    }

    /// 按已注册根 ID 与该根内目录稳定身份唯一解析当前实例（改名后返回新名称）。
    pub(crate) fn resolve(&self, cfg: &Settings) -> Result<ResolvedTarget, String> {
        if cfg.load_error.is_some() {
            return Err("无法读取有效启动器配置，已取消快捷启动".into());
        }
        self.validate()?;
        let mut entries = cfg.game_roots.iter().filter(|r| r.id == self.root_id);
        let entry = entries
            .next()
            .ok_or_else(|| "快捷方式对应的游戏根目录未注册，已拒绝".to_string())?;
        if entries.next().is_some() {
            return Err("快捷方式对应的游戏根目录 ID 重复，已拒绝".into());
        }
        if entry.path.trim().is_empty() {
            return Err("快捷方式对应的游戏根目录路径为空，已拒绝".into());
        }

        let root_pin = PinnedDir::open(&registered_game_root(&entry.path), "游戏根目录")?;
        if root_pin.id != self.root_dir {
            return Err("快捷方式对应的游戏根目录已被替换，已拒绝".into());
        }
        let versions_pin = PinnedDir::open(&root_pin.path.join("versions"), "版本目录")?;
        if versions_pin.id != self.versions_dir {
            return Err("快捷方式对应的版本目录已被替换，已拒绝".into());
        }

        let dir = std::fs::read_dir(&versions_pin.path)
            .map_err(|e| format!("无法遍历版本目录：{e}"))?;
        let mut scanned = 0usize;
        let mut matched = Vec::new();
        for item in dir {
            let entry = item.map_err(|e| format!("遍历版本目录失败：{e}"))?;
            scanned += 1;
            if scanned > MAX_VERSIONS_ENTRIES {
                return Err("版本目录条目过多，已拒绝解析快捷方式".into());
            }
            let file_type = match entry.file_type() {
                Ok(kind) => kind,
                Err(_) => continue,
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let Ok((handle, id, _canonical)) =
                cloning::open_plain_dir_locked(&entry.path(), "版本目录")
            else {
                continue;
            };
            let Ok(identity) = handle_identity(&handle) else {
                drop(handle);
                continue;
            };
            drop(handle);
            if (identity.volume, identity.index) != id {
                continue;
            }
            if identity == self.version_dir {
                let name = entry
                    .file_name()
                    .to_str()
                    .ok_or_else(|| "匹配的版本目录名称无效".to_string())?
                    .to_string();
                validate_version_name(&name)?;
                matched.push(name);
            }
        }
        let version = select_unique_match(matched)?;

        let version_pin = PinnedDir::open(&versions_pin.path.join(&version), "实例目录")?;
        if version_pin.id != self.version_dir {
            return Err("快捷方式对应的实例目录已被替换，已拒绝".into());
        }
        verify_instance_json(&version_pin.path, &version)?;
        root_pin.verify("游戏根目录")?;
        versions_pin.verify("版本目录")?;
        version_pin.verify("实例目录")?;

        Ok(ResolvedTarget {
            root_id: self.root_id.clone(),
            root: root_pin.path,
            version,
        })
    }

    /// 核对当前配置选择与传入路径仍是快捷方式冻结时指向的同一个根与实例。
    pub(crate) fn verify_selected(
        &self,
        cfg: &Settings,
        root: &Path,
        version: &str,
    ) -> Result<(), String> {
        if cfg.load_error.is_some() {
            return Err("无法读取有效启动器配置，已取消快捷启动".into());
        }
        self.validate()?;
        if cfg.active_root != self.root_id {
            return Err("当前选择的游戏根目录与快捷方式不一致，已拒绝".into());
        }
        validate_version_name(version)?;
        let resolved = self.resolve(cfg)?;
        if resolved.version.as_str() != version {
            return Err("当前选择的实例与快捷方式不一致，已拒绝".into());
        }

        let supplied = PinnedDir::open(root, "游戏根目录")?;
        if supplied.id != self.root_dir {
            return Err("当前游戏根目录身份与快捷方式不一致，已拒绝".into());
        }
        let configured = PinnedDir::open(Path::new(&resolved.root), "游戏根目录")?;
        if !same_path(&supplied.canonical, &configured.canonical) {
            return Err("当前游戏根目录路径与快捷方式不一致，已拒绝".into());
        }
        let supplied_versions =
            PinnedDir::open(&supplied.path.join("versions"), "版本目录")?;
        if supplied_versions.id != self.versions_dir {
            return Err("当前版本目录身份与快捷方式不一致，已拒绝".into());
        }
        let supplied_version = PinnedDir::open(
            &supplied.path.join("versions").join(version),
            "实例目录",
        )?;
        if supplied_version.id != self.version_dir {
            return Err("当前实例目录身份与快捷方式不一致，已拒绝".into());
        }
        verify_instance_json(&supplied_version.path, version)?;

        supplied.verify("游戏根目录")?;
        configured.verify("游戏根目录")?;
        supplied_versions.verify("版本目录")?;
        supplied_version.verify("实例目录")?;
        Ok(())
    }
}

/// 严格解析启动参数：跳过 exe；正常无参数返回 None；仅接受唯一的
/// `--launch-instance TOKEN`，任何坏/重复 flag、额外参数或非法 token 都报错，
/// 以便调用方拒绝启动而不是回退成普通启动。
#[allow(dead_code)] // 冻结接口：根 owner 在 main 入口接入
pub(crate) fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Option<ShortcutTarget>, String> {
    let mut iter = args.into_iter();
    let Some(_exe) = iter.next() else {
        return Ok(None);
    };
    let rest: Vec<OsString> = iter.collect();
    if rest.is_empty() {
        return Ok(None);
    }
    if rest.len() != 2 || rest[0].as_os_str() != OsStr::new("--launch-instance") {
        return Err("启动参数无效：仅支持唯一的 --launch-instance 参数".into());
    }
    let token = rest[1]
        .as_os_str()
        .to_str()
        .ok_or_else(|| "快捷方式参数不是有效的 Unicode 文本".to_string())?;
    let target = ShortcutTarget::decode_token(token)?;
    Ok(Some(target))
}

/// 在用户显式选择的 `.lnk` 路径创建快捷方式；不覆盖已有文件，不写入桌面。
#[allow(dead_code)] // 冻结接口：UI 创建快捷方式时调用
pub(crate) fn write_shortcut(
    target: &ShortcutTarget,
    destination: &Path,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        write_shortcut_windows(target, destination)
    }
    #[cfg(not(windows))]
    {
        let _ = (target, destination);
        Err("仅支持在 Windows 上创建快捷方式".into())
    }
}

fn validate_version_name(version: &str) -> Result<(), String> {
    if version.is_empty() || version.trim() != version {
        return Err("实例名称无效".into());
    }
    if version.chars().count() > 64 || version.len() > MAX_VERSION_NAME_BYTES {
        return Err("实例名称无效".into());
    }
    super::validate_name(version).map_err(|e| format!("实例名称无效：{e}"))
}

fn validate_root_id(id: &str) -> Result<(), String> {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ROOT_ID_BYTES {
        return Err("快捷方式缺少有效的游戏根目录 ID".into());
    }
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("快捷方式中的游戏根目录 ID 无效".into());
    }
    Ok(())
}

fn validate_created_at(value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return Err("快捷方式创建时间无效".into());
    }
    let number = |range: std::ops::Range<usize>| -> Result<u32, String> {
        let mut value = 0u32;
        for &byte in &bytes[range] {
            if !byte.is_ascii_digit() {
                return Err("快捷方式创建时间无效".into());
            }
            value = value * 10 + u32::from(byte - b'0');
        }
        Ok(value)
    };
    let year = number(0..4)?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err("快捷方式创建时间无效".into());
    }
    Ok(())
}

fn select_unique_match(matches: Vec<String>) -> Result<String, String> {
    let mut iter = matches.into_iter();
    let first = iter
        .next()
        .ok_or_else(|| "快捷方式指向的实例不存在或已被替换，已拒绝".to_string())?;
    if iter.next().is_some() {
        return Err("快捷方式对应的实例身份不唯一，已拒绝".into());
    }
    Ok(first)
}

fn verify_instance_json(version_dir: &Path, version: &str) -> Result<(), String> {
    let path = version_dir.join(format!("{version}.json"));
    let (file, len) = cloning::open_plain_file(&path, "版本 JSON")
        .map_err(|e| format!("实例缺少有效的版本 JSON：{}", fs_err_msg(e)))?;
    let (_id, links) =
        cloning::file_identity_links(&file).map_err(|e| format!("无法确认版本 JSON 身份：{e}"))?;
    if links != 1 {
        return Err("版本 JSON 存在硬链接，已拒绝".into());
    }
    if len == 0 {
        return Err("版本 JSON 为空，已拒绝".into());
    }
    Ok(())
}

fn normalize_abs_lexical(path: &Path) -> Result<PathBuf, String> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err("目录路径无效".into());
                }
            }
            Component::Normal(seg) => normalized.push(seg),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err("目录路径为空".into());
    }
    Ok(normalized)
}

fn verify_normalized_equiv(raw: &Path, normalized: &Path, what: &str) -> Result<(), String> {
    if raw == normalized {
        return Ok(());
    }
    let raw_canon =
        std::fs::canonicalize(raw).map_err(|e| format!("无法解析{what}：{e}"))?;
    let normalized_canon =
        std::fs::canonicalize(normalized).map_err(|e| format!("无法解析{what}：{e}"))?;
    if !same_path(&raw_canon, &normalized_canon) {
        return Err(format!("{what}路径包含链接或联接点，已拒绝"));
    }
    Ok(())
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn dir_err_msg(err: cloning::DirErr) -> String {
    match err {
        cloning::DirErr::Link(m) | cloning::DirErr::Gone(m) | cloning::DirErr::Other(m) => m,
    }
}

fn fs_err_msg(err: cloning::FsErr) -> String {
    match err {
        cloning::FsErr::Link(m) | cloning::FsErr::Missing(m) | cloning::FsErr::Other(m) => m,
        cloning::FsErr::Cancelled => "读取已取消".into(),
    }
}

fn registered_game_root_at(base: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw.trim());
    if path.is_absolute() { path } else { base.join(path) }
}

fn registered_game_root(raw: &str) -> PathBuf {
    registered_game_root_at(&crate::paths::root(), raw)
}

fn canonical_dir_hint(raw: &Path) -> Option<PathBuf> {
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(raw)
    };
    let normalized = normalize_abs_lexical(&absolute).ok()?;
    if verify_normalized_equiv(&absolute, &normalized, "目录").is_err() {
        return None;
    }
    std::fs::canonicalize(&normalized).ok()
}

/// 持有目录只读句柄与祖先目录句柄，覆盖整个复核周期并防止路径被替换。
struct PinnedDir {
    _ancestors: Vec<File>,
    handle: File,
    id: DirIdentity,
    canonical: PathBuf,
    path: PathBuf,
}

impl PinnedDir {
    fn open(raw: &Path, what: &str) -> Result<Self, String> {
        if raw.as_os_str().is_empty() {
            return Err(format!("{what}为空"));
        }
        let absolute = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("无法解析{what}：{e}"))?
                .join(raw)
        };
        let path = normalize_abs_lexical(&absolute)
            .map_err(|e| format!("{what}路径无效：{e}"))?;
        verify_normalized_equiv(&absolute, &path, what)?;
        let ancestors = super::safe_fs::local_dir_pins(&path)
            .ok_or_else(|| format!("{what}路径不安全：{}", path.display()))?;
        let (handle, id, canonical) =
            cloning::open_plain_dir_locked(&path, what).map_err(dir_err_msg)?;
        let held = handle_identity(&handle)
            .map_err(|e| format!("无法确认{what}身份：{e}"))?;
        if (held.volume, held.index) != id {
            return Err(format!("{what}身份不一致，已拒绝"));
        }
        Ok(Self {
            _ancestors: ancestors,
            handle,
            id: held,
            canonical,
            path,
        })
    }

    fn verify(&self, what: &str) -> Result<(), String> {
        let held = handle_identity(&self.handle)
            .map_err(|e| format!("无法确认{what}身份：{e}"))?;
        if held != self.id {
            return Err(format!("{what}句柄身份已变化，已拒绝"));
        }
        let (handle, id, canonical) =
            cloning::open_plain_dir_locked(&self.path, what).map_err(dir_err_msg)?;
        let reopened = handle_identity(&handle)
            .map_err(|e| format!("无法确认{what}身份：{e}"))?;
        drop(handle);
        if (reopened.volume, reopened.index) != id
            || reopened != self.id
            || !same_path(&canonical, &self.canonical)
        {
            return Err(format!("{what}已被替换，已拒绝"));
        }
        Ok(())
    }
}

#[cfg(windows)]
const LNK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

#[cfg(windows)]
const LNK_HEADER_BYTES: usize = 76;

#[cfg(windows)]
const MAX_LNK_BYTES: u64 = 1024 * 1024;

// Native Unicode IShellLinkW/IPersistFile helper. WScript.Shell's automation
// wrapper can lose Unicode .lnk paths (e.g. non-ANSI names on English-locale
// Windows); the COM interfaces below take and return UTF-16 directly.
#[cfg(windows)]
const SHORTCUT_SCRIPT: &str = r##"$ErrorActionPreference = 'Stop'
$code = @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

[ComImport]
[InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
[Guid("000214F9-0000-0000-C000-000000000046")]
public interface IGlazeShellLinkW
{
    [PreserveSig] int GetPath(IntPtr pszFile, int cch, IntPtr pfd, uint fFlags);
    [PreserveSig] int GetIDList(out IntPtr ppidl);
    [PreserveSig] int SetIDList(IntPtr pidl);
    [PreserveSig] int GetDescription(IntPtr pszName, int cch);
    [PreserveSig] int SetDescription([MarshalAs(UnmanagedType.LPWStr)] string pszName);
    [PreserveSig] int GetWorkingDirectory(IntPtr pszDir, int cch);
    [PreserveSig] int SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string pszDir);
    [PreserveSig] int GetArguments(IntPtr pszArgs, int cch);
    [PreserveSig] int SetArguments([MarshalAs(UnmanagedType.LPWStr)] string pszArgs);
    [PreserveSig] int GetHotkey(out ushort pwHotkey);
    [PreserveSig] int SetHotkey(ushort wHotkey);
    [PreserveSig] int GetShowCmd(out int piShowCmd);
    [PreserveSig] int SetShowCmd(int iShowCmd);
    [PreserveSig] int GetIconLocation(IntPtr pszIconPath, int cchIconPath, out int piIcon);
    [PreserveSig] int SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string pszIcon, int iIcon);
    [PreserveSig] int SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string pszPathRel, uint dwReserved);
    [PreserveSig] int Resolve(IntPtr hwnd, uint fFlags);
    [PreserveSig] int SetPath([MarshalAs(UnmanagedType.LPWStr)] string pszFile);
}

[ComImport]
[InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
[Guid("0000010b-0000-0000-C000-000000000046")]
public interface IGlazePersistFile
{
    [PreserveSig] int GetClassID(out Guid pClassID);
    [PreserveSig] int IsDirty();
    [PreserveSig] int Load([MarshalAs(UnmanagedType.LPWStr)] string pszFileName, uint dwMode);
    [PreserveSig] int Save([MarshalAs(UnmanagedType.LPWStr)] string pszFileName, [MarshalAs(UnmanagedType.Bool)] bool fRemember);
    [PreserveSig] int SaveCompleted([MarshalAs(UnmanagedType.LPWStr)] string pszFileName);
    [PreserveSig] int GetCurFile(out IntPtr ppszFileName);
}

public static class GlazeShortcutIo
{
    private const int MaxChars = 32768;
    private const uint RawPath = 4;
    private const int ShowNormal = 1;

    public static void Write(string lnkPath, string targetPath, string arguments, string workingDirectory)
    {
        Require(lnkPath, "shortcut path");
        Require(targetPath, "shortcut target");
        Require(arguments, "shortcut arguments");
        Require(workingDirectory, "shortcut workdir");
        object instance = CreateShellLink();
        IGlazeShellLinkW link = (IGlazeShellLinkW)instance;
        Check("SetPath", link.SetPath(targetPath));
        Check("SetArguments", link.SetArguments(arguments));
        Check("SetWorkingDirectory", link.SetWorkingDirectory(workingDirectory));
        Check("SetShowCmd", link.SetShowCmd(ShowNormal));
        IGlazePersistFile file = (IGlazePersistFile)instance;
        Check("IPersistFile.Save", file.Save(lnkPath, true));
    }

    public static void Read(string lnkPath, string outPath)
    {
        Require(lnkPath, "shortcut read path");
        Require(outPath, "shortcut output path");
        object instance = CreateShellLink();
        IGlazePersistFile file = (IGlazePersistFile)instance;
        Check("IPersistFile.Load", file.Load(lnkPath, 0));
        IGlazeShellLinkW link = (IGlazeShellLinkW)instance;
        string target = ReadField(link, 0);
        string arguments = ReadField(link, 1);
        string workdir = ReadField(link, 2);
        string json = "{\"target\":" + JsonString(target) + ",\"arguments\":" + JsonString(arguments) + ",\"workdir\":" + JsonString(workdir) + "}";
        using (FileStream stream = new FileStream(outPath, FileMode.CreateNew, FileAccess.Write, FileShare.None))
        using (StreamWriter writer = new StreamWriter(stream, new UTF8Encoding(false)))
        {
            writer.Write(json);
        }
    }

    private static object CreateShellLink()
    {
        Type type = Type.GetTypeFromCLSID(new Guid("00021401-0000-0000-C000-000000000046"));
        return Activator.CreateInstance(type);
    }

    private static void Require(string value, string what)
    {
        if (string.IsNullOrEmpty(value))
        {
            throw new Exception(what + " is missing");
        }
    }

    private static void Check(string operation, int hr)
    {
        if (hr < 0)
        {
            throw new Exception(operation + " failed HRESULT=0x" + hr.ToString("X8"));
        }
    }

    private static string ReadField(IGlazeShellLinkW link, int field)
    {
        IntPtr buffer = Marshal.AllocHGlobal(MaxChars * 2);
        try
        {
            Marshal.Copy(new byte[MaxChars * 2], 0, buffer, MaxChars * 2);
            int hr;
            if (field == 0)
            {
                hr = link.GetPath(buffer, MaxChars, IntPtr.Zero, RawPath);
            }
            else if (field == 1)
            {
                hr = link.GetArguments(buffer, MaxChars);
            }
            else
            {
                hr = link.GetWorkingDirectory(buffer, MaxChars);
            }
            if (hr < 0)
            {
                throw new Exception(FieldName(field) + " read failed HRESULT=0x" + hr.ToString("X8"));
            }
            int len = 0;
            while (len < MaxChars && Marshal.ReadInt16(buffer, len * 2) != 0) len++;
            if (len == MaxChars) throw new Exception(FieldName(field) + " is not terminated");
            string value = Marshal.PtrToStringUni(buffer, len);
            return value == null ? "" : value;
        }
        finally
        {
            Marshal.FreeHGlobal(buffer);
        }
    }

    private static string FieldName(int field)
    {
        if (field == 0) return "target";
        if (field == 1) return "arguments";
        return "workdir";
    }

    private static string JsonString(string value)
    {
        StringBuilder builder = new StringBuilder(value.Length + 2);
        builder.Append('"');
        for (int i = 0; i < value.Length; i++)
        {
            char c = value[i];
            if (c == '"') builder.Append("\\\"");
            else if (c == '\\') builder.Append("\\\\");
            else if (c == '\b') builder.Append("\\b");
            else if (c == '\f') builder.Append("\\f");
            else if (c == '\n') builder.Append("\\n");
            else if (c == '\r') builder.Append("\\r");
            else if (c == '\t') builder.Append("\\t");
            else if (c < ' ' || c > '~')
            {
                builder.Append("\\u");
                builder.Append(((int)c).ToString("x4"));
            }
            else
            {
                builder.Append(c);
            }
        }
        builder.Append('"');
        return builder.ToString();
    }
}
'@
Add-Type -TypeDefinition $code -Language CSharp
$op = $env:GLAZE_G15_SHORTCUT_OP
if ($op -eq 'write') {
    [GlazeShortcutIo]::Write($env:GLAZE_G15_SHORTCUT_TMP, $env:GLAZE_G15_SHORTCUT_EXE, $env:GLAZE_G15_SHORTCUT_ARGS, $env:GLAZE_G15_SHORTCUT_WORKDIR)
} elseif ($op -eq 'read') {
    [GlazeShortcutIo]::Read($env:GLAZE_G15_SHORTCUT_READ_LNK, $env:GLAZE_G15_SHORTCUT_READ_OUT)
} else {
    throw 'Unknown shortcut operation'
}
"##;

#[cfg(windows)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortcutReadback {
    target: String,
    arguments: String,
    workdir: String,
}

#[cfg(windows)]
const SHORTCUT_TEMP_FILE: &str = "shortcut.lnk";

#[cfg(windows)]
const SHORTCUT_READBACK_FILE: &str = "readback.json";

#[cfg(windows)]
const MAX_READBACK_BYTES: u64 = 64 * 1024;

// Add-Type compiles the fixed C# COM helper in-process; allow a little extra
// startup time beyond the previous pure-PowerShell script.
#[cfg(windows)]
const CHILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const GENERIC_READ: u32 = 0x8000_0000;

#[cfg(windows)]
const ACCESS_DELETE: u32 = 0x0001_0000;

#[cfg(windows)]
fn encode_powershell(script: &str) -> String {
    let wide: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(&wide)
}

/// 只使用系统目录下固定的 Windows PowerShell 绝对路径，不按 PATH/当前目录查找。
#[cfg(windows)]
fn powershell_path() -> Result<PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 260];
    // SAFETY: buf 有效且长度匹配，成功时系统写入以 NUL 结尾的目录路径。
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || len as usize >= buf.len() {
        return Err("无法确定 Windows 系统目录，已拒绝创建快捷方式".into());
    }
    let mut path = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
    path.push("WindowsPowerShell");
    path.push("v1.0");
    path.push("powershell.exe");
    if !path.is_absolute() {
        return Err("Windows PowerShell 路径无效，已拒绝创建快捷方式".into());
    }
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|e| format!("无法确认 Windows PowerShell：{e}"))?;
    if cloning::is_reparse(&meta) || !meta.is_file() {
        return Err("Windows PowerShell 不是有效的普通文件，已拒绝创建快捷方式".into());
    }
    Ok(path)
}

#[cfg(windows)]
enum ScriptOutcome {
    Completed,
    TimedOut,
}

#[cfg(windows)]
fn run_powershell_script(
    script: &str,
    envs: &[(&str, &OsStr)],
    what: &str,
) -> Result<(), String> {
    match run_script_once(script, envs, what)? {
        ScriptOutcome::Completed => Ok(()),
        ScriptOutcome::TimedOut => Err(format!("{what}超时，已终止")),
    }
}

#[cfg(windows)]
fn create_with_retry(
    mut create: impl FnMut() -> Result<ScriptOutcome, String>,
    verify_dirs: impl FnOnce() -> Result<(), String>,
    staged: &Path,
    dest: &Path,
) -> Result<(), String> {
    if matches!(create()?, ScriptOutcome::Completed) {
        return Ok(());
    }
    // 只有已回收的超时进程可以重试。即使只留下部分文件，也不覆盖。
    verify_dirs()?;
    ensure_dest_absent(dest)?;
    ensure_dest_absent(staged).map_err(|e| format!("快捷方式创建超时，跳过重试：{e}"))?;
    crate::log_warn!("快捷方式创建超时，未生成文件，重试一次");
    match create()? {
        ScriptOutcome::Completed => Ok(()),
        ScriptOutcome::TimedOut => Err("快捷方式创建组件重试仍超时，已终止".into()),
    }
}

#[cfg(windows)]
fn run_script_once(
    script: &str,
    envs: &[(&str, &OsStr)],
    what: &str,
) -> Result<ScriptOutcome, String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let powershell = powershell_path()?;
    let system_dir = powershell
        .parent()
        .ok_or_else(|| "Windows PowerShell 路径无效".to_string())?;
    let mut command = Command::new(&powershell);
    command
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-Sta")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-WindowStyle")
        .arg("Hidden")
        .arg("-EncodedCommand")
        .arg(encode_powershell(script))
        .current_dir(system_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    for &(key, value) in envs {
        command.env(key, value);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("无法启动{what}：{e}"))?;
    let started = std::time::Instant::now();
    let deadline = started + CHILD_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(ScriptOutcome::Completed);
                }
                return Err(format!("{what}失败"));
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    crate::log_warn!(
                        "{what}超时，PowerShell PID={}，耗时={}ms，限时={}ms",
                        child.id(), started.elapsed().as_millis(), CHILD_TIMEOUT.as_millis()
                    );
                    child.kill().map_err(|e| format!("{what}超时，终止失败：{e}"))?;
                    child.wait().map_err(|e| format!("{what}超时，无法确认进程退出：{e}"))?;
                    return Ok(ScriptOutcome::TimedOut);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待{what}失败：{e}"));
            }
        }
    }
}

#[cfg(windows)]
fn validate_destination_name(name: &str) -> Result<(), String> {
    let path = Path::new(name);
    let ok_ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
    if !ok_ext || name.len() <= 4 {
        return Err("快捷方式文件名必须以 .lnk 结尾".into());
    }
    let stem_ok = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| !stem.is_empty());
    if !stem_ok {
        return Err("快捷方式文件名无效".into());
    }
    super::safe_fs::validate_segment(name)
        .map_err(|e| format!("快捷方式文件名无效：{e}"))?;
    Ok(())
}

#[cfg(windows)]
fn ensure_dest_absent(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err("目标文件已存在，拒绝覆盖".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("检查目标路径失败：{e}")),
    }
}

#[cfg(windows)]
fn open_owned_plain_file(
    path: &Path,
    what: &str,
    delete_access: bool,
) -> Result<(File, DirIdentity, u64), String> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    open_owned_plain_file_with_share(
        path,
        what,
        delete_access,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

#[cfg(windows)]
fn open_owned_plain_file_with_share(
    path: &Path,
    what: &str,
    delete_access: bool,
    share: u32,
) -> Result<(File, DirIdentity, u64), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("找不到{what}：{}", path.display()));
        }
        Err(e) => return Err(format!("检查{what}失败 {}：{e}", path.display())),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(format!("{what} {} 是符号链接或联接点，已拒绝", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("{what} {} 不是普通文件", path.display()));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let mut access = GENERIC_READ;
    if delete_access {
        access |= ACCESS_DELETE;
    }
    options.access_mode(access);
    options.share_mode(share);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options
        .open(path)
        .map_err(|e| format!("打开{what}失败 {}：{e}", path.display()))?;
    let meta2 = file
        .metadata()
        .map_err(|e| format!("检查{what}失败 {}：{e}", path.display()))?;
    if cloning::is_reparse(&meta2) || meta2.file_type().is_symlink() || !meta2.is_file() {
        return Err(format!("{what} {} 不是普通文件，已拒绝", path.display()));
    }
    let identity = handle_identity(&file)
        .map_err(|e| format!("无法确认{what}身份：{e}"))?;
    let (fid, links) = cloning::file_identity_links(&file)
        .map_err(|e| format!("无法确认{what}身份：{e}"))?;
    if links != 1 {
        return Err(format!("{what}存在硬链接，已拒绝"));
    }
    if (identity.volume, identity.index) != (fid.volume, fid.index) {
        return Err(format!("{what}身份不一致，已拒绝"));
    }
    Ok((file, identity, meta2.len()))
}

#[cfg(windows)]
fn mark_delete_handle(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    let info = [1u8; 1];
    // FileDispositionInfo = 4
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            4,
            info.as_ptr() as *const core::ffi::c_void,
            info.len() as u32,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// 只按句柄核实的自有身份标记删除，绝不删除被外部替换的临时文件。
#[cfg(windows)]
fn cleanup_temp_file(path: &Path, expected: Option<&DirIdentity>) {
    let Some(expected) = expected else {
        return;
    };
    let Ok((file, identity, _len)) = open_owned_plain_file(path, "临时快捷方式", true)
    else {
        return;
    };
    if identity != *expected {
        return;
    }
    let _ = mark_delete_handle(&file);
}

/// 仅对已记录身份的空临时目录设置删除，不触碰其中任何外部文件。
#[cfg(windows)]
fn cleanup_temp_dir(path: &Path, expected: Option<&DirIdentity>) {
    let Some(expected) = expected else {
        return;
    };
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options.access_mode(GENERIC_READ | ACCESS_DELETE);
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let Ok(file) = options.open(path) else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    if cloning::is_reparse(&meta) || !meta.is_dir() {
        return;
    }
    let Ok(identity) = handle_identity(&file) else {
        return;
    };
    if identity != *expected {
        return;
    }
    let _ = mark_delete_handle(&file);
}

#[cfg(windows)]
fn read_shortcut_back(
    readback_path: &Path,
    expected_exe: &Path,
    expected_arguments: &str,
    expected_workdir: &Path,
) -> Result<(), String> {
    use std::io::Read;
    let (mut file, _identity, len) =
        open_owned_plain_file(readback_path, "快捷方式回读结果", true)?;
    if len == 0 || len > MAX_READBACK_BYTES {
        return Err("快捷方式回读结果大小无效".into());
    }
    let mut buf = Vec::new();
    (&mut file)
        .take(len + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取快捷方式回读结果失败：{e}"))?;
    if buf.len() as u64 != len {
        return Err("快捷方式回读结果大小不一致".into());
    }
    let rb: ShortcutReadback = serde_json::from_slice(&buf)
        .map_err(|_| "快捷方式回读结果格式无效".to_string())?;
    if rb.target.is_empty() {
        return Err("创建的快捷方式目标路径为空，已拒绝发布".into());
    }
    if !same_path(Path::new(&rb.target), expected_exe) {
        return Err("创建的快捷方式目标路径与预期不一致，已拒绝发布".into());
    }
    if rb.arguments.is_empty() {
        return Err("创建的快捷方式参数为空，已拒绝发布".into());
    }
    if rb.arguments != expected_arguments {
        return Err("创建的快捷方式参数与预期不一致，已拒绝发布".into());
    }
    if rb.workdir.is_empty() {
        return Err("创建的快捷方式工作目录为空，已拒绝发布".into());
    }
    if !same_path(Path::new(&rb.workdir), expected_workdir) {
        return Err("创建的快捷方式工作目录与预期不一致，已拒绝发布".into());
    }
    // Delete only a readback file whose contents have been verified. An invalid
    // or externally replaced staging entry is not adopted for cleanup.
    let _ = mark_delete_handle(&file);
    Ok(())
}

#[cfg(windows)]
fn write_shortcut_windows(target: &ShortcutTarget, destination: &Path) -> Result<(), String> {
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;

    target.validate()?;
    let token = target.encode_token()?;
    if !destination.is_absolute() {
        return Err("快捷方式保存路径必须是绝对路径".into());
    }
    let dest_abs = normalize_abs_lexical(destination)
        .map_err(|e| format!("快捷方式保存路径无效：{e}"))?;
    let parent_raw = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "快捷方式保存路径缺少所在目录".to_string())?;
    let parent_path = dest_abs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "快捷方式保存路径缺少所在目录".to_string())?
        .to_path_buf();
    let file_name = dest_abs
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "快捷方式文件名无效".to_string())?
        .to_string();
    validate_destination_name(&file_name)?;

    let parent_pin = PinnedDir::open(&parent_path, "快捷方式保存目录")?;
    let raw_parent_canon = std::fs::canonicalize(parent_raw)
        .map_err(|e| format!("快捷方式保存目录不可用：{e}"))?;
    if !same_path(&raw_parent_canon, &parent_pin.canonical) {
        return Err("快捷方式保存目录路径不一致，已拒绝".into());
    }
    let dest = parent_pin.path.join(&file_name);
    ensure_dest_absent(&dest)?;

    let exe = std::env::current_exe().map_err(|e| format!("无法确定当前程序路径：{e}"))?;
    let exe_meta =
        std::fs::metadata(&exe).map_err(|e| format!("无法确认当前程序路径：{e}"))?;
    if !exe_meta.is_file() {
        return Err("当前程序路径不是文件".into());
    }
    let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().collect();
    if exe_wide.is_empty() || exe_wide.contains(&0) {
        return Err("当前程序路径无效".into());
    }
    let workdir = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "当前程序路径缺少所在目录".to_string())?
        .to_path_buf();
    let workdir_meta =
        std::fs::metadata(&workdir).map_err(|e| format!("无法确认当前程序目录：{e}"))?;
    if !workdir_meta.is_dir() {
        return Err("当前程序目录不可用".into());
    }
    let arguments = format!("--launch-instance {token}");

    let mut temp_dir = None;
    for _ in 0..8 {
        let candidate = parent_pin
            .path
            .join(format!(".glaze-g15-{}", uuid::Uuid::new_v4()));
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                temp_dir = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时快捷方式目录失败：{e}")),
        }
    }
    let temp_dir_path =
        temp_dir.ok_or_else(|| "无法生成唯一的临时快捷方式目录".to_string())?;
    let temp_dir_pin = PinnedDir::open(&temp_dir_path, "临时快捷方式目录")?;
    let temp_dir_id = temp_dir_pin.id;
    let temp_lnk = temp_dir_pin.path.join(SHORTCUT_TEMP_FILE);
    let readback_path = temp_dir_pin.path.join(SHORTCUT_READBACK_FILE);

    let mut staged_id: Option<DirIdentity> = None;
    let result = (|| -> Result<(), String> {
        match std::fs::symlink_metadata(&readback_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err("临时回读路径已存在，已拒绝".into()),
            Err(e) => return Err(format!("检查临时回读路径失败：{e}")),
        }
        let write_envs = [
            ("GLAZE_G15_SHORTCUT_OP", OsStr::new("write")),
            ("GLAZE_G15_SHORTCUT_TMP", temp_lnk.as_os_str()),
            ("GLAZE_G15_SHORTCUT_EXE", exe.as_os_str()),
            ("GLAZE_G15_SHORTCUT_ARGS", OsStr::new(arguments.as_str())),
            ("GLAZE_G15_SHORTCUT_WORKDIR", workdir.as_os_str()),
        ];
        create_with_retry(
            || run_script_once(SHORTCUT_SCRIPT, &write_envs, "快捷方式创建组件"),
            || {
                parent_pin.verify("快捷方式保存目录")?;
                temp_dir_pin.verify("临时快捷方式目录")?;
                ensure_dest_absent(&readback_path)
            },
            &temp_lnk,
            &dest,
        )?;

        parent_pin.verify("快捷方式保存目录")?;
        temp_dir_pin.verify("临时快捷方式目录")?;

        let (mut file, staged_identity, len) =
            open_owned_plain_file(&temp_lnk, "临时快捷方式", false)?;
        if len < LNK_HEADER_BYTES as u64 || len > MAX_LNK_BYTES {
            return Err("生成的快捷方式文件大小无效".into());
        }
        let mut staged_bytes = Vec::with_capacity(len as usize);
        (&mut file)
            .take(len + 1)
            .read_to_end(&mut staged_bytes)
            .map_err(|e| format!("读取临时快捷方式失败：{e}"))?;
        drop(file);
        if staged_bytes.len() as u64 != len
            || staged_bytes[0..4] != [0x4C, 0, 0, 0][..]
            || staged_bytes[4..20] != LNK_CLSID[..]
        {
            return Err("生成的快捷方式文件格式无效".into());
        }
        staged_id = Some(staged_identity);

        let read_envs = [
            ("GLAZE_G15_SHORTCUT_OP", OsStr::new("read")),
            ("GLAZE_G15_SHORTCUT_READ_LNK", temp_lnk.as_os_str()),
            ("GLAZE_G15_SHORTCUT_READ_OUT", readback_path.as_os_str()),
        ];
        run_powershell_script(SHORTCUT_SCRIPT, &read_envs, "快捷方式回读组件")?;
        temp_dir_pin.verify("临时快捷方式目录")?;
        read_shortcut_back(&readback_path, &exe, &arguments, &workdir)?;

        let (mut file, staged_again, len_again) =
            open_owned_plain_file(&temp_lnk, "临时快捷方式", true)?;
        if staged_again != staged_identity || len_again != len {
            return Err("临时快捷方式在回读期间已被替换，已拒绝发布".into());
        }
        let mut final_bytes = Vec::with_capacity(len_again as usize);
        (&mut file)
            .take(len_again + 1)
            .read_to_end(&mut final_bytes)
            .map_err(|e| format!("读取临时快捷方式失败：{e}"))?;
        if final_bytes != staged_bytes {
            return Err("临时快捷方式内容在回读期间已变化，已拒绝发布".into());
        }
        ensure_dest_absent(&dest)?;
        parent_pin.verify("快捷方式保存目录")?;
        temp_dir_pin.verify("临时快捷方式目录")?;
        super::safe_fs::rename_handle_noreplace(&file, &dest).map_err(|e| {
            if cloning::is_already_exists_error(&e)
                || std::fs::symlink_metadata(&dest).is_ok()
            {
                "目标文件已存在，拒绝覆盖".to_string()
            } else {
                format!("发布快捷方式失败：{e}")
            }
        })?;
        drop(file);

        // Verify Shell semantics at the final location, not only the bytes in the
        // staging directory: the Shell can resolve a link relative to its location.
        let final_readback_path = temp_dir_pin.path.join("published-readback.json");
        let final_read_envs = [
            ("GLAZE_G15_SHORTCUT_OP", OsStr::new("read")),
            ("GLAZE_G15_SHORTCUT_READ_LNK", dest.as_os_str()),
            ("GLAZE_G15_SHORTCUT_READ_OUT", final_readback_path.as_os_str()),
        ];
        let published_check = (|| {
            ensure_dest_absent(&final_readback_path)?;
            parent_pin.verify("快捷方式保存目录")?;
            temp_dir_pin.verify("临时快捷方式目录")?;
            run_powershell_script(SHORTCUT_SCRIPT, &final_read_envs, "已保存快捷方式回读组件")?;
            read_shortcut_back(&final_readback_path, &exe, &arguments, &workdir)
        })();
        if let Err(error) = published_check {
            // Never delete a replaced or modified destination on a failed publication.
            if parent_pin.verify("快捷方式保存目录").is_ok() {
                // Deny write/delete sharing while comparing bytes and deleting.
                // If somebody else has the file open incompatibly, leave it alone.
                if let Ok((mut owned, identity, length)) = open_owned_plain_file_with_share(
                    &dest, "快捷方式", true,
                    windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ,
                ) {
                    let mut bytes = Vec::new();
                    if identity == staged_identity
                        && length == len
                        && (&mut owned).take(len + 1).read_to_end(&mut bytes).is_ok()
                        && bytes == staged_bytes
                    {
                        let _ = mark_delete_handle(&owned);
                    }
                }
            }
            return Err(error);
        }

        parent_pin.verify("快捷方式保存目录")?;
        temp_dir_pin.verify("临时快捷方式目录")?;
        match std::fs::symlink_metadata(&temp_lnk) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err("临时快捷方式发布后仍存在，已拒绝".into()),
            Err(e) => return Err(format!("检查临时快捷方式发布结果失败：{e}")),
        }
        let (mut check_file, check_identity, check_len) =
            open_owned_plain_file(&dest, "快捷方式", false)?;
        let mut check_bytes = Vec::with_capacity(check_len as usize);
        (&mut check_file)
            .take(check_len + 1)
            .read_to_end(&mut check_bytes)
            .map_err(|e| format!("读取已保存的快捷方式失败：{e}"))?;
        drop(check_file);
        if check_identity != staged_identity
            || check_len != len
            || check_bytes != staged_bytes
        {
            return Err("快捷方式发布后身份校验失败，已拒绝".into());
        }
        Ok(())
    })();
    drop(temp_dir_pin);
    if result.is_err() {
        cleanup_temp_file(&temp_lnk, staged_id.as_ref());
    }
    cleanup_temp_dir(&temp_dir_path, Some(&temp_dir_id));
    result
}
