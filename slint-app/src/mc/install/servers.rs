//! G14：启动器级服务器收藏、Java TCP 状态查询与实例直连能力核实。
//!
//! 服务器列表独立保存在启动器根目录 `servers.json`，只记录用户主动保存的
//! 显示名称与规范化地址；不读写 Minecraft 实例内 `servers.dat`。
//! 所有读写都拒绝损坏 / 未知 schema / 符号链接 / 联接点 / 硬链接，
//! 通过同目录临时文件 + 同步 + 身份复核 + 改名原子替换，失败保留旧文件。
//!
//! 直连能力只依据本地版本元数据与保守的已知正式版清单判断，
//! 无法证明支持时明确拒绝，不猜测、不回退。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::cloning;
use crate::mc::model::*;
use crate::paths;

const SERVERS_SCHEMA: u32 = 1;
const MAX_SERVERS: usize = 256;
const MAX_SERVERS_FILE_BYTES: usize = 256 * 1024;
const MAX_SERVER_NAME_CHARS: usize = 64;
const MAX_SERVER_NAME_BYTES: usize = 256;
const MAX_ADDRESS_BYTES: usize = 300;

const STATUS_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_STATUS_PACKET_BYTES: usize = 64 * 1024;
const MAX_STATUS_JSON_BYTES: usize = 48 * 1024;
const MAX_MOTD_RAW_CHARS: usize = 4096;
const MAX_MOTD_CHARS: usize = 120;
const MAX_VERSION_NAME_CHARS: usize = 64;
const MAX_STATUS_ENDPOINTS: usize = 16;
const MAX_RESOLVER_SLOTS: usize = 4;
const PROTOCOL_VERSION: i32 = 0;

const MAX_VERSION_JSON_BYTES: u64 = 16 * 1024 * 1024;
const MAX_VERSION_DEPTH: usize = 128;

/// 已知支持旧版 `--server/--port` 直接连接的稳定正式版（1.6.1 引入该参数，1.20 改用 Quick Play）。
const LEGACY_RELEASES: &[&str] = &[
    "1.6.1", "1.6.2", "1.6.4", "1.7.2", "1.7.4", "1.7.5", "1.7.6", "1.7.7", "1.7.8",
    "1.7.9", "1.7.10", "1.8", "1.8.1", "1.8.2", "1.8.3", "1.8.4", "1.8.5", "1.8.6",
    "1.8.7", "1.8.8", "1.8.9", "1.9", "1.9.1", "1.9.2", "1.9.3", "1.9.4", "1.10",
    "1.10.1", "1.10.2", "1.11", "1.11.1", "1.11.2", "1.12", "1.12.1", "1.12.2", "1.13",
    "1.13.1", "1.13.2", "1.14", "1.14.1", "1.14.2", "1.14.3", "1.14.4", "1.15",
    "1.15.1", "1.15.2", "1.16", "1.16.1", "1.16.2", "1.16.3", "1.16.4", "1.16.5",
    "1.17", "1.17.1", "1.18", "1.18.1", "1.18.2", "1.19", "1.19.1", "1.19.2",
    "1.19.3", "1.19.4",
];

/// 已知支持 `--quickPlayMultiplayer` 的稳定正式版（仍需本地版本元数据实际包含该参数与占位符）。
const QUICKPLAY_RELEASES: &[&str] = &[
    "1.20", "1.20.1", "1.20.2", "1.20.3", "1.20.4", "1.20.5", "1.20.6", "1.21",
    "1.21.1", "1.21.2", "1.21.3", "1.21.4", "1.21.5", "1.21.6", "1.21.7", "1.21.8",
    "1.21.9", "1.21.10", "1.21.11", "26.1", "26.2", "26.3",
];

// ---------------------------------------------------------------------------
// 地址解析
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Host {
    Dns(String),
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

impl Host {
    fn text(&self) -> String {
        match self {
            Host::Dns(name) => name.clone(),
            Host::V4(ip) => ip.to_string(),
            Host::V6(ip) => ip.to_string(),
        }
    }
}

/// 只能由 `parse_address` 在校验后构造。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerAddress {
    host: Host,
    port: u16,
}

impl ServerAddress {
    /// 规范化地址：`host:port`（IPv6 始终带方括号，端口始终显式写出）。
    pub(crate) fn canonical(&self) -> String {
        match &self.host {
            Host::V6(ip) => format!("[{}]:{}", ip, self.port),
            _ => format!("{}:{}", self.host.text(), self.port),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn display(&self) -> String {
        self.canonical()
    }

    /// 用于旧版 `--server` 与握手包的主机文本（IPv6 不带方括号）。
    pub(crate) fn host(&self) -> String {
        self.host.text()
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

pub(crate) fn parse_address(raw: &str) -> Result<ServerAddress, String> {
    if raw.is_empty() {
        return Err("服务器地址不能为空".into());
    }
    if raw.len() > MAX_ADDRESS_BYTES {
        return Err("服务器地址过长".into());
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("服务器地址不能包含空白或控制字符".into());
    }
    if raw.contains("://") {
        return Err("服务器地址不支持 URI 或协议前缀".into());
    }
    if raw.chars().any(|c| {
        matches!(
            c,
            '/' | '\\' | '?' | '#' | '@' | ';' | '&' | '|' | '$' | '`' | '"' | '\'' | '<'
                | '>' | '%' | '*' | '=' | ','
        )
    }) {
        return Err("服务器地址包含不允许的字符".into());
    }
    if raw.starts_with('[') {
        let end = raw
            .find(']')
            .ok_or_else(|| "IPv6 地址缺少右方括号".to_string())?;
        let inside = &raw[1..end];
        let after = &raw[end + 1..];
        if inside.is_empty() || inside.contains('[') || inside.contains(']') {
            return Err("IPv6 地址格式无效".into());
        }
        let ip: Ipv6Addr = inside
            .parse()
            .map_err(|_| "IPv6 地址格式无效".to_string())?;
        let port = if after.is_empty() {
            25565
        } else {
            let port_text = after
                .strip_prefix(':')
                .ok_or_else(|| "服务器端口格式无效".to_string())?;
            parse_port(port_text)?
        };
        return Ok(ServerAddress {
            host: Host::V6(ip),
            port,
        });
    }
    if raw.contains('[') || raw.contains(']') {
        return Err("服务器地址方括号格式无效".into());
    }
    let colons = raw.matches(':').count();
    if colons > 1 {
        return Err("IPv6 地址必须使用方括号".into());
    }
    let (host_text, port) = if colons == 1 {
        let (host, port_text) = raw.split_once(':').expect("已确认存在冒号");
        if host.is_empty() {
            return Err("服务器地址缺少主机名".into());
        }
        if port_text.is_empty() {
            return Err("服务器端口不能为空".into());
        }
        (host, parse_port(port_text)?)
    } else {
        (raw, 25565)
    };
    let host = parse_host(host_text)?;
    Ok(ServerAddress { host, port })
}

fn parse_port(text: &str) -> Result<u16, String> {
    if text.is_empty()
        || text.len() > 5
        || !text.bytes().all(|b| b.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return Err("端口格式无效（应为 1-65535 的十进制整数）".into());
    }
    let port: u32 = text
        .parse()
        .map_err(|_| "端口格式无效（应为 1-65535 的十进制整数）".to_string())?;
    if !(1..=65535).contains(&port) {
        return Err("端口超出范围（1-65535）".into());
    }
    Ok(port as u16)
}

fn parse_host(host: &str) -> Result<Host, String> {
    if host.is_empty() || host.len() > 253 {
        return Err("主机名长度无效".into());
    }
    if !host.is_ascii() {
        return Err("主机名只支持 ASCII 字符".into());
    }
    let lower = host.to_ascii_lowercase();
    if lower.chars().all(|c| c.is_ascii_digit() || c == '.') {
        let ip: Ipv4Addr = lower
            .parse()
            .map_err(|_| "IPv4 地址格式无效".to_string())?;
        return Ok(Host::V4(ip));
    }
    if lower.ends_with('.') {
        return Err("主机名不能以点结尾".into());
    }
    for label in lower.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err("主机名格式无效".into());
        }
    }
    Ok(Host::Dns(lower))
}

// ---------------------------------------------------------------------------
// 本地收藏存储
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    pub id: String,
    pub name: String,
    pub address: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServersFile {
    schema: u32,
    servers: Vec<ServerEntry>,
}

static SERVERS_LOCK: Mutex<()> = Mutex::new(());

fn lock_servers() -> MutexGuard<'static, ()> {
    SERVERS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn servers_path() -> PathBuf {
    paths::root().join("servers.json")
}

fn dir_err_msg(err: cloning::DirErr) -> String {
    match err {
        cloning::DirErr::Link(m) | cloning::DirErr::Gone(m) | cloning::DirErr::Other(m) => m,
    }
}

fn fs_err_msg(err: cloning::FsErr) -> String {
    match err {
        cloning::FsErr::Link(m) | cloning::FsErr::Missing(m) | cloning::FsErr::Other(m) => m,
        cloning::FsErr::Cancelled => "读取服务器列表已取消".into(),
    }
}

fn valid_entry_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !(b.is_ascii_digit() || (b'a'..=b'f').contains(b)) {
            return false;
        }
    }
    bytes[14] == b'4' && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
}

