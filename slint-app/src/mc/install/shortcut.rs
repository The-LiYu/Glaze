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
}

impl DirIdentity {
    fn from_pair(id: (u64, u64)) -> Self {
        Self { volume: id.0, index: id.1 }
    }

    fn pair(self) -> (u64, u64) {
        (self.volume, self.index)
    }

    fn validate(self) -> Result<(), String> {
        if self.volume == 0 && self.index == 0 {
            return Err("快捷方式缺少有效的目录身份".into());
        }
        Ok(())
    }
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
        validate_version_name(version)?;
        let root_pin = PinnedDir::open(root, "游戏根目录")?;

        let mut matched = Vec::new();
        for entry in &cfg.game_roots {
            if entry.path.is_empty() {
                continue;
            }
            let Some(canonical) = canonical_dir_hint(Path::new(&entry.path)) else {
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

        let cfg_root = PinnedDir::open(Path::new(&entry.path), "游戏根目录")?;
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
            root_dir: DirIdentity::from_pair(cfg_root.id),
            versions_dir: DirIdentity::from_pair(versions_pin.id),
            version_dir: DirIdentity::from_pair(version_pin.id),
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
        self.validate()?;
        let mut entries = cfg.game_roots.iter().filter(|r| r.id == self.root_id);
        let entry = entries
            .next()
            .ok_or_else(|| "快捷方式对应的游戏根目录未注册，已拒绝".to_string())?;
        if entries.next().is_some() {
            return Err("快捷方式对应的游戏根目录 ID 重复，已拒绝".into());
        }
        if entry.path.is_empty() {
            return Err("快捷方式对应的游戏根目录路径为空，已拒绝".into());
        }

        let root_pin = PinnedDir::open(Path::new(&entry.path), "游戏根目录")?;
        if root_pin.id != self.root_dir.pair() {
            return Err("快捷方式对应的游戏根目录已被替换，已拒绝".into());
        }
        let versions_pin = PinnedDir::open(&root_pin.path.join("versions"), "版本目录")?;
        if versions_pin.id != self.versions_dir.pair() {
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
            drop(handle);
            if id == self.version_dir.pair() {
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
        if version_pin.id != self.version_dir.pair() {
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
        if supplied.id != self.root_dir.pair() {
            return Err("当前游戏根目录身份与快捷方式不一致，已拒绝".into());
        }
        let configured = PinnedDir::open(Path::new(&resolved.root), "游戏根目录")?;
        if !same_path(&supplied.canonical, &configured.canonical) {
            return Err("当前游戏根目录路径与快捷方式不一致，已拒绝".into());
        }
        let supplied_versions =
            PinnedDir::open(&supplied.path.join("versions"), "版本目录")?;
        if supplied_versions.id != self.versions_dir.pair() {
            return Err("当前版本目录身份与快捷方式不一致，已拒绝".into());
        }
        let supplied_version = PinnedDir::open(
            &supplied.path.join("versions").join(version),
            "实例目录",
        )?;
        if supplied_version.id != self.version_dir.pair() {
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
    id: (u64, u64),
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
        let ancestors = super::health::local_dir_pins(&path)
            .ok_or_else(|| format!("{what}路径不安全：{}", path.display()))?;
        let (handle, id, canonical) =
            cloning::open_plain_dir_locked(&path, what).map_err(dir_err_msg)?;
        let held = cloning::directory_id(&handle)
            .map_err(|e| format!("无法确认{what}身份：{e}"))?;
        if held != id {
            return Err(format!("{what}身份不一致，已拒绝"));
        }
        Ok(Self {
            _ancestors: ancestors,
            handle,
            id,
            canonical,
            path,
        })
    }

    fn verify(&self, what: &str) -> Result<(), String> {
        let held = cloning::directory_id(&self.handle)
            .map_err(|e| format!("无法确认{what}身份：{e}"))?;
        if held != self.id {
            return Err(format!("{what}句柄身份已变化，已拒绝"));
        }
        let (_handle, id, canonical) =
            cloning::open_plain_dir_locked(&self.path, what).map_err(dir_err_msg)?;
        if id != self.id || !same_path(&canonical, &self.canonical) {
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

#[cfg(windows)]
const WRITE_SHORTCUT_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($env:GLAZE_G15_SHORTCUT_TMP)
$shortcut.TargetPath = $env:GLAZE_G15_SHORTCUT_EXE
$shortcut.Arguments = $env:GLAZE_G15_SHORTCUT_ARGS
$shortcut.WorkingDirectory = $env:GLAZE_G15_SHORTCUT_WORKDIR
$shortcut.WindowStyle = 1
$shortcut.Save()
"#;

#[cfg(windows)]
fn encode_powershell(script: &str) -> String {
    let wide: Vec<u8> = script
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(&wide)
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
    crate::mc::modpack::missing::validate_segment(name)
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
fn cleanup_temp(path: &Path, expected_id: Option<(u64, u64)>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_file() || cloning::is_reparse(&meta) {
        return;
    }
    if let Some(expected) = expected_id {
        let Ok((file, _)) = cloning::open_plain_file(path, "临时快捷方式") else {
            return;
        };
        let Ok((id, links)) = cloning::file_identity_links(&file) else {
            return;
        };
        if links != 1 || (id.volume, id.index) != expected {
            return;
        }
    }
    let _ = std::fs::remove_file(path);
}

#[cfg(windows)]
fn write_shortcut_windows(target: &ShortcutTarget, destination: &Path) -> Result<(), String> {
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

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

    let mut temp_path = None;
    for _ in 0..8 {
        let candidate = parent_pin
            .path
            .join(format!(".glaze-g15-{}.lnk", uuid::Uuid::new_v4()));
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                temp_path = Some(candidate);
                break;
            }
            Ok(_) => continue,
            Err(e) => return Err(format!("检查临时快捷方式路径失败：{e}")),
        }
    }
    let temp_path =
        temp_path.ok_or_else(|| "无法生成唯一的临时快捷方式路径".to_string())?;

    let encoded = encode_powershell(WRITE_SHORTCUT_SCRIPT);
    let mut staged_id: Option<(u64, u64)> = None;
    let result = (|| -> Result<(), String> {
        let mut command = Command::new("powershell.exe");
        command
            .arg("-NoLogo")
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-WindowStyle")
            .arg("Hidden")
            .arg("-EncodedCommand")
            .arg(&encoded)
            .env("GLAZE_G15_SHORTCUT_TMP", &temp_path)
            .env("GLAZE_G15_SHORTCUT_EXE", &exe)
            .env("GLAZE_G15_SHORTCUT_ARGS", &arguments)
            .env("GLAZE_G15_SHORTCUT_WORKDIR", &workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x08000000);
        let status = command
            .status()
            .map_err(|e| format!("无法启动快捷方式创建组件：{e}"))?;
        if !status.success() {
            return Err("创建快捷方式失败".into());
        }

        parent_pin.verify("快捷方式保存目录")?;
        let (mut file, len) = cloning::open_plain_file(&temp_path, "临时快捷方式")
            .map_err(|e| format!("快捷方式未生成：{}", fs_err_msg(e)))?;
        let (fid, links) = cloning::file_identity_links(&file)
            .map_err(|e| format!("无法确认临时快捷方式身份：{e}"))?;
        if links != 1 {
            return Err("临时快捷方式存在硬链接，已拒绝".into());
        }
        if len < LNK_HEADER_BYTES as u64 || len > MAX_LNK_BYTES {
            return Err("生成的快捷方式文件大小无效".into());
        }
        let mut header = [0u8; 20];
        file.read_exact(&mut header)
            .map_err(|e| format!("读取临时快捷方式失败：{e}"))?;
        drop(file);
        if header[0..4] != [0x4C, 0, 0, 0][..] || header[4..20] != LNK_CLSID[..] {
            return Err("生成的快捷方式文件格式无效".into());
        }
        let id = (fid.volume, fid.index);
        staged_id = Some(id);

        ensure_dest_absent(&dest)?;
        parent_pin.verify("快捷方式保存目录")?;
        cloning::rename_dir_no_replace(&temp_path, &dest).map_err(|e| {
            if cloning::is_already_exists_error(&e)
                || std::fs::symlink_metadata(&dest).is_ok()
            {
                "目标文件已存在，拒绝覆盖".to_string()
            } else {
                format!("发布快捷方式失败：{e}")
            }
        })?;

        parent_pin.verify("快捷方式保存目录")?;
        let (check, check_len) = cloning::open_plain_file(&dest, "快捷方式")
            .map_err(|e| format!("无法确认已保存的快捷方式：{}", fs_err_msg(e)))?;
        let (check_id, check_links) = cloning::file_identity_links(&check)
            .map_err(|e| format!("无法确认快捷方式身份：{e}"))?;
        if check_links != 1 || (check_id.volume, check_id.index) != id || check_len != len {
            return Err("快捷方式发布后身份校验失败，已拒绝".into());
        }
        Ok(())
    })();
    if result.is_err() {
        cleanup_temp(&temp_path, staged_id);
    }
    result
}