fn normalize_entry_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("服务器显示名称不能为空".into());
    }
    if name.chars().count() > MAX_SERVER_NAME_CHARS || name.len() > MAX_SERVER_NAME_BYTES {
        return Err(format!("服务器显示名称最长 {MAX_SERVER_NAME_CHARS} 个字符"));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("服务器显示名称不能包含控制字符".into());
    }
    Ok(name.to_string())
}

fn validate_entry_stored(entry: &ServerEntry) -> Result<(), String> {
    if !valid_entry_id(&entry.id) {
        return Err("服务器列表包含无效 ID".into());
    }
    let name = normalize_entry_name(&entry.name)?;
    if name != entry.name {
        return Err("服务器列表包含非规范显示名称".into());
    }
    let address = parse_address(&entry.address)?;
    if address.canonical() != entry.address {
        return Err("服务器列表包含非规范服务器地址".into());
    }
    Ok(())
}

fn normalize_abs_lexical(path: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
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

/// 仅当词法规范化（去除 `.` / `..`）与系统解析结果一致时才接受，避免经由链接改变 `..` 含义。
fn verify_normalized_equiv(raw: &Path, normalized: &Path, what: &str) -> Result<(), String> {
    if raw == normalized {
        return Ok(());
    }
    let raw_canon =
        std::fs::canonicalize(raw).map_err(|e| format!("无法解析{what}：{e}"))?;
    let normalized_canon =
        std::fs::canonicalize(normalized).map_err(|e| format!("无法解析{what}：{e}"))?;
    if raw_canon != normalized_canon {
        return Err(format!("{what}路径包含链接或联接点，已拒绝"));
    }
    Ok(())
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DestSnap {
    Missing,
    Present {
        id: (u64, u64),
        len: u64,
        sha: [u8; 32],
    },
}

/// 持有启动器目录及其祖先的普通目录只读句柄（不含删除共享），
/// 覆盖整个读-改-写周期；同时记录父目录身份与规范路径用于复核。
struct PlainParentPin {
    _ancestors: Vec<File>,
    handle: File,
    id: (u64, u64),
    canonical: PathBuf,
    path: PathBuf,
}

impl PlainParentPin {
    fn open(file: &Path) -> Result<Self, cloning::DirErr> {
        let parent = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| cloning::DirErr::Other("服务器列表路径无效：缺少所在目录".into()))?;
        let raw_abs = if parent.is_absolute() {
            parent.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(parent))
                .map_err(|e| cloning::DirErr::Other(format!("无法解析服务器列表目录：{e}")))?
        };
        let abs = normalize_abs_lexical(&raw_abs).map_err(cloning::DirErr::Other)?;
        let (handle, id, canonical) =
            cloning::open_plain_dir_locked(&abs, "服务器列表目录")?;
        verify_normalized_equiv(&raw_abs, &abs, "服务器列表目录")
            .map_err(cloning::DirErr::Other)?;
        let ancestors = super::health::local_dir_pins(&abs).ok_or_else(|| {
            cloning::DirErr::Other(format!("服务器列表目录路径不安全：{}", abs.display()))
        })?;
        Ok(Self {
            _ancestors: ancestors,
            handle,
            id,
            canonical,
            path: abs,
        })
    }

    fn verify(&self) -> Result<(), String> {
        let held = cloning::directory_id(&self.handle)
            .map_err(|e| format!("无法确认服务器列表目录身份：{e}"))?;
        if held != self.id {
            return Err("服务器列表目录句柄身份已变化，已拒绝操作".into());
        }
        let (_handle, id, canonical) =
            cloning::open_plain_dir_locked(&self.path, "服务器列表目录")
                .map_err(|e| format!("服务器列表目录不可用：{}", dir_err_msg(e)))?;
        if id != self.id || canonical != self.canonical {
            return Err("服务器列表目录已被替换，已拒绝操作".into());
        }
        Ok(())
    }

    fn child_path(&self, file: &Path) -> Result<PathBuf, String> {
        let name = file
            .file_name()
            .ok_or_else(|| "服务器列表路径无效".to_string())?;
        Ok(self.path.join(name))
    }
}

fn verify_file_handle(file: &File, what: &str) -> Result<(u64, u64), String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("读取{what}信息失败：{e}"))?;
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(format!("{what}是符号链接或联接点，已拒绝"));
    }
    if !meta.file_type().is_file() {
        return Err(format!("{what}路径不是普通文件，已拒绝"));
    }
    let (id, links) =
        cloning::file_identity_links(file).map_err(|e| format!("读取{what}身份失败：{e}"))?;
    if links != 1 {
        return Err(format!("{what}存在硬链接（链接数 {links}），已拒绝"));
    }
    Ok((id.volume, id.index))
}

fn read_file_bounded(file: &mut File, what: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut limited = Read::by_ref(&mut file).take((MAX_SERVERS_FILE_BYTES + 1) as u64);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取{what}失败：{e}"))?;
    }
    if buf.len() > MAX_SERVERS_FILE_BYTES {
        return Err(format!("{what}过大"));
    }
    Ok(buf)
}

fn snapshot_plain_file_at(
    pin: &PlainParentPin,
    target: &Path,
    what: &str,
) -> Result<Option<(Vec<u8>, DestSnap)>, String> {
    pin.verify()?;
    let (mut file, len) = match cloning::open_plain_file(target, what) {
        Ok(v) => v,
        Err(cloning::FsErr::Missing(_)) => {
            pin.verify()?;
            return Ok(None);
        }
        Err(err) => return Err(fs_err_msg(err)),
    };
    let id = verify_file_handle(&file, what)?;
    if len > MAX_SERVERS_FILE_BYTES as u64 {
        return Err(format!("{what}过大：{len} 字节"));
    }
    let buf = read_file_bounded(&mut file, what)?;
    let id_after = verify_file_handle(&file, what)?;
    if id_after != id {
        return Err(format!("{what}在读取期间身份发生变化，已拒绝"));
    }
    let meta = file
        .metadata()
        .map_err(|e| format!("读取{what}信息失败：{e}"))?;
    if meta.len() != buf.len() as u64 {
        return Err(format!("{what}在读取期间发生变化，已拒绝"));
    }
    drop(file);
    let (reopened, _) = match cloning::open_plain_file(target, what) {
        Ok(v) => v,
        Err(cloning::FsErr::Missing(_)) => {
            return Err(format!("{what}在读取期间被移除，已拒绝"));
        }
        Err(err) => return Err(fs_err_msg(err)),
    };
    let path_id = verify_file_handle(&reopened, what)?;
    drop(reopened);
    if path_id != id {
        return Err(format!("{what}在读取期间被替换，已拒绝"));
    }
    pin.verify()?;
    let len = buf.len() as u64;
    let sha = sha256_bytes(&buf);
    Ok(Some((
        buf,
        DestSnap::Present {
            id,
            len,
            sha,
        },
    )))
}

fn capture_dest_snapshot(pin: &PlainParentPin, target: &Path) -> Result<DestSnap, String> {
    match snapshot_plain_file_at(pin, target, "服务器列表")? {
        Some((_, snap)) => Ok(snap),
        None => Ok(DestSnap::Missing),
    }
}

fn parse_servers_bytes(buf: &[u8]) -> Result<Vec<ServerEntry>, String> {
    let parsed: ServersFile =
        serde_json::from_slice(buf).map_err(|e| format!("服务器列表损坏：{e}"))?;
    if parsed.schema != SERVERS_SCHEMA {
        return Err(format!("不支持的服务器列表 schema：{}", parsed.schema));
    }
    if parsed.servers.len() > MAX_SERVERS {
        return Err("服务器列表条目过多".into());
    }
    let mut ids = HashSet::new();
    for entry in &parsed.servers {
        validate_entry_stored(entry)?;
        if !ids.insert(entry.id.as_str()) {
            return Err("服务器列表包含重复 ID".into());
        }
    }
    Ok(parsed.servers)
}

struct LoadedServers {
    servers: Vec<ServerEntry>,
    snap: DestSnap,
}

fn read_servers_pinned(pin: &PlainParentPin, path: &Path) -> Result<LoadedServers, String> {
    let target = pin.child_path(path)?;
    match snapshot_plain_file_at(pin, &target, "服务器列表")? {
        Some((buf, snap)) => Ok(LoadedServers {
            servers: parse_servers_bytes(&buf)?,
            snap,
        }),
        None => Ok(LoadedServers {
            servers: Vec::new(),
            snap: DestSnap::Missing,
        }),
    }
}

fn read_servers_at(path: &Path) -> Result<Vec<ServerEntry>, String> {
    let pin = match PlainParentPin::open(path) {
        Ok(pin) => pin,
        Err(cloning::DirErr::Gone(_)) => return Ok(Vec::new()),
        Err(err) => return Err(dir_err_msg(err)),
    };
    read_servers_pinned(&pin, path).map(|loaded| loaded.servers)
}

fn default_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

fn create_owned_temp(tmp: &Path) -> Result<(File, (u64, u64)), String> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const ACCESS_DELETE: u32 = 0x0001_0000;
        options.access_mode(GENERIC_READ | GENERIC_WRITE | ACCESS_DELETE);
        options.share_mode(FILE_SHARE_READ);
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(tmp)
        .map_err(|e| format!("创建服务器列表临时文件失败：{e}"))?;
    let (file_id, links) = match cloning::file_identity_links(&file) {
        Ok(v) => v,
        Err(e) => {
            drop(file);
            return Err(format!("读取服务器列表临时文件身份失败：{e}"));
        }
    };
    let id = (file_id.volume, file_id.index);
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            drop(file);
            cleanup_owned_temp(tmp, id);
            return Err(format!("读取服务器列表临时文件信息失败：{e}"));
        }
    };
    if cloning::is_reparse(&meta)
        || meta.file_type().is_symlink()
        || !meta.file_type().is_file()
        || links != 1
    {
        drop(file);
        cleanup_owned_temp(tmp, id);
        return Err("服务器列表临时文件不是普通单链接文件，已拒绝".into());
    }
    Ok((file, id))
}

fn cleanup_owned_temp(tmp: &Path, expected_id: (u64, u64)) {
    let Ok((file, _)) = cloning::open_plain_file(tmp, "服务器列表临时文件") else {
        return;
    };
    let Ok(id) = verify_file_handle(&file, "服务器列表临时文件") else {
        return;
    };
    if id != expected_id {
        return;
    }
    drop(file);
    let _ = fs::remove_file(tmp);
}

fn check_owned_temp_file(
    tmp: &Path,
    expected_id: (u64, u64),
    expected_len: u64,
    expected_sha: [u8; 32],
) -> Result<(), String> {
    let (mut file, len) =
        cloning::open_plain_file(tmp, "服务器列表临时文件").map_err(fs_err_msg)?;
    let id = verify_file_handle(&file, "服务器列表临时文件")?;
    if id != expected_id {
        return Err("服务器列表临时文件已被替换，已拒绝发布".into());
    }
    if len != expected_len {
        return Err("服务器列表临时文件大小不一致，已拒绝发布".into());
    }
    let buf = read_file_bounded(&mut file, "服务器列表临时文件")?;
    let id_after = verify_file_handle(&file, "服务器列表临时文件")?;
    if id_after != expected_id
        || buf.len() as u64 != expected_len
        || sha256_bytes(&buf) != expected_sha
    {
        return Err("服务器列表临时文件内容或身份已变化，已拒绝发布".into());
    }
    Ok(())
}

#[cfg(windows)]
fn publish_owned_temp_no_replace(
    file: &File,
    _tmp: &Path,
    target: &Path,
) -> std::io::Result<()> {
    super::health::rename_handle_noreplace(file, target)
}

#[cfg(not(windows))]
fn publish_owned_temp_no_replace(
    _file: &File,
    tmp: &Path,
    target: &Path,
) -> std::io::Result<()> {
    // 同目录硬链接创建目标，目标已存在时由系统原子拒绝；随后移除自有临时硬链接。
    fs::hard_link(tmp, target)?;
    fs::remove_file(tmp)
}

fn write_servers_pinned(
    pin: &PlainParentPin,
    path: &Path,
    servers: &[ServerEntry],
    expected: &DestSnap,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    if servers.len() > MAX_SERVERS {
        return Err("服务器列表条目已达上限".into());
    }
    let target = pin.child_path(path)?;
    pin.verify()?;
    let current = capture_dest_snapshot(pin, &target)?;
    if &current != expected {
        return Err("服务器列表在读取后被替换或修改，已拒绝覆盖".into());
    }
    let body = ServersFile {
        schema: SERVERS_SCHEMA,
        servers: servers.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&body)
        .map_err(|e| format!("序列化服务器列表失败：{e}"))?;
    if bytes.len() > MAX_SERVERS_FILE_BYTES {
        return Err("服务器列表过大".into());
    }
    let bytes_sha = sha256_bytes(&bytes);
    let file_name = target
        .file_name()
        .ok_or_else(|| "服务器列表路径无效".to_string())?;
    let mut tmp_name = OsString::from(file_name);
    tmp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let tmp = pin.path.join(tmp_name);
    let (mut file, temp_id) = create_owned_temp(&tmp)?;
    if let Err(msg) = pin.verify() {
        drop(file);
        cleanup_owned_temp(&tmp, temp_id);
        return Err(msg);
    }
    let write_result = (|| -> Result<(), String> {
        file.write_all(&bytes)
            .map_err(|e| format!("写入服务器列表临时文件失败：{e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步服务器列表临时文件失败：{e}"))?;
        verify_file_handle(&file, "服务器列表临时文件")?;
        let meta = file
            .metadata()
            .map_err(|e| format!("读取服务器列表临时文件信息失败：{e}"))?;
        if meta.len() != bytes.len() as u64 {
            return Err("服务器列表临时文件大小不一致".into());
        }
        Ok(())
    })();
    if let Err(msg) = write_result {
        drop(file);
        cleanup_owned_temp(&tmp, temp_id);
        return Err(msg);
    }
    if let Err(msg) = pin.verify() {
        drop(file);
        cleanup_owned_temp(&tmp, temp_id);
        return Err(msg);
    }
    if let Err(msg) = check_owned_temp_file(&tmp, temp_id, bytes.len() as u64, bytes_sha) {
        drop(file);
        cleanup_owned_temp(&tmp, temp_id);
        return Err(msg);
    }
    let dest_check = capture_dest_snapshot(pin, &target).and_then(|current| {
        if &current != expected {
            Err("服务器列表在写入期间被替换或修改，已拒绝覆盖".to_string())
        } else {
            Ok(())
        }
    });
    if let Err(msg) = dest_check {
        drop(file);
        cleanup_owned_temp(&tmp, temp_id);
        return Err(msg);
    }
    match expected {
        DestSnap::Missing => {
            let result = publish_owned_temp_no_replace(&file, &tmp, &target);
            drop(file);
            if let Err(e) = result {
                cleanup_owned_temp(&tmp, temp_id);
                return Err(format!("写入服务器列表失败：{e}"));
            }
        }
        DestSnap::Present { .. } => {
            drop(file);
            if let Err(msg) =
                check_owned_temp_file(&tmp, temp_id, bytes.len() as u64, bytes_sha)
            {
                cleanup_owned_temp(&tmp, temp_id);
                return Err(msg);
            }
            if let Err(msg) = pin.verify() {
                cleanup_owned_temp(&tmp, temp_id);
                return Err(msg);
            }
            let dest_check = capture_dest_snapshot(pin, &target).and_then(|current| {
                if &current != expected {
                    Err("服务器列表在写入期间被替换或修改，已拒绝覆盖".to_string())
                } else {
                    Ok(())
                }
            });
            if let Err(msg) = dest_check {
                cleanup_owned_temp(&tmp, temp_id);
                return Err(msg);
            }
            if let Err(e) = rename(&tmp, &target) {
                cleanup_owned_temp(&tmp, temp_id);
                return Err(format!("写入服务器列表失败：{e}"));
            }
        }
    }
    pin.verify()?;
    let want = DestSnap::Present {
        id: temp_id,
        len: bytes.len() as u64,
        sha: bytes_sha,
    };
    match snapshot_plain_file_at(pin, &target, "服务器列表") {
        Ok(Some((_, snap))) if snap == want => Ok(()),
        Ok(_) => {
            cleanup_owned_temp(&tmp, temp_id);
            Err("写入服务器列表后复核失败：目标文件身份或内容不一致".into())
        }
        Err(e) => {
            cleanup_owned_temp(&tmp, temp_id);
            Err(e)
        }
    }
}

#[allow(dead_code)] // 测试与内部校验入口
fn write_servers_at(
    path: &Path,
    servers: &[ServerEntry],
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let pin = PlainParentPin::open(path).map_err(dir_err_msg)?;
    let target = pin.child_path(path)?;
    let expected = capture_dest_snapshot(&pin, &target)?;
    write_servers_pinned(&pin, path, servers, &expected, rename)
}

fn list_at(path: &Path) -> Result<Vec<ServerEntry>, String> {
    let _guard = lock_servers();
    read_servers_at(path)
}

fn save_at_inner(
    path: &Path,
    name: &str,
    address: &str,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    between_read_and_write: &mut dyn FnMut(&Path),
) -> Result<ServerEntry, String> {
    let name = normalize_entry_name(name)?;
    let address = parse_address(address)?;
    let _guard = lock_servers();
    let pin = PlainParentPin::open(path).map_err(dir_err_msg)?;
    let loaded = read_servers_pinned(&pin, path)?;
    let mut servers = loaded.servers;
    if servers.len() >= MAX_SERVERS {
        return Err("服务器列表条目已达上限".into());
    }
    let mut id = String::new();
    for _ in 0..8 {
        let candidate = uuid::Uuid::new_v4().to_string();
        if !servers.iter().any(|entry| entry.id == candidate) {
            id = candidate;
            break;
        }
    }
    if id.is_empty() {
        return Err("无法生成服务器条目 ID".into());
    }
    let entry = ServerEntry {
        id,
        name,
        address: address.canonical(),
    };
    servers.push(entry.clone());
    between_read_and_write(path);
    write_servers_pinned(&pin, path, &servers, &loaded.snap, rename)?;
    Ok(entry)
}

fn save_at(
    path: &Path,
    name: &str,
    address: &str,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<ServerEntry, String> {
    let mut noop = |_: &Path| {};
    save_at_inner(path, name, address, rename, &mut noop)
}

fn remove_at(
    path: &Path,
    id: &str,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    if !valid_entry_id(id) {
        return Err("服务器条目 ID 无效".into());
    }
    let _guard = lock_servers();
    let pin = PlainParentPin::open(path).map_err(dir_err_msg)?;
    let loaded = read_servers_pinned(&pin, path)?;
    let mut servers = loaded.servers;
    let Some(pos) = servers.iter().position(|entry| entry.id == id) else {
        return Err("找不到该服务器".into());
    };
    servers.remove(pos);
    write_servers_pinned(&pin, path, &servers, &loaded.snap, rename)
}

/// 读取本地服务器收藏（按保存顺序）。
#[allow(dead_code)] // 冻结接口，由 UI 服务器弹窗接入
pub(crate) fn list() -> Result<Vec<ServerEntry>, String> {
    list_at(&servers_path())
}

/// 校验并保存一个服务器条目，地址规范化后写入；不覆盖损坏或未知 schema 的旧文件。
#[allow(dead_code)] // 冻结接口，由 UI 服务器弹窗接入
pub(crate) fn save(name: &str, address: &str) -> Result<ServerEntry, String> {
    let mut rename = default_rename;
    save_at(&servers_path(), name, address, &mut rename)
}

/// 按 ID 移除服务器条目。
#[allow(dead_code)] // 冻结接口，由 UI 服务器弹窗接入
pub(crate) fn remove(id: &str) -> Result<(), String> {
    let mut rename = default_rename;
    remove_at(&servers_path(), id, &mut rename)
}

// ---------------------------------------------------------------------------
// Java TCP 状态查询（Server List Ping）
// ---------------------------------------------------------------------------

struct DeadlineIo<'a> {
    stream: &'a mut TcpStream,
    deadline: Instant,
}

impl DeadlineIo<'_> {
    fn remaining(&self) -> Result<Duration, String> {
        let now = Instant::now();
        if now >= self.deadline {
            return Err("服务器状态查询超时".into());
        }
        Ok(self
            .deadline
            .duration_since(now)
            .max(Duration::from_millis(1)))
    }

    fn read_byte(&mut self) -> Result<u8, String> {
        let mut buf = [0u8; 1];
        loop {
            let rem = self.remaining()?;
            self.stream
                .set_read_timeout(Some(rem))
                .map_err(|e| format!("设置读取超时失败：{e}"))?;
            match self.stream.read(&mut buf) {
                Ok(0) => return Err("服务器提前关闭连接".into()),
                Ok(_) => return Ok(buf[0]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err("读取服务器状态超时".into())
                }
                Err(e) => return Err(format!("读取服务器状态失败：{e}")),
            }
        }
    }

    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), String> {
        while !buf.is_empty() {
            let rem = self.remaining()?;
            self.stream
                .set_read_timeout(Some(rem))
                .map_err(|e| format!("设置读取超时失败：{e}"))?;
            match self.stream.read(buf) {
                Ok(0) => return Err("服务器提前关闭连接".into()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err("读取服务器状态超时".into())
                }
                Err(e) => return Err(format!("读取服务器状态失败：{e}")),
            }
        }
        Ok(())
    }

    fn write_all(&mut self, mut data: &[u8]) -> Result<(), String> {
        while !data.is_empty() {
            let rem = self.remaining()?;
            self.stream
                .set_write_timeout(Some(rem))
                .map_err(|e| format!("设置写入超时失败：{e}"))?;
            match self.stream.write(data) {
                Ok(0) => return Err("发送服务器状态请求失败：未写入数据".into()),
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err("发送服务器状态请求超时".into())
                }
                Err(e) => return Err(format!("发送服务器状态请求失败：{e}")),
            }
        }
        Ok(())
    }
}

fn encode_varint(value: i32, out: &mut Vec<u8>) {
    let mut v = value as u32;
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn read_varint_io(io: &mut DeadlineIo<'_>) -> Result<i32, String> {
    let mut result: u32 = 0;
    for i in 0..5 {
        let byte = io.read_byte()?;
        let payload = u32::from(byte & 0x7F);
        if i == 4 && payload > 0x0F {
            return Err("VarInt 溢出".into());
        }
        result |= payload << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(result as i32);
        }
    }
    Err("VarInt 过长".into())
}

fn read_varint_slice(data: &[u8], pos: &mut usize) -> Result<i32, String> {
    let mut result: u32 = 0;
    for i in 0..5 {
        let Some(&byte) = data.get(*pos) else {
            return Err("状态响应 VarInt 不完整".into());
        };
        *pos += 1;
        let payload = u32::from(byte & 0x7F);
        if i == 4 && payload > 0x0F {
            return Err("状态响应 VarInt 溢出".into());
        }
        result |= payload << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(result as i32);
        }
    }
    Err("状态响应 VarInt 过长".into())
}

type ResolverFn = dyn Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + Sync;

struct ResolverSlotRelease(Arc<AtomicUsize>);

impl Drop for ResolverSlotRelease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 有界的后台 DNS 解析器：最多占用 `MAX_RESOLVER_SLOTS` 个后台槽；
/// 调用方按统一 deadline 等待，超时返回后阻塞中的系统解析仍占用槽位直至完成，
/// 后续查询在槽位满时直接拒绝，不会无限累积阻塞线程。
struct EndpointResolver {
    resolve_fn: Arc<ResolverFn>,
    in_flight: Arc<AtomicUsize>,
}

impl EndpointResolver {
    fn new<F>(resolve: F) -> Self
    where
        F: Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
    {
        let resolve_fn: Arc<ResolverFn> = Arc::new(resolve);
        Self {
            resolve_fn,
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn query(&self, name: &str, port: u16, deadline: Instant) -> Result<Vec<SocketAddr>, String> {
        if Instant::now() >= deadline {
            return Err("服务器状态查询超时".into());
        }
        loop {
            let current = self.in_flight.load(Ordering::Acquire);
            if current >= MAX_RESOLVER_SLOTS {
                return Err("服务器地址解析繁忙，请稍后重试".into());
            }
            if self
                .in_flight
                .compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                break;
            }
        }
        let (tx, rx) = mpsc::channel();
        let resolve_fn = Arc::clone(&self.resolve_fn);
        let slots = Arc::clone(&self.in_flight);
        let host = name.to_string();
        let spawned = std::thread::Builder::new()
            .name("glaze-dns-resolve".into())
            .spawn(move || {
                let _slot = ResolverSlotRelease(slots);
                let result = (resolve_fn.as_ref())(&host, port);
                let _ = tx.send(result);
            });
        if spawned.is_err() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err("无法启动服务器地址解析线程".into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("服务器状态查询超时".into());
        }
        let remaining = deadline
            .duration_since(now)
            .max(Duration::from_millis(1));
        match rx.recv_timeout(remaining) {
            Ok(Ok(endpoints)) => normalize_endpoints(endpoints),
            Ok(Err(e)) => Err(format!("解析服务器地址失败：{e}")),
            Err(mpsc::RecvTimeoutError::Timeout) => Err("服务器状态查询超时".into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("解析服务器地址失败：解析线程异常中止".into())
            }
        }
    }
}

fn normalize_endpoints(endpoints: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, String> {
    let mut out = Vec::new();
    for endpoint in endpoints {
        if !out.contains(&endpoint) {
            out.push(endpoint);
        }
        if out.len() >= MAX_STATUS_ENDPOINTS {
            break;
        }
    }
    if out.is_empty() {
        return Err("服务器地址没有可用端点".into());
    }
    Ok(out)
}

fn resolve_host_os(name: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    let mut out = Vec::new();
    for endpoint in (name, port).to_socket_addrs()? {
        if !out.contains(&endpoint) {
            out.push(endpoint);
        }
        if out.len() >= MAX_STATUS_ENDPOINTS {
            break;
        }
    }
    Ok(out)
}

static DNS_RESOLVER: OnceLock<EndpointResolver> = OnceLock::new();

fn dns_resolver() -> &'static EndpointResolver {
    DNS_RESOLVER.get_or_init(|| EndpointResolver::new(resolve_host_os))
}

fn resolve_endpoints_with(
    address: &ServerAddress,
    deadline: Instant,
    resolver: &EndpointResolver,
) -> Result<Vec<SocketAddr>, String> {
    if Instant::now() >= deadline {
        return Err("服务器状态查询超时".into());
    }
    match &address.host {
        Host::V4(ip) => Ok(vec![SocketAddr::new(IpAddr::V4(*ip), address.port)]),
        Host::V6(ip) => Ok(vec![SocketAddr::new(IpAddr::V6(*ip), address.port)]),
        Host::Dns(name) => resolver.query(name, address.port, deadline),
    }
}

fn build_handshake_packet(address: &ServerAddress) -> Result<Vec<u8>, String> {
    let host = address.host();
    let host_bytes = host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err("握手主机名长度无效".into());
    }
    let mut payload = Vec::new();
    encode_varint(0, &mut payload);
    encode_varint(PROTOCOL_VERSION, &mut payload);
    encode_varint(host_bytes.len() as i32, &mut payload);
    payload.extend_from_slice(host_bytes);
    payload.extend_from_slice(&address.port.to_be_bytes());
    encode_varint(1, &mut payload);
    if payload.len() > MAX_STATUS_PACKET_BYTES {
        return Err("握手包过大".into());
    }
    let mut packet = Vec::with_capacity(payload.len() + 5);
    encode_varint(payload.len() as i32, &mut packet);
    packet.extend_from_slice(&payload);
    // Status Request：长度 1，包 ID 0
    packet.push(1);
    packet.push(0);
    Ok(packet)
}

fn push_component_text(value: &serde_json::Value, depth: usize, out: &mut String) -> Result<(), String> {
    if depth > 8 {
        return Err("MOTD 结构过深".into());
    }
    match value {
        serde_json::Value::String(text) => push_raw_text(out, text),
        serde_json::Value::Array(items) => {
            for item in items {
                push_component_text(item, depth + 1, out)?;
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(text) = map.get("text") {
                match text {
                    serde_json::Value::String(text) => push_raw_text(out, text),
                    _ => return Err("MOTD text 字段类型无效".into()),
                }
            }
            if let Some(extra) = map.get("extra") {
                match extra {
                    serde_json::Value::Array(items) => {
                        for item in items {
                            push_component_text(item, depth + 1, out)?;
                        }
                    }
                    _ => return Err("MOTD extra 字段类型无效".into()),
                }
            }
        }
        serde_json::Value::Null => {}
        _ => return Err("MOTD 字段类型无效".into()),
    }
    Ok(())
}

fn push_raw_text(out: &mut String, text: &str) {
    let already = out.chars().count();
    if already >= MAX_MOTD_RAW_CHARS {
        return;
    }
    let remaining = MAX_MOTD_RAW_CHARS - already;
    out.extend(text.chars().take(remaining));
}

fn sanitize_bounded(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    let mut last_space = true;
    let mut truncated = false;
    let mut count = 0usize;
    while let Some(c) = chars.next() {
        if c == '§' {
            let _ = chars.next();
            continue;
        }
        if c.is_control() || c.is_whitespace() {
            if !out.is_empty() && !last_space {
                if count >= max_chars {
                    truncated = true;
                    break;
                }
                out.push(' ');
                count += 1;
                last_space = true;
            }
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(c);
        count += 1;
        last_space = false;
    }
    let trimmed = out.trim_end().to_string();
    if truncated && !trimmed.is_empty() {
        format!("{trimmed}…")
    } else {
        trimmed
    }
}

fn parse_status_json(bytes: &[u8]) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("状态响应 JSON 无效：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "状态响应不是 JSON 对象".to_string())?;
    let mut raw_motd = String::new();
    if let Some(desc) = obj.get("description") {
        match desc {
            serde_json::Value::String(text) => push_raw_text(&mut raw_motd, text),
            serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
                push_component_text(desc, 0, &mut raw_motd)?
            }
            serde_json::Value::Null => {}
            _ => return Err("状态响应 description 字段类型无效".into()),
        }
    }
    let motd = sanitize_bounded(&raw_motd, MAX_MOTD_CHARS);
    let players = match obj.get("players") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(p)) => {
            let online = p
                .get("online")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| "状态响应 players.online 字段无效".to_string())?;
            let max = p
                .get("max")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| "状态响应 players.max 字段无效".to_string())?;
            Some((online, max))
        }
        Some(_) => return Err("状态响应 players 字段类型无效".into()),
    };
    let version = match obj.get("version") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(v)) => match v.get("name") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(name)) => {
                let clean = sanitize_bounded(name, MAX_VERSION_NAME_CHARS);
                if clean.is_empty() {
                    None
                } else {
                    Some(clean)
                }
            }
            Some(_) => return Err("状态响应 version.name 字段类型无效".into()),
        },
        Some(_) => return Err("状态响应 version 字段类型无效".into()),
    };
    let mut parts = vec!["在线".to_string()];
    if let Some((online, max)) = players {
        parts.push(format!("玩家 {online}/{max}"));
    }
    if let Some(version) = version {
        parts.push(format!("版本 {version}"));
    }
    if !motd.is_empty() {
        parts.push(format!("MOTD：{motd}"));
    }
    Ok(parts.join(" · "))
}

fn status_with_timeout(address: &ServerAddress, timeout: Duration) -> Result<String, String> {
    status_with_timeout_with_resolver(address, timeout, dns_resolver())
}

fn status_with_timeout_with_resolver(
    address: &ServerAddress,
    timeout: Duration,
    resolver: &EndpointResolver,
) -> Result<String, String> {
    if timeout.is_zero() {
        return Err("服务器状态查询超时".into());
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| "服务器状态查询超时".to_string())?;
    let endpoints = resolve_endpoints_with(address, deadline, resolver)?;
    let mut stream: Option<TcpStream> = None;
    let mut last_err = String::new();
    for endpoint in endpoints {
        let now = Instant::now();
        if now >= deadline {
            return Err("连接服务器超时".into());
        }
        let rem = deadline
            .duration_since(now)
            .max(Duration::from_millis(1));
        match TcpStream::connect_timeout(&endpoint, rem) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) {
                    last_err = "连接服务器超时".into();
                } else {
                    last_err = format!("连接服务器失败：{e}");
                }
            }
        }
    }
    let mut stream = stream.ok_or_else(|| {
        if last_err.is_empty() {
            "连接服务器失败".to_string()
        } else {
            last_err
        }
    })?;
    let request = build_handshake_packet(address)?;
    let body = {
        let mut io = DeadlineIo {
            stream: &mut stream,
            deadline,
        };
        io.write_all(&request)?;
        let packet_len = read_varint_io(&mut io)?;
        if packet_len <= 0 {
            return Err("状态响应包长度无效".into());
        }
        if packet_len as usize > MAX_STATUS_PACKET_BYTES {
            return Err(format!(
                "状态响应包过大（{} 字节）",
                packet_len as usize
            ));
        }
        let mut body = vec![0u8; packet_len as usize];
        io.read_exact(&mut body)?;
        body
    };
    let mut pos = 0usize;
    let packet_id = read_varint_slice(&body, &mut pos)?;
    if packet_id != 0 {
        return Err(format!("状态响应包 ID 无效：{packet_id}"));
    }
    let json_len = read_varint_slice(&body, &mut pos)?;
    if json_len < 0 {
        return Err("状态响应 JSON 长度无效".into());
    }
    let json_len = json_len as usize;
    if json_len > MAX_STATUS_JSON_BYTES {
        return Err("状态响应 JSON 过长".into());
    }
    if json_len != body.len().saturating_sub(pos) {
        return Err("状态响应 JSON 长度不一致".into());
    }
    parse_status_json(&body[pos..pos + json_len])
}

/// 手动查询一个已校验服务器地址的 Java 版状态；连接/写入/读取共享同一超时。
#[allow(dead_code)] // 冻结接口，由 UI 服务器弹窗手动触发
pub(crate) fn status(address: &ServerAddress) -> Result<String, String> {
    status_with_timeout(address, STATUS_TIMEOUT)
}

// ---------------------------------------------------------------------------
// 版本直连能力核实
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectMode {
    /// 旧版 `--server/--port`
    Legacy,
    /// 1.20+ `--quickPlayMultiplayer`
    QuickPlay,
}

struct VersionLayer {
    name: String,
    parsed: VersionJson,
}

/// 启动前固定的版本/根目录身份与元数据指纹，用于生成参数前复核。
pub(crate) struct SupportProof {
    mode: DirectMode,
    merged: VersionJson,
    root_id: (u64, u64),
    root_canonical: PathBuf,
    versions_id: (u64, u64),
    versions_canonical: PathBuf,
    version_id: (u64, u64),
    version_canonical: PathBuf,
    fingerprint: [u8; 32],
}

impl SupportProof {
    #[allow(dead_code)] // 冻结核实结果模式，供测试与后续界面诊断使用
    pub(crate) fn mode(&self) -> DirectMode {
        self.mode
    }

    pub(crate) fn root_canonical(&self) -> &Path {
        &self.root_canonical
    }

    /// 与本次证明指纹一致、已核实合并后的版本元数据。
    pub(crate) fn merged(&self) -> &VersionJson {
        &self.merged
    }
}

fn parse_version_json(bytes: &[u8]) -> Result<VersionJson, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("解析版本 JSON 失败：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "版本 JSON 顶层不是对象".to_string())?;
    if obj.is_empty() {
        return Err("版本 JSON 为空结构".into());
    }
    let known = [
        "id",
        "inheritsFrom",
        "mainClass",
        "libraries",
        "downloads",
        "assetIndex",
        "assets",
        "javaVersion",
        "arguments",
        "minecraftArguments",
        "logging",
        "clientVersion",
        "type",
    ];
    if !known.iter().any(|k| obj.contains_key(*k)) {
        return Err("版本 JSON 缺少可识别的版本字段".into());
    }
    serde_json::from_value::<VersionJson>(value).map_err(|e| format!("版本 JSON 结构无效：{e}"))
}

fn is_known_stable_release(id: &str) -> bool {
    LEGACY_RELEASES
        .iter()
        .chain(QUICKPLAY_RELEASES.iter())
        .any(|known| known.eq_ignore_ascii_case(id))
}

fn resolve_base_version(layers: &[VersionLayer]) -> Result<String, String> {
    let mut client_versions: BTreeSet<String> = BTreeSet::new();
    for layer in layers {
        let cv = layer.parsed.client_version.trim();
        if !cv.is_empty() {
            client_versions.insert(cv.to_string());
        }
    }
    if client_versions.len() > 1 {
        return Err("多个版本层对 Minecraft 版本声明不一致".into());
    }
    let root = layers
        .last()
        .ok_or_else(|| "版本元数据为空".to_string())?;
    let root_id = root.parsed.id.trim();
    let root_has_parent = root
        .parsed
        .inherits_from
        .as_deref()
        .map(|p| !p.trim().is_empty())
        .unwrap_or(false);
    let root_is_vanilla = !root_has_parent && !root_id.is_empty();
    let client_candidate = client_versions.into_iter().next();
    match (client_candidate, root_is_vanilla) {
        (Some(cv), true) => {
            // 薄继承链的根层 id 就是底座声明；单层合并 JSON 常把 id 写成实例名
            // （加载器 / 整合包 / 克隆），已有 clientVersion 时仅在 id 本身也命中
            // 另一个已知稳定正式版时判为矛盾，否则采信 clientVersion。
            let conflict = if layers.len() > 1 {
                !root_id.eq_ignore_ascii_case(&cv)
            } else {
                is_known_stable_release(root_id) && !root_id.eq_ignore_ascii_case(&cv)
            };
            if conflict {
                Err(format!(
                    "版本元数据对 Minecraft 版本声明矛盾：{cv} 与 {root_id}"
                ))
            } else {
                Ok(cv)
            }
        }
        (Some(cv), false) => Ok(cv),
        (None, true) => Ok(root_id.to_string()),
        (None, false) => Err("无法从版本元数据确定 Minecraft 版本".into()),
    }
}

fn quick_play_tokens(tokens: &[String]) -> Result<usize, String> {
    let mut flags = 0usize;
    let mut paired = 0usize;
    let mut placeholders = 0usize;
    for (i, token) in tokens.iter().enumerate() {
        if token == "--quickPlayMultiplayer" {
            flags += 1;
            if tokens.get(i + 1).map(String::as_str) == Some("${quickPlayMultiplayer}") {
                paired += 1;
            }
        } else if token.starts_with("--quickPlayMultiplayer=") {
            return Err("版本元数据中的 quickPlayMultiplayer 参数格式不受支持".into());
        }
        if token.contains("${quickPlayMultiplayer}") {
            placeholders += 1;
        }
    }
    if (flags > 0 || placeholders > 0 || paired > 0)
        && (flags != 1 || paired != 1 || placeholders != 1)
    {
        return Err("版本元数据中的 quickPlayMultiplayer 参数不完整或重复".into());
    }
    Ok(flags)
}

fn has_launch_markers(tokens: &[String]) -> bool {
    tokens.iter().any(|t| t == "--username") && tokens.iter().any(|t| t == "--version")
}

/// 与 `launch.rs` 展开旧版 `minecraftArguments` 完全一致的分词规则：
/// 支持单/双引号包裹，仅空格与制表符分隔，引号本身不进入参数。
pub(crate) fn split_raw_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match ch {
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            c if Some(c) == quote => quote = None,
            ' ' | '\t' if quote.is_none() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn has_quick_play_flag(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|t| t == "--quickPlayMultiplayer" || t.starts_with("--quickPlayMultiplayer="))
}

fn determine_mode(layers: &[VersionLayer], merged: &VersionJson) -> Result<DirectMode, String> {
    let merged_kind = merged.kind.trim();
    if merged_kind != "release" {
        let kind = if merged_kind.is_empty() {
            "未知"
        } else {
            merged_kind
        };
        return Err(format!("仅支持稳定正式版直连，当前版本类型：{kind}"));
    }
    for layer in layers {
        let kind = layer.parsed.kind.trim();
        if !kind.is_empty() && kind != "release" {
            return Err(format!(
                "版本层级 {} 不是稳定正式版（{}）",
                layer.name, kind
            ));
        }
    }
    let base = resolve_base_version(layers)?;
    let legacy_known = LEGACY_RELEASES.contains(&base.as_str());
    let quick_known = QUICKPLAY_RELEASES.contains(&base.as_str());
    if !legacy_known && !quick_known {
        return Err(format!("未知或不支持的 Minecraft 稳定版本：{base}"));
    }

    let mut quick_features: HashMap<String, bool> = HashMap::new();
    quick_features.insert("is_quick_play_multiplayer".into(), true);
    quick_features.insert("is_quick_play_singleplayer".into(), false);
    quick_features.insert("is_quick_play_realms".into(), false);
    quick_features.insert("has_custom_resolution".into(), false);
    quick_features.insert("is_demo_user".into(), false);
    quick_features.insert("has_quick_plays_support".into(), false);
    let empty_features: HashMap<String, bool> = HashMap::new();

    let quick_tokens = merged
        .arguments
        .as_ref()
        .map(|args| VersionJson::flatten_args(&args.game, &quick_features))
        .unwrap_or_default();
    let normal_tokens = merged
        .arguments
        .as_ref()
        .map(|args| VersionJson::flatten_args(&args.game, &empty_features))
        .unwrap_or_default();
    let quick_flags = quick_play_tokens(&quick_tokens)?;

    if quick_flags > 0 {
        if !quick_known {
            return Err(format!(
                "版本 {base} 不使用 quickPlayMultiplayer 直连方式"
            ));
        }
        if !has_launch_markers(&quick_tokens) {
            return Err("版本元数据缺少必要启动参数".into());
        }
        return Ok(DirectMode::QuickPlay);
    }

    if quick_known {
        return Err(format!(
            "版本 {base} 的本地元数据缺少可靠的 quickPlayMultiplayer 证据"
        ));
    }

    // 旧版：与实际启动分支保持一致——`arguments: Some` 时只用 modern 分支，
    // 仅 `arguments: None` 时才按启动器相同的 `split_args` 规则展开旧版原始参数。
    let legacy_ok = if merged.arguments.is_some() {
        has_launch_markers(&normal_tokens) && !has_quick_play_flag(&normal_tokens)
    } else {
        let raw_tokens = split_raw_args(merged.minecraft_arguments.as_deref().unwrap_or(""));
        !raw_tokens.is_empty()
            && has_launch_markers(&raw_tokens)
            && !has_quick_play_flag(&raw_tokens)
    };
    if !legacy_ok {
        return Err(format!(
            "版本 {base} 的本地元数据缺少可核实的传统启动参数证据"
        ));
    }
    Ok(DirectMode::Legacy)
}

/// 读取指定游戏根下的本地版本元数据链，核实直连能力并固定目标身份。
pub(crate) fn resolve_support(
    game_root: &Path,
    version: &str,
) -> Result<SupportProof, String> {
    if game_root.as_os_str().is_empty() {
        return Err("游戏根目录为空".into());
    }
    if version.trim() != version {
        return Err("版本名无效".into());
    }
    super::validate_name(version).map_err(|e| format!("版本名无效：{e}"))?;
    let raw_root = if game_root.is_absolute() {
        game_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("无法解析游戏根目录：{e}"))?
            .join(game_root)
    };
    let root_path = normalize_abs_lexical(&raw_root)
        .map_err(|e| format!("游戏根目录路径无效：{e}"))?;
    verify_normalized_equiv(&raw_root, &root_path, "游戏根目录")?;
    let _pins = super::health::local_dir_pins(&root_path)
        .ok_or_else(|| format!("游戏根目录路径不安全：{}", root_path.display()))?;
    let (_root_handle, root_id, root_canonical) =
        cloning::open_plain_dir_locked(&root_path, "游戏根目录").map_err(dir_err_msg)?;
    let versions_path = root_path.join("versions");
    let (_versions_handle, versions_id, versions_canonical) =
        cloning::open_plain_dir_locked(&versions_path, "版本目录").map_err(dir_err_msg)?;
    let version_path = versions_path.join(version);
    let (_version_handle, version_id, version_canonical) =
        cloning::open_plain_dir_locked(&version_path, "实例目录").map_err(dir_err_msg)?;

    let mut layers: Vec<VersionLayer> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = version.to_string();
    let mut hasher = Sha256::new();
    loop {
        if layers.len() >= MAX_VERSION_DEPTH {
            return Err("版本继承层数过多".into());
        }
        if !visited.insert(current.clone()) {
            return Err(format!("版本继承存在循环：{current}"));
        }
        if current.trim() != current {
            return Err("版本继承名称无效".into());
        }
        super::validate_name(&current).map_err(|e| format!("版本继承名称无效：{e}"))?;
        let layer_dir = versions_path.join(&current);
        let _layer_dir = cloning::open_plain_dir_locked(&layer_dir, "版本目录")
            .map_err(|e| format!("版本 {current} 目录不可用：{}", dir_err_msg(e)))?;
        let path = layer_dir.join(format!("{current}.json"));
        let (file, len) = cloning::open_plain_file(&path, "版本 JSON")
            .map_err(|e| format!("读取版本 {current} JSON 失败：{}", fs_err_msg(e)))?;
        {
            let (_fid, links) = cloning::file_identity_links(&file)
                .map_err(|e| format!("无法确认版本 JSON 身份：{e}"))?;
            if links != 1 {
                return Err(format!("版本 {current} JSON 存在硬链接，已拒绝"));
            }
        }
        if len > MAX_VERSION_JSON_BYTES {
            return Err(format!("版本 {current} JSON 过大"));
        }
        let mut buf = Vec::new();
        let mut limited = file.take(MAX_VERSION_JSON_BYTES + 1);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取版本 JSON 失败：{e}"))?;
        if buf.len() as u64 > MAX_VERSION_JSON_BYTES {
            return Err("版本 JSON 过大".into());
        }
        let parsed = parse_version_json(&buf)
            .map_err(|e| format!("版本 {current} 元数据无效：{e}"))?;
        hasher.update(current.as_bytes());
        hasher.update([0u8]);
        hasher.update((buf.len() as u64).to_be_bytes());
        hasher.update(&buf);
        let parent = parsed
            .inherits_from
            .clone()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        layers.push(VersionLayer {
            name: current.clone(),
            parsed,
        });
        match parent {
            Some(parent) => current = parent,
            None => break,
        }
    }
    let merged = super::load_merged_with(version, |id| {
        layers
            .iter()
            .find(|layer| layer.name == id)
            .map(|layer| layer.parsed.clone())
            .ok_or_else(|| format!("缺少版本层 {id}"))
    })?;
    let mode = determine_mode(&layers, &merged)?;
    let fingerprint: [u8; 32] = hasher.finalize().into();
    Ok(SupportProof {
        mode,
        merged,
        root_id,
        root_canonical,
        versions_id,
        versions_canonical,
        version_id,
        version_canonical,
        fingerprint,
    })
}

/// 冻结接口：核实指定游戏根下该版本是否可证据充分地直连服务器。
#[allow(dead_code)] // 冻结接口，由 UI 服务器弹窗启动前确认
pub(crate) fn validate_support(game_root: &Path, version: &str) -> Result<(), String> {
    resolve_support(game_root, version).map(|_| ())
}

/// 生成启动参数前重新读取并核对根目录、版本目录身份与元数据指纹。
pub(crate) fn verify_support_unchanged(
    game_root: &Path,
    version: &str,
    proof: &SupportProof,
) -> Result<DirectMode, String> {
    let current = resolve_support(game_root, version)?;
    if current.mode != proof.mode
        || current.root_id != proof.root_id
        || current.root_canonical != proof.root_canonical
        || current.versions_id != proof.versions_id
        || current.versions_canonical != proof.versions_canonical
        || current.version_id != proof.version_id
        || current.version_canonical != proof.version_canonical
        || current.fingerprint != proof.fingerprint
    {
        return Err("版本或游戏目录在启动准备期间已发生变化".into());
    }
    Ok(current.mode)
}

#[cfg(test)]
mod tests;
