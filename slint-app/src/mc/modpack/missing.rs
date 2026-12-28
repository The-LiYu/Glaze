//! 整合包缺件记录与补全。
//!
//! `missing-files.json`（schema 1）是主数据，`missing-files.txt` 仅作兼容镜像。
//! 记录固定归属于 `versions/<name>/glaze/`，目标目录按记录里的隔离模式与
//! `Target.game_root` / `Target.name` 推导，绝不从记录里读取绝对路径。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{PackMeta, UpgradeFileSink};
use crate::curseforge::{self, FileMeta};
use crate::net::{self, DlTask, Mirror, Progress};
use crate::report::Emitter;
use crate::settings::Settings;

const SCHEMA: u32 = 1;
const TXT_HEADER: &str = "以下文件没能自动下载，需要自己下载后放到对应位置：";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) game_root: PathBuf,
    pub(crate) name: String,
    pub(crate) isolated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) key: String,
    pub(crate) source: String,
    pub(crate) project_id: Option<String>,
    pub(crate) file_id: Option<String>,
    pub(crate) relative_path: Option<String>,
    pub(crate) reason: String,
    pub(crate) retryable: bool,
    pub(crate) official_url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Record {
    schema: u32,
    #[serde(skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    isolated: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    source: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pack: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pack_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    mc: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    loader: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    loader_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    updated_at: String,
    items: Vec<RecordItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct RecordItem {
    key: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relative_path: Option<String>,
    reason: String,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    official_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    downloads: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha512: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    class_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_capable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_kind: Option<String>,
}

pub(crate) enum ImportEntry {
    Modrinth {
        path: String,
        downloads: Vec<String>,
        size: u64,
        sha1: Option<String>,
        sha512: Option<String>,
    },
    CurseForge {
        project_id: u64,
        file_id: u64,
        meta: Result<FileMeta, String>,
    },
}

pub(crate) struct ImportOutcome {
    pub(crate) total: usize,
    pub(crate) ok: usize,
    #[allow(dead_code)]
    pub(crate) missing: Vec<Item>,
    pub(crate) missing_lines: Vec<String>,
}

// ---------------------------------------------------------------- 路径与安全

fn is_link(meta: &fs::Metadata) -> bool {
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

pub(crate) fn validate_segment(seg: &str) -> Result<(), String> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err("路径片段无效".into());
    }
    if seg.contains(['/', '\\', ':', '\0']) {
        return Err("路径片段含非法字符".into());
    }
    if seg.chars().any(|c| {
        let n = c as u32;
        n < 0x20 || n == 0x7f || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')
    }) {
        return Err("路径片段含非法字符".into());
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err("路径片段以点或空格结尾".into());
    }
    let head = seg
        .split('.')
        .next()
        .unwrap_or(seg)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    let reserved = matches!(
        head.as_str(),
        "CONIN$"
            | "CONOUT$"
            | "COM¹"
            | "COM²"
            | "COM³"
            | "LPT¹"
            | "LPT²"
            | "LPT³"
            | "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        return Err("路径包含 Windows 保留文件名".into());
    }
    Ok(())
}

pub(crate) fn validate_relative(rel: &str) -> Result<String, String> {
    if rel.is_empty() || rel.contains('\0') {
        return Err("路径为空或含非法字符".into());
    }
    let norm = rel.replace('\\', "/");
    if norm.starts_with('/') {
        return Err("不允许绝对路径".into());
    }
    let mut out = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() {
            return Err("路径含空片段".into());
        }
        validate_segment(seg)?;
        out.push(seg);
    }
    // 包内资源和旧清单都不能向启动器管理目录写入文件。
    let first = out[0].to_ascii_lowercase();
    if matches!(first.as_str(), "glaze" | "versions") || first.starts_with("versio~") {
        return Err("整合包不能写入启动器管理目录".into());
    }
    Ok(out.join("/"))
}

fn validate_target(target: &Target) -> Result<(), String> {
    if target.game_root.as_os_str().is_empty() {
        return Err("游戏根目录为空".into());
    }
    validate_segment(&target.name)?;
    Ok(())
}

fn check_chain(root: &Path, segs: &[&str]) -> Result<(), String> {
    let root_meta = fs::symlink_metadata(root).map_err(|e| format!("无法检查根目录：{e}"))?;
    if !root_meta.is_dir() || is_link(&root_meta) {
        return Err("根目录无效或包含链接".into());
    }
    let mut cur = root.to_path_buf();
    for (i, seg) in segs.iter().enumerate() {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_link(&meta) {
                    return Err("路径包含链接或联接点".into());
                }
                if i + 1 < segs.len() && !meta.is_dir() {
                    return Err("路径中间项不是目录".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("无法检查路径：{e}")),
        }
    }
    Ok(())
}

/// 在创建版本目录前检查上级目录，避免通过 Windows 联接点写到游戏根外。
pub(super) fn check_new_instance(root: &Path, name: &str) -> Result<(), String> {
    validate_segment(name)?;
    check_chain(root, &["versions", name])?;
    match fs::symlink_metadata(root.join("versions").join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法检查版本目录：{e}")),
        Ok(_) => Err("版本目录已存在，请换一个名称".into()),
    }
}

// 持有目录句柄直至操作结束，阻止文件 ID 被回收后误认同名目录。
struct Instance<'a> {
    target: &'a Target,
    original: fs::File,
}

#[cfg(windows)]
fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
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
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(unix)]
fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

impl<'a> Instance<'a> {
    fn open(target: &'a Target) -> Result<Self, String> {
        validate_target(target)?;
        check_chain(&target.game_root, &["versions", &target.name])?;
        let path = target.game_root.join("versions").join(&target.name);
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            };
            options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let original = options
            .open(path)
            .map_err(|e| format!("打开实例目录失败：{e}"))?;
        let meta = original
            .metadata()
            .map_err(|e| format!("检查实例目录失败：{e}"))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err("实例目录无效或是链接".into());
        }
        Ok(Self { target, original })
    }

    fn check(&self) -> Result<(), String> {
        let current = Self::open(self.target)?;
        let id = |file: &fs::File| directory_id(file).map_err(|e| format!("无法确认实例身份：{e}"));
        if id(&current.original)? != id(&self.original)? {
            return Err("实例已被替换，已停止补全".into());
        }
        Ok(())
    }
}

/// 供解压 overrides 等使用：校验相对路径并确认从 root 起没有链接/联接点。
pub(crate) fn safe_join_checked(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let norm = validate_relative(rel)?;
    let parts: Vec<&str> = norm.split('/').collect();
    check_chain(root, &parts)?;
    let mut out = root.to_path_buf();
    for p in parts {
        out.push(p);
    }
    Ok(out)
}

fn metadata_paths(target: &Target) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    validate_target(target)?;
    let versions = target.game_root.join("versions");
    let dir = versions.join(&target.name).join("glaze");
    let json = dir.join("missing-files.json");
    let txt = dir.join("missing-files.txt");
    let segs = ["versions", target.name.as_str(), "glaze"];
    check_chain(&target.game_root, &segs)?;
    for path in [&json, &txt] {
        match fs::symlink_metadata(path) {
            Ok(meta) if is_link(&meta) || !meta.is_file() => {
                return Err("缺件清单不是普通文件或包含链接".into())
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("检查缺件清单失败：{e}"))
            }
            _ => {}
        }
    }
    Ok((dir, json, txt))
}

fn resolve_dest(target: &Target, isolated: bool, rel: &str) -> Result<(String, PathBuf), String> {
    validate_target(target)?;
    let norm = validate_relative(rel)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut segs: Vec<&str> = Vec::new();
    let mut dest = target.game_root.clone();
    if isolated {
        segs.push("versions");
        segs.push(target.name.as_str());
        dest.push("versions");
        dest.push(&target.name);
    }
    for p in &parts {
        segs.push(p);
        dest.push(p);
    }
    check_chain(&target.game_root, &segs)?;
    Ok((norm, dest))
}

fn ensure_dest_parent(target: &Target, isolated: bool, rel: &str) -> Result<PathBuf, String> {
    let (norm, dest) = resolve_dest(target, isolated, rel)?;
    let mut parent = if isolated {
        target.game_root.join("versions").join(&target.name)
    } else {
        target.game_root.clone()
    };
    // 逐级创建资源子目录，绝不递归重建已删除的实例。
    for segment in norm.split('/').take(norm.matches('/').count()) {
        parent.push(segment);
        match fs::create_dir(&parent) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("创建目录失败：{e}"))
            }
            _ => {}
        }
        let meta = fs::symlink_metadata(&parent).map_err(|e| format!("检查目录失败：{e}"))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err("路径包含链接或非目录".into());
        }
    }
    Ok(dest)
}

// ---------------------------------------------------------------- 可信 URL 与 ID

fn trusted_download_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = reqwest::Url::parse(s).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?;
    // 本地 HTTP 仅供测试夹具，发布版本只对已知整合包来源发起 HTTPS 请求。
    #[cfg(test)]
    if url.scheme() == "http" && host == "127.0.0.1" {
        return Some(url.to_string());
    }
    if url.scheme() != "https"
        || url.port().is_some()
        || !(matches!(
            host,
            "cdn.modrinth.com"
                | "cdn-raw.modrinth.com"
                | "github.com"
                | "raw.githubusercontent.com"
                | "gitlab.com"
                | "forgecdn.net"
        ) || host.ends_with(".forgecdn.net"))
    {
        return None;
    }
    Some(url.to_string())
}

fn strict_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn mr_ids_from_url(raw: &str) -> Option<(String, String)> {
    let clean = trusted_download_url(raw)?;
    let url = reqwest::Url::parse(&clean).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("cdn.modrinth.com") || url.port().is_some()
    {
        return None;
    }
    let trimmed = url.path().trim_start_matches('/');
    let segs: Vec<&str> = trimmed.split('/').collect();
    if segs.len() != 5 || segs[0] != "data" || segs[2] != "versions" || segs[4].is_empty() {
        return None;
    }
    if !strict_id(segs[1]) || !strict_id(segs[3]) {
        return None;
    }
    Some((segs[1].to_string(), segs[3].to_string()))
}

fn mr_official_url(project_id: Option<&str>) -> Option<String> {
    let pid = project_id?;
    if !strict_id(pid) {
        return None;
    }
    Some(format!("https://modrinth.com/project/{pid}"))
}

fn parse_id_num(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = s.parse().ok()?;
    (n > 0).then_some(n)
}

fn cf_cat(class_id: u32) -> i32 {
    match class_id {
        12 => 3,
        6552 => 4,
        6945 => 2,
        _ => 0,
    }
}

fn cf_official_url(project_id: Option<&str>, class_id: Option<u32>) -> Option<String> {
    let pid = parse_id_num(project_id?)?;
    Some(match class_id {
        Some(class) => curseforge::mod_url(cf_cat(class), "", pid),
        None => format!("https://www.curseforge.com/projects/{pid}"),
    })
}

fn is_trusted_official_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host_str() {
        Some("modrinth.com") => {
            let Some(rest) = url.path().strip_prefix("/project/") else {
                return false;
            };
            strict_id(rest)
        }
        Some("www.curseforge.com") => {
            if let Some(id) = url.path().strip_prefix("/projects/") {
                return parse_id_num(id).is_some();
            }
            let segs: Vec<&str> = url.path().trim_start_matches('/').split('/').collect();
            segs.len() == 3
                && segs[0] == "minecraft"
                && matches!(
                    segs[1],
                    "mc-mods" | "texture-packs" | "shaders" | "data-packs"
                )
                && parse_id_num(segs[2]).is_some()
        }
        _ => false,
    }
}

// ---------------------------------------------------------------- 校验规格

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Spec {
    size: u64,
    sha1: Option<String>,
    sha512: Option<String>,
}

impl Spec {
    fn new(size: u64, sha1: Option<String>, sha512: Option<String>) -> Self {
        let valid = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        // 任一声明的摘要格式异常都使整份规格失效，不能降级到仅比较大小。
        if sha1.as_ref().is_some_and(|h| !valid(h.trim(), 40))
            || sha512.as_ref().is_some_and(|h| !valid(h.trim(), 128))
        {
            return Self::default();
        }
        Self {
            size,
            sha1: sha1.map(|s| s.trim().to_ascii_lowercase()),
            sha512: sha512.map(|s| s.trim().to_ascii_lowercase()),
        }
    }

    fn has_info(&self) -> bool {
        self.sha1.is_some() || self.sha512.is_some()
    }

    fn matches(&self, path: &Path) -> bool {
        if !self.has_info() {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if is_link(&meta) || !meta.is_file() {
            return false;
        }
        if self.size > 0 && meta.len() != self.size {
            return false;
        }
        if let Some(expected) = &self.sha1 {
            if !net::sha1_of(path).is_some_and(|h| h.eq_ignore_ascii_case(expected)) {
                return false;
            }
        }
        if let Some(expected) = &self.sha512 {
            if !sha512_hex(path).is_some_and(|h| h.eq_ignore_ascii_case(expected)) {
                return false;
            }
        }
        true
    }

    fn matches_file(&self, file: &mut fs::File) -> bool {
        if !self.has_info() {
            return false;
        }
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        if self.size > 0 && meta.len() != self.size {
            return false;
        }
        if let Some(expected) = &self.sha1 {
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            use sha1::Digest as _;
            let mut hasher = sha1::Sha1::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hasher.update(&buf[..n]),
                    Err(_) => return false,
                }
            }
            if !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        if let Some(expected) = &self.sha512 {
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            use sha2::Digest as _;
            let mut hasher = sha2::Sha512::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hasher.update(&buf[..n]),
                    Err(_) => return false,
                }
            }
            if !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        true
    }
}

fn open_staged_file(path: &Path) -> Result<fs::File, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("检查下载暂存文件失败：{e}"))?;
    if is_link(&meta) || !meta.is_file() {
        return Err("下载暂存文件不安全".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        };
        // Keep the same verified handle immutable through the subsequent copy.
        // Permit deletion sharing only so identity-checked cleanup can run.
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("打开下载暂存文件失败：{e}"))?;
    let meta2 = file
        .metadata()
        .map_err(|e| format!("检查下载暂存文件失败：{e}"))?;
    if is_link(&meta2) || !meta2.is_file() {
        return Err("下载暂存文件不安全".into());
    }
    Ok(file)
}

fn sha512_hex(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = sha2::Sha512::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(format!("{:x}", hasher.finalize()))
}

fn spec_from_item(item: &RecordItem) -> Spec {
    Spec::new(
        item.size.unwrap_or(0),
        item.sha1.clone(),
        item.sha512.clone(),
    )
}

fn parse_cf_ids(item: &RecordItem) -> Option<(u64, u64)> {
    let p = parse_id_num(item.project_id.as_deref()?)?;
    let f = parse_id_num(item.file_id.as_deref()?)?;
    Some((p, f))
}

fn capable(item: &RecordItem) -> bool {
    item.retry_capable.unwrap_or(item.retryable)
}

// ---------------------------------------------------------------- 记录持久化

fn short_hash(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn item_from_record(r: &RecordItem) -> Item {
    Item {
        key: r.key.clone(),
        source: r.source.clone(),
        project_id: r.project_id.clone(),
        file_id: r.file_id.clone(),
        relative_path: r.relative_path.clone(),
        reason: r.reason.clone(),
        retryable: r.retryable,
        official_url: r.official_url.clone(),
    }
}

fn display_line(item: &RecordItem) -> String {
    if let Some(p) = &item.relative_path {
        if !p.is_empty() {
            return p.clone();
        }
    }
    item.reason.replace(['\r', '\n'], " ")
}

fn set_failure(item: &mut RecordItem, reason: String, kind: &str, retryable: bool, cap: bool) {
    item.reason = reason.clone();
    item.reason_kind = Some(kind.to_string());
    item.retryable = retryable;
    item.retry_capable = Some(cap);
    item.base_reason = Some(reason);
    item.base_kind = Some(kind.to_string());
}

fn set_conflict(item: &mut RecordItem) {
    if item.base_reason.is_none() {
        item.base_reason = Some(item.reason.clone());
    }
    if item.base_kind.is_none() {
        item.base_kind = item.reason_kind.clone();
    }
    item.reason = "目标文件已存在且校验不符（冲突），已保留原文件".into();
    item.reason_kind = Some("conflict".into());
    item.retryable = false;
}

fn set_duplicate_conflict(item: &mut RecordItem) {
    if item.base_reason.is_none() {
        item.base_reason = Some(item.reason.clone());
    }
    if item.base_kind.is_none() {
        item.base_kind = item.reason_kind.clone();
    }
    item.reason = "整合包内多个文件指向同一路径且内容不同（冲突），未发送请求".into();
    item.reason_kind = Some("conflict".into());
    item.retryable = false;
    item.retry_capable = Some(false);
}

fn looks_like_legacy_message(line: &str) -> bool {
    line.starts_with('（')
        || line.contains("未授权分发")
        || line.contains('：')
        || line.starts_with("项目 ")
        || line.starts_with("CurseForge ")
}

fn looks_like_legacy_path(line: &str) -> bool {
    if line.is_empty() || looks_like_legacy_message(line) {
        return false;
    }
    if line.contains('/') || line.contains('\\') {
        return true;
    }
    if line.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let Some((stem, ext)) = line.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 10
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
}

fn parse_legacy_txt(text: &str, target: &Target) -> Record {
    let mut items = Vec::new();
    let mut idx = 0usize;
    for raw_line in text.lines() {
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("以下文件没能自动下载") {
            continue;
        }
        if looks_like_legacy_path(trimmed) {
            if let Ok(norm) = validate_relative(trimmed) {
                let reason = "旧版缺件记录，请手动放置文件或打开版本页核对".to_string();
                items.push(RecordItem {
                    key: format!("legacy:path:{norm}"),
                    source: "legacy".into(),
                    relative_path: Some(norm),
                    reason: reason.clone(),
                    retryable: false,
                    retry_capable: Some(false),
                    reason_kind: Some("legacy_path".into()),
                    base_reason: Some(reason),
                    base_kind: Some("legacy_path".into()),
                    ..Default::default()
                });
                idx += 1;
                continue;
            }
        }
        items.push(RecordItem {
            key: format!("legacy:text:{idx}"),
            source: "legacy".into(),
            relative_path: None,
            reason: line.to_string(),
            retryable: false,
            retry_capable: Some(false),
            reason_kind: Some("legacy_text".into()),
            base_reason: Some(line.to_string()),
            base_kind: Some("legacy_text".into()),
            ..Default::default()
        });
        idx += 1;
    }
    Record {
        schema: SCHEMA,
        name: target.name.clone(),
        isolated: Some(target.isolated),
        source: "legacy".into(),
        updated_at: crate::mc::manifest::now_iso(),
        items,
        ..Default::default()
    }
}

fn normalize_items(record: &mut Record) {
    let mut used = HashSet::new();
    for (idx, item) in record.items.iter_mut().enumerate() {
        if item.source.is_empty() {
            item.source = "legacy".into();
        }
        if let Some(rel) = item.relative_path.clone() {
            match validate_relative(&rel) {
                Ok(norm) => item.relative_path = Some(norm),
                Err(_) => {
                    item.relative_path = None;
                    if item.source != "legacy" {
                        set_failure(
                            item,
                            "路径不安全，已拒绝".into(),
                            "invalid_path",
                            false,
                            false,
                        );
                    } else if item.reason.is_empty() {
                        item.reason = "旧版缺件记录路径无效".into();
                    }
                }
            }
        }
        let sanitized = spec_from_item(item);
        if !sanitized.has_info()
            && item.source != "legacy"
            && item.relative_path.is_some()
            && !matches!(
                item.reason_kind.as_deref(),
                Some(
                    "forbidden"
                        | "network"
                        | "unauthorized"
                        | "conflict"
                        | "invalid_path"
                        | "untrusted"
                )
            )
        {
            set_failure(
                item,
                "摘要无效或缺失，无法安全校验".into(),
                "unverified",
                false,
                false,
            );
        }
        item.sha1 = sanitized.sha1;
        item.sha512 = sanitized.sha512;
        if item.size == Some(0) {
            item.size = None;
        }
        let mut clean_downloads = Vec::new();
        for u in &item.downloads {
            if let Some(clean) = trusted_download_url(u) {
                if !clean_downloads.contains(&clean) {
                    clean_downloads.push(clean);
                }
            }
        }
        item.downloads = clean_downloads;
        if let Some(url) = &item.official_url {
            if !is_trusted_official_url(url) {
                item.official_url = None;
            }
        }
        if item.official_url.is_none() {
            item.official_url = match item.source.as_str() {
                "modrinth" => mr_official_url(item.project_id.as_deref()),
                "curseforge" => cf_official_url(item.project_id.as_deref(), item.class_id),
                _ => None,
            };
        }
        if item.retry_capable.is_none() {
            let inferred = item.retryable
                && match item.source.as_str() {
                    "modrinth" => !item.downloads.is_empty(),
                    "curseforge" => parse_cf_ids(item).is_some(),
                    _ => false,
                };
            item.retry_capable = Some(inferred);
        }
        if item.source == "modrinth" && item.downloads.is_empty() {
            item.retry_capable = Some(false);
        }
        if matches!(
            item.reason_kind.as_deref(),
            Some("forbidden" | "untrusted" | "invalid_path" | "unverified")
        ) || item.reason.contains("未授权分发")
            || item.reason.contains("不可信")
            || item.reason.contains("无可信")
            || item.reason.contains("路径不安全")
            || item.reason.contains("非法路径")
        {
            item.retry_capable = Some(false);
        }
        if item.retry_capable == Some(false) {
            item.retryable = false;
        }
        if item.base_reason.is_none() && !item.reason.is_empty() {
            item.base_reason = Some(item.reason.clone());
        }
        if item.base_kind.is_none() {
            item.base_kind = item.reason_kind.clone();
        }
        if item.key.is_empty() {
            let seed = format!(
                "{}|{:?}|{:?}|{:?}|{}|{}",
                item.source, item.project_id, item.file_id, item.relative_path, item.reason, idx
            );
            item.key = format!("item:{}", short_hash(&seed));
        }
        if !used.insert(item.key.clone()) {
            let base = item.key.clone();
            let mut n = 2usize;
            loop {
                let k = format!("{base}#{n}");
                if used.insert(k.clone()) {
                    item.key = k;
                    break;
                }
                n += 1;
            }
        }
    }
}

fn read_record(target: &Target) -> Result<Option<Record>, String> {
    let (_dir, json, txt) = metadata_paths(target)?;
    match fs::read_to_string(&json) {
        Ok(text) => {
            let mut rec: Record =
                serde_json::from_str(&text).map_err(|e| format!("缺件记录损坏：{e}"))?;
            if rec.schema != SCHEMA {
                return Err(format!("不支持的缺件记录版本：{}", rec.schema));
            }
            rec.name = target.name.clone();
            normalize_items(&mut rec);
            Ok(Some(rec))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::read_to_string(&txt) {
            Ok(text) => {
                let mut rec = parse_legacy_txt(&text, target);
                normalize_items(&mut rec);
                Ok(Some(rec))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("读取缺件文件清单失败：{e}")),
        },
        Err(e) => Err(format!("读取缺件记录失败：{e}")),
    }
}

fn write_atomic(instance: &Instance<'_>, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("缺少父目录"))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("record");
    let tmp = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
    let mut created = false;
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        created = true;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        instance.check().map_err(std::io::Error::other)?;
        metadata_paths(instance.target).map_err(std::io::Error::other)?;
        fs::rename(&tmp, path)
    })();
    if created
        && result.is_err()
        && instance.check().is_ok()
        && metadata_paths(instance.target).is_ok()
    {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
fn save_record(target: &Target, record: &mut Record) -> Result<(), String> {
    persist(&Instance::open(target)?, record)
}

fn persist(instance: &Instance<'_>, record: &mut Record) -> Result<(), String> {
    persist_with_sink(instance, record, None, &Progress::default())
}

fn persist_with_sink(
    instance: &Instance<'_>,
    record: &mut Record,
    sink: Option<&mut (dyn UpgradeFileSink + 'static)>,
    prog: &Progress,
) -> Result<(), String> {
    instance.check()?;
    let target = instance.target;
    let (dir, json, txt) = metadata_paths(target).map_err(|e| format!("写入缺件记录失败：{e}"))?;
    record.schema = SCHEMA;
    record.name = target.name.clone();
    let effective_iso = record.isolated.unwrap_or(target.isolated);
    record.isolated = Some(effective_iso);
    record.updated_at = crate::mc::manifest::now_iso();
    normalize_items(record);
    let text =
        serde_json::to_string_pretty(record).map_err(|e| format!("序列化缺件记录失败：{e}"))?;
    let mut txt_body: Option<String> = None;
    if !record.items.is_empty() {
        let mut body = String::from(TXT_HEADER);
        body.push_str("\n\n");
        for (i, item) in record.items.iter().enumerate() {
            if i > 0 {
                body.push('\n');
            }
            body.push_str(&display_line(item));
        }
        body.push('\n');
        txt_body = Some(body);
    }
    if let Some(sink) = sink {
        sink.ensure_dir("glaze", prog)?;
        sink.create_file_bytes("glaze/missing-files.json", text.as_bytes(), prog)?;
        if let Some(body) = &txt_body {
            sink.create_file_bytes("glaze/missing-files.txt", body.as_bytes(), prog)?;
        }
        instance.check()?;
        return Ok(());
    }
    match fs::create_dir(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(format!("创建实例记录目录失败：{e}"))
        }
        _ => {}
    }
    metadata_paths(target)?;
    write_atomic(instance, &json, text.as_bytes()).map_err(|e| format!("写入缺件记录失败：{e}"))?;
    instance.check()?;
    metadata_paths(target)?;
    if txt_body.is_none() {
        match fs::remove_file(&txt) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("更新缺件文件清单失败：{e}")),
        }
    } else if let Some(body) = &txt_body {
        write_atomic(instance, &txt, body.as_bytes())
            .map_err(|e| format!("写入缺件文件清单失败：{e}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------- 读取 / 检测

pub(crate) fn load(target: &Target) -> Result<Vec<Item>, String> {
    let Some(rec) = read_record(target)? else {
        return Ok(Vec::new());
    };
    Ok(rec.items.iter().map(item_from_record).collect())
}

fn detect_record(target: &Target, record: &mut Record) -> Result<(), String> {
    let iso = record.isolated.unwrap_or(target.isolated);
    let mut kept = Vec::with_capacity(record.items.len());
    for mut item in std::mem::take(&mut record.items) {
        let Some(rel) = item.relative_path.clone() else {
            if item.retry_capable == Some(false) {
                item.retryable = false;
            }
            kept.push(item);
            continue;
        };
        let cap = capable(&item);
        match resolve_dest(target, iso, &rel) {
            Err(_) => {
                set_failure(
                    &mut item,
                    "目标路径不安全或包含链接，已拒绝".into(),
                    "invalid_path",
                    false,
                    false,
                );
                kept.push(item);
            }
            Ok((norm, dest)) => {
                item.relative_path = Some(norm);
                match fs::symlink_metadata(&dest) {
                    Ok(meta) => {
                        if is_link(&meta) || !meta.is_file() {
                            set_conflict(&mut item);
                            kept.push(item);
                        } else {
                            let spec = spec_from_item(&item);
                            let legacy = item.source == "legacy" && !spec.has_info();
                            if (spec.has_info() && spec.matches(&dest)) || legacy {
                                // 已有匹配文件：算补齐，从缺件中移除。
                            } else {
                                set_conflict(&mut item);
                                kept.push(item);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if item.reason_kind.as_deref() == Some("conflict") {
                            item.reason = item
                                .base_reason
                                .clone()
                                .unwrap_or_else(|| "文件缺失，可重试".into());
                            item.reason_kind = item.base_kind.clone();
                        }
                        item.retryable = cap
                            && matches!(item.source.as_str(), "modrinth" | "curseforge")
                            && !matches!(
                                item.reason_kind.as_deref(),
                                Some("invalid_path" | "unverified" | "forbidden" | "untrusted")
                            );
                        if item.retryable && item.reason.is_empty() {
                            item.reason = "文件缺失，可重试".into();
                        }
                        kept.push(item);
                    }
                    Err(_) => {
                        item.retryable = false;
                        kept.push(item);
                    }
                }
            }
        }
    }
    record.items = kept;
    Ok(())
}

pub(crate) fn recheck(target: &Target) -> Result<Vec<Item>, String> {
    let instance = Instance::open(target)?;
    let Some(mut rec) = read_record(target)? else {
        return Ok(Vec::new());
    };
    detect_record(target, &mut rec)?;
    persist(&instance, &mut rec)?;
    Ok(rec.items.iter().map(item_from_record).collect())
}

// ---------------------------------------------------------------- CurseForge 元数据

/// 取消时直接丢弃尚未完成的查询（包括代理限流等待），不再派发后续请求。
pub(super) async fn cancellable<T>(
    prog: &Progress,
    request: impl Future<Output = T>,
) -> Result<T, String> {
    prog.ensure_not_cancelled()?;
    tokio::select! {
        value = request => {
            prog.ensure_not_cancelled()?;
            Ok(value)
        }
        _ = async {
            while !prog.cancelled() {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
        } => Err("已取消".into()),
    }
}

/// 查询一组 CurseForge 项目的文件元数据。保留批量查询（个人 Key）与逐文件回退。
pub(crate) async fn lookup_cf_meta(
    ids: Vec<(u64, u64)>,
    threads: usize,
) -> Vec<((u64, u64), Result<FileMeta, String>)> {
    use futures_util::stream::{self, StreamExt};

    if ids.is_empty() {
        return Vec::new();
    }
    let mut metas: HashMap<(u64, u64), FileMeta> = HashMap::new();
    if !curseforge::use_builtin() {
        for chunk in ids.chunks(20) {
            match curseforge::batch_file_meta(chunk).await {
                Ok(items) => {
                    for (key, meta) in items {
                        metas.insert(key, meta);
                    }
                }
                Err(e) => {
                    crate::log_warn!("CurseForge 批量查询不可用，回退单文件查询：{e}");
                    break;
                }
            }
        }
    }
    let mut results: HashMap<(u64, u64), Result<FileMeta, String>> = HashMap::new();
    let mut singles: Vec<(u64, u64)> = Vec::new();
    for &id in &ids {
        if let Some(meta) = metas.remove(&id) {
            results.insert(id, Ok(meta));
        } else {
            singles.push(id);
        }
    }
    if !singles.is_empty() {
        let mut classes: HashMap<u64, tokio::sync::OnceCell<(u32, bool)>> = HashMap::new();
        for &(project, _) in &singles {
            classes.entry(project).or_default();
        }
        let conc = threads.clamp(1, 4);
        let mut stream = stream::iter(singles)
            .map(|(project, file)| {
                let class = &classes[&project];
                async move {
                    let res = curseforge::file_meta(project, file, class).await;
                    ((project, file), res)
                }
            })
            .buffer_unordered(conc);
        while let Some((id, res)) = stream.next().await {
            results.insert(id, res);
        }
    }
    ids.into_iter()
        .map(|id| {
            let res = results
                .remove(&id)
                .unwrap_or_else(|| Err("CurseForge 查询无结果".into()));
            (id, res)
        })
        .collect()
}

fn classify_cf_error(raw: &str) -> (String, &'static str) {
    let lower = raw.to_ascii_lowercase();
    let unauthorized = raw.contains("API Key")
        || raw.contains("请填写个人 CurseForge")
        || (raw.contains("Key")
            && (raw.contains("无效") || raw.contains("没") || raw.contains("拒绝")))
        || lower.contains("401")
        || lower.contains("403")
        || raw.contains("没权限")
        || raw.contains("无权限");
    if unauthorized {
        (
            "CurseForge 查询无授权，请检查 API Key 或 Key 来源设置".into(),
            "unauthorized",
        )
    } else if lower.contains("404") || raw.contains("没找到") {
        (
            "CurseForge 未找到该项目或文件（404），可稍后重试".into(),
            "not_found",
        )
    } else {
        ("CurseForge 查询网络错误，可稍后重试".into(), "network")
    }
}

fn classify_download_error(raw: &str) -> (String, &'static str) {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("404") || lower.contains("410") || raw.contains("下载源均不存在") {
        ("下载源不存在（HTTP 404），可稍后重试".into(), "not_found")
    } else if lower.contains("哈希校验失败") || lower.contains("校验失败") {
        ("文件校验失败，可稍后重试".into(), "verify")
    } else if lower.contains("写入失败")
        || lower.contains("创建目录失败")
        || lower.contains("重命名")
        || lower.contains("磁盘")
        || lower.contains("空间不足")
    {
        ("保存文件失败，可稍后重试".into(), "io")
    } else if lower.contains("http ")
        || lower.contains("超时")
        || lower.contains("连接")
        || lower.contains("timeout")
        || lower.contains("下载中断")
        || lower.contains("dns")
        || lower.contains("下载失败")
        || lower.contains("request")
        || lower.contains("error sending")
        || lower.contains("tcp")
    {
        ("网络错误，下载未完成".into(), "network")
    } else {
        ("下载失败，可稍后重试".into(), "network")
    }
}

// ---------------------------------------------------------------- 任务执行

enum JobSource {
    Modrinth { downloads: Vec<String> },
    CurseForge { url: String },
}

struct Job {
    indices: Vec<usize>,
    rel: String,
    spec: Spec,
    source: JobSource,
}

struct Active {
    indices: Vec<usize>,
    rel: String,
    stage_dir: PathBuf,
    stage_file: PathBuf,
    spec: Spec,
}

struct StageCleanup(Vec<PathBuf>);

impl StageCleanup {
    fn push(&mut self, path: PathBuf) {
        self.0.push(path);
    }
    fn remove(&mut self, path: &Path) {
        let _ = fs::remove_dir_all(path);
        self.0.retain(|p| p.as_path() != path);
    }
}

impl Drop for StageCleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn mark_failure(
    items: &mut [Option<RecordItem>],
    indices: &[usize],
    reason: &str,
    kind: &str,
    retryable: bool,
    cap: bool,
) {
    for &i in indices {
        if let Some(item) = items.get_mut(i).and_then(|slot| slot.as_mut()) {
            set_failure(item, reason.to_string(), kind, retryable, cap);
        }
    }
}

fn mark_conflict(items: &mut [Option<RecordItem>], indices: &[usize]) {
    for &i in indices {
        if let Some(item) = items.get_mut(i).and_then(|slot| slot.as_mut()) {
            set_conflict(item);
        }
    }
}

fn mark_resolved(items: &mut [Option<RecordItem>], indices: &[usize]) {
    for &i in indices {
        if let Some(slot) = items.get_mut(i) {
            *slot = None;
        }
    }
}

fn item_capable(items: &[Option<RecordItem>], indices: &[usize]) -> bool {
    indices
        .first()
        .and_then(|&i| items.get(i).and_then(|slot| slot.as_ref()))
        .map(capable)
        .unwrap_or(false)
}

fn specs_compatible(a: &Spec, b: &Spec) -> bool {
    a.has_info() && a == b
}

enum PublishResult {
    Resolved,
    Conflict,
    Cancelled,
    Failed(String, &'static str, bool),
}

fn publish_file(
    target: &Target,
    iso: bool,
    rel: &str,
    spec: &Spec,
    staged: &Path,
    prog: &Progress,
    mut sink: Option<&mut (dyn UpgradeFileSink + 'static)>,
) -> PublishResult {
    if prog.cancelled() {
        return PublishResult::Cancelled;
    }
    let Ok((_, dest)) = resolve_dest(target, iso, rel) else {
        return PublishResult::Failed(
            "目标路径不安全或包含链接，已拒绝".into(),
            "invalid_path",
            false,
        );
    };
    match fs::symlink_metadata(&dest) {
        Ok(meta) => {
            if !is_link(&meta) && meta.is_file() && spec.matches(&dest) {
                return PublishResult::Resolved;
            }
            return PublishResult::Conflict;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return PublishResult::Failed("无法检查目标文件".into(), "io", true),
    }
    if let Some(sink) = sink.as_mut() {
        let sink: &mut (dyn UpgradeFileSink + 'static) = &mut **sink;
        let mut src = match open_staged_file(staged) {
            Ok(f) => f,
            Err(e) => return PublishResult::Failed(e, "io", true),
        };
        if !spec.matches_file(&mut src) {
            return PublishResult::Failed("文件校验失败，可稍后重试".into(), "verify", true);
        }
        if src.seek(SeekFrom::Start(0)).is_err() {
            return PublishResult::Failed("读取下载暂存文件失败".into(), "io", true);
        }
        match sink.create_file_from_reader(rel, &mut src, prog) {
            Ok(_) => {}
            Err(e) if e.contains("取消") => return PublishResult::Cancelled,
            Err(e) => return PublishResult::Failed(e, "io", true),
        }
        if let Err(e) = sink.cleanup_temp_stage(staged, Some(&mut src), prog) {
            return PublishResult::Failed(e, "io", true);
        }
        drop(src);
        if let Err(e) = sink.cleanup_temp_stage(staged, None, prog) {
            return PublishResult::Failed(e, "io", true);
        }
        return PublishResult::Resolved;
    }
    let Ok(dest) = ensure_dest_parent(target, iso, rel) else {
        return PublishResult::Failed("无法创建目标目录".into(), "io", true);
    };
    if prog.cancelled() {
        return PublishResult::Cancelled;
    }
    match fs::symlink_metadata(&dest) {
        Ok(meta) => {
            if !is_link(&meta) && meta.is_file() && spec.matches(&dest) {
                return PublishResult::Resolved;
            }
            return PublishResult::Conflict;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return PublishResult::Failed("无法检查目标文件".into(), "io", true),
    }
    match crate::mc::mods::rename_without_overwrite(staged, &dest) {
        Ok(()) => PublishResult::Resolved,
        Err(_) => match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !is_link(&meta) && meta.is_file() && spec.matches(&dest) {
                    PublishResult::Resolved
                } else {
                    PublishResult::Conflict
                }
            }
            Err(_) => PublishResult::Failed("保存目标文件失败".into(), "io", true),
        },
    }
}

fn reborrow_sink<'a, 'b>(
    sink: &'a mut Option<&'b mut (dyn UpgradeFileSink + 'static)>,
) -> Option<&'a mut (dyn UpgradeFileSink + 'static)> {
    sink.as_mut().map(|s| &mut **s)
}

#[allow(clippy::too_many_arguments)]
async fn run_plan(
    instance: &Instance<'_>,
    iso: bool,
    items: &mut [Option<RecordItem>],
    seed_jobs: Vec<Job>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    sink: &mut Option<&mut (dyn UpgradeFileSink + 'static)>,
) -> Result<(), String> {
    let target = instance.target;
    instance.check()?;
    prog.ensure_not_cancelled()?;
    // 同一相对路径的重复条目：规格一致则合并，不一致则全部标记冲突且不发请求。
    let mut rel_order: Vec<String> = Vec::new();
    let mut rel_jobs: HashMap<String, Vec<Job>> = HashMap::new();
    for job in seed_jobs {
        #[cfg(windows)]
        let key = job.rel.to_uppercase();
        #[cfg(not(windows))]
        let key = job.rel.clone();
        if let Some(group) = rel_jobs.get_mut(&key) {
            group.push(job);
        } else {
            rel_order.push(key.clone());
            rel_jobs.insert(key, vec![job]);
        }
    }
    let mut jobs = Vec::new();
    for rel in rel_order {
        let Some(group) = rel_jobs.remove(&rel) else {
            continue;
        };
        if group.len() == 1 {
            jobs.push(group.into_iter().next().expect("group len is one"));
            continue;
        }
        if group
            .iter()
            .skip(1)
            .all(|j| specs_compatible(&group[0].spec, &j.spec))
        {
            let mut iter = group.into_iter();
            let mut merged = iter.next().expect("group non-empty");
            for j in iter {
                merged.indices.extend(j.indices);
            }
            jobs.push(merged);
        } else {
            for j in group {
                for &idx in &j.indices {
                    if let Some(item) = items.get_mut(idx).and_then(|slot| slot.as_mut()) {
                        set_duplicate_conflict(item);
                    }
                }
            }
        }
    }

    let mirror = Mirror::from_settings(cfg);
    let mut active: Vec<Active> = Vec::new();
    let mut tasks: Vec<DlTask> = Vec::new();
    let mut cleanup = StageCleanup(Vec::new());
    for mut job in jobs {
        prog.ensure_not_cancelled()?;
        let cap = item_capable(items, &job.indices);
        let dest = match resolve_dest(target, iso, &job.rel) {
            Ok((_, d)) => d,
            Err(_) => {
                mark_failure(
                    items,
                    &job.indices,
                    "目标路径不安全或包含链接，已拒绝",
                    "invalid_path",
                    false,
                    false,
                );
                continue;
            }
        };
        match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !is_link(&meta) && meta.is_file() && job.spec.matches(&dest) {
                    mark_resolved(items, &job.indices);
                } else {
                    mark_conflict(items, &job.indices);
                }
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                mark_failure(items, &job.indices, "无法检查目标文件", "io", cap, cap);
                continue;
            }
        }
        if !job.spec.has_info() {
            mark_failure(
                items,
                &job.indices,
                "摘要无效或缺失，无法安全校验",
                "unverified",
                false,
                false,
            );
            continue;
        }
        let Some(file_name) = dest
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            mark_failure(
                items,
                &job.indices,
                "文件名无效，未发送请求",
                "invalid_path",
                false,
                false,
            );
            continue;
        };
        // 暂存与实例解耦。删除或改名实例后，下载器不能重建其目录。
        let stage_dir_name = format!(".glaze-missing-{}", uuid::Uuid::new_v4());
        let stage_dir_path = target.game_root.join(&stage_dir_name);
        let stage_file = stage_dir_path.join(&file_name);
        let task = match std::mem::replace(
            &mut job.source,
            JobSource::Modrinth {
                downloads: Vec::new(),
            },
        ) {
            JobSource::Modrinth { downloads } => {
                let mut clean = Vec::new();
                for url in &downloads {
                    if let Some(clean_url) = trusted_download_url(url) {
                        if !clean.contains(&clean_url) {
                            clean.push(clean_url);
                        }
                    }
                }
                if clean.is_empty() {
                    mark_failure(
                        items,
                        &job.indices,
                        "下载地址不可信或没有可信下载源，未发送请求",
                        "untrusted",
                        false,
                        false,
                    );
                    continue;
                }
                let mut task = DlTask::new(
                    &mirror,
                    &clean[0],
                    stage_file.clone(),
                    job.spec.sha1.clone(),
                    job.spec.size,
                );
                if task.sha1.is_none() {
                    task.sha512 = job.spec.sha512.clone();
                }
                task.extra_urls = clean[1..].to_vec();
                task
            }
            JobSource::CurseForge { url } => {
                let Some(clean) = trusted_download_url(&url) else {
                    mark_failure(
                        items,
                        &job.indices,
                        "下载地址不可信或含签名参数，未发送请求",
                        "untrusted",
                        false,
                        false,
                    );
                    continue;
                };
                let mut task = DlTask::new(
                    &mirror,
                    &clean,
                    stage_file.clone(),
                    job.spec.sha1.clone(),
                    job.spec.size,
                );
                if task.sha1.is_none() {
                    task.sha512 = job.spec.sha512.clone();
                }
                if let Some(rest) = clean
                    .strip_prefix("https://edge.forgecdn.net/files/")
                    .filter(|_| !clean.contains(['?', '#']))
                {
                    task.alt_url = Some(format!("https://mediafilez.forgecdn.net/files/{rest}"));
                }
                task
            }
        };
        instance.check()?;
        if sink.is_none() && ensure_dest_parent(target, iso, &job.rel).is_err() {
            mark_failure(items, &job.indices, "无法创建目标目录", "io", cap, cap);
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if !is_link(&meta) && meta.is_file() && job.spec.matches(&dest) {
                mark_resolved(items, &job.indices);
            } else {
                mark_conflict(items, &job.indices);
            }
            continue;
        }
        let stage_dir_path = if sink.is_some() {
            let Some(s) = sink.as_mut() else {
                mark_failure(items, &job.indices, "无法创建暂存文件", "io", cap, cap);
                continue;
            };
            let s: &mut (dyn UpgradeFileSink + 'static) = &mut **s;
            match s.create_temp_stage(&stage_dir_name, prog) {
                Ok(p) if p == stage_dir_path => p,
                Ok(p) => {
                    return Err(format!(
                        "下载暂存目录路径不一致，残留：{}",
                        p.display()
                    ));
                }
                Err(e) => {
                    mark_failure(items, &job.indices, &e, "io", cap, cap);
                    continue;
                }
            }
        } else {
            if fs::create_dir(&stage_dir_path).is_err() {
                mark_failure(items, &job.indices, "无法创建暂存文件", "io", cap, cap);
                continue;
            }
            cleanup.push(stage_dir_path.clone());
            stage_dir_path
        };
        active.push(Active {
            indices: job.indices,
            rel: job.rel,
            stage_dir: stage_dir_path,
            stage_file,
            spec: job.spec,
        });
        tasks.push(task);
    }

    prog.ensure_not_cancelled()?;
    if active.is_empty() {
        return Ok(());
    }
    let needed = tasks
        .iter()
        .try_fold(0u64, |sum, t| sum.checked_add(t.size))
        .ok_or_else(|| "整合包声明的文件总大小溢出".to_string())?;
    crate::util::ensure_disk_space(&target.game_root, needed, "下载整合包文件")?;
    let threads = (cfg.download_threads as usize).max(1);
    let engine_result = if cfg.download_engine == "v2" {
        let count = tasks.len();
        let source =
            futures_util::stream::iter(tasks.into_iter().map(|t| Ok::<_, String>(Some(t))));
        net::download_stream(source, count, prog, threads).await
    } else {
        net::download_items_v1(Some(app.clone()), tasks, prog, threads).await
    };
    let failures = match engine_result {
        Ok(f) => f,
        Err(e) => {
            if prog.cancelled() || e.contains("取消") {
                return Err("已取消".into());
            }
            let (reason, kind) = classify_download_error(&e);
            for a in &active {
                let cap = item_capable(items, &a.indices);
                mark_failure(items, &a.indices, &reason, kind, cap, cap);
            }
            return Err(format!("下载失败：{reason}"));
        }
    };
    let mut fail_map: HashMap<PathBuf, String> = failures.into_iter().collect();
    for a in &active {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let cap = item_capable(items, &a.indices);
        if let Some(err) = fail_map.remove(&a.stage_file) {
            let (reason, kind) = classify_download_error(&err);
            mark_failure(items, &a.indices, &reason, kind, cap, cap);
            if let Err(e) = cleanup_active_stage(sink, &mut cleanup, a, prog) {
                return Err(format!("{reason}；{e}"));
            }
            continue;
        }
        if !a.spec.matches(&a.stage_file) {
            mark_failure(
                items,
                &a.indices,
                "文件校验失败，可稍后重试",
                "verify",
                cap,
                cap,
            );
            if let Err(e) = cleanup_active_stage(sink, &mut cleanup, a, prog) {
                return Err(format!("文件校验失败；{e}"));
            }
            continue;
        }
        instance.check()?;
        match publish_file(
            target,
            iso,
            &a.rel,
            &a.spec,
            &a.stage_file,
            prog,
            reborrow_sink(&mut *sink),
        ) {
            PublishResult::Resolved => mark_resolved(items, &a.indices),
            PublishResult::Conflict => mark_conflict(items, &a.indices),
            PublishResult::Cancelled => return Err("已取消".into()),
            PublishResult::Failed(reason, kind, retryable) => {
                mark_failure(items, &a.indices, &reason, kind, retryable && cap, cap)
            }
        }
        if sink.is_none() {
            cleanup.remove(&a.stage_dir);
        }
    }
    prog.ensure_not_cancelled()
}

fn cleanup_active_stage(
    sink: &mut Option<&mut (dyn UpgradeFileSink + 'static)>,
    cleanup: &mut StageCleanup,
    a: &Active,
    prog: &Progress,
) -> Result<(), String> {
    if let Some(s) = sink.as_mut() {
        let s: &mut (dyn UpgradeFileSink + 'static) = &mut **s;
        s.cleanup_temp_stage(&a.stage_file, None, prog)?;
    } else {
        cleanup.remove(&a.stage_dir);
    }
    Ok(())
}

// ---------------------------------------------------------------- 导入与重试入口

fn unique_key(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut n = 2usize;
    loop {
        let key = format!("{base}#{n}");
        if used.insert(key.clone()) {
            return key;
        }
        n += 1;
    }
}

fn mark_pending(item: &mut RecordItem, retryable: bool, cap: bool) {
    let reason = "文件缺失，可重试".to_string();
    item.reason = reason.clone();
    item.reason_kind = Some("pending".into());
    item.retryable = retryable;
    item.retry_capable = Some(cap);
    item.base_reason = Some(reason);
    item.base_kind = Some("pending".into());
}

enum LocalState {
    Missing,
    Resolved,
    Conflict,
    Unsafe,
}

fn check_local(target: &Target, iso: bool, rel: &str, spec: &Spec) -> LocalState {
    match resolve_dest(target, iso, rel) {
        Err(_) => LocalState::Unsafe,
        Ok((_, dest)) => match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !is_link(&meta) && meta.is_file() && spec.has_info() && spec.matches(&dest) {
                    LocalState::Resolved
                } else {
                    LocalState::Conflict
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalState::Missing,
            Err(_) => LocalState::Unsafe,
        },
    }
}

fn make_record(target: &Target, iso: bool, header: &Record, items: Vec<RecordItem>) -> Record {
    Record {
        schema: SCHEMA,
        name: target.name.clone(),
        isolated: Some(iso),
        source: header.source.clone(),
        pack: header.pack.clone(),
        pack_version: header.pack_version.clone(),
        mc: header.mc.clone(),
        loader: header.loader.clone(),
        loader_version: header.loader_version.clone(),
        updated_at: String::new(),
        items,
    }
}

pub(super) async fn process_import(
    target: &Target,
    meta: &PackMeta,
    source: &str,
    entries: Vec<ImportEntry>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
) -> Result<ImportOutcome, String> {
    process_import_inner(target, meta, source, entries, app, cfg, prog, None).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_import_owned(
    target: &Target,
    meta: &PackMeta,
    source: &str,
    entries: Vec<ImportEntry>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    sink: &mut (dyn UpgradeFileSink + 'static),
) -> Result<ImportOutcome, String> {
    process_import_inner(target, meta, source, entries, app, cfg, prog, Some(sink)).await
}

#[allow(clippy::too_many_arguments)]
async fn process_import_inner(
    target: &Target,
    meta: &PackMeta,
    source: &str,
    entries: Vec<ImportEntry>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    sink: Option<&mut (dyn UpgradeFileSink + 'static)>,
) -> Result<ImportOutcome, String> {
    let mut sink = sink;
    let instance = Instance::open(target)?;
    prog.ensure_not_cancelled()?;
    let iso = target.isolated;
    let mut items: Vec<Option<RecordItem>> = Vec::with_capacity(entries.len());
    let mut seed_jobs: Vec<Job> = Vec::new();
    let mut used_keys = HashSet::new();
    for entry in entries {
        prog.ensure_not_cancelled()?;
        match entry {
            ImportEntry::Modrinth {
                path,
                downloads,
                size,
                sha1,
                sha512,
            } => {
                let spec = Spec::new(size, sha1, sha512);
                let mut trusted: Vec<String> = Vec::new();
                for url in &downloads {
                    if let Some(clean) = trusted_download_url(url) {
                        if !trusted.contains(&clean) {
                            trusted.push(clean);
                        }
                    }
                }
                let ids = downloads.iter().find_map(|u| mr_ids_from_url(u));
                let (pid, fid) = match ids {
                    Some((p, f)) => (Some(p), Some(f)),
                    None => (None, None),
                };
                let base_key = if let (Some(p), Some(f)) = (&pid, &fid) {
                    format!("modrinth:{p}:{f}")
                } else if let Ok(norm) = validate_relative(&path) {
                    format!("modrinth:path:{norm}")
                } else {
                    format!("modrinth:path:{}", short_hash(&path))
                };
                let official = mr_official_url(pid.as_deref());
                let mut item = RecordItem {
                    key: unique_key(&base_key, &mut used_keys),
                    source: "modrinth".into(),
                    project_id: pid,
                    file_id: fid,
                    relative_path: None,
                    reason: String::new(),
                    retryable: false,
                    official_url: official,
                    downloads: trusted.clone(),
                    size: (spec.size > 0).then_some(spec.size),
                    sha1: spec.sha1.clone(),
                    sha512: spec.sha512.clone(),
                    retry_capable: Some(false),
                    ..Default::default()
                };
                let norm = match validate_relative(&path) {
                    Ok(n) => n,
                    Err(_) => {
                        set_failure(
                            &mut item,
                            "路径不安全，已拒绝".into(),
                            "invalid_path",
                            false,
                            false,
                        );
                        items.push(Some(item));
                        continue;
                    }
                };
                item.relative_path = Some(norm.clone());
                let job_source = if downloads.is_empty() {
                    set_failure(
                        &mut item,
                        "作者未授权分发（无分发授权），需要手动下载".into(),
                        "forbidden",
                        false,
                        false,
                    );
                    None
                } else if trusted.is_empty() {
                    set_failure(
                        &mut item,
                        "下载地址不可信或含签名参数，未发送请求".into(),
                        "untrusted",
                        false,
                        false,
                    );
                    None
                } else {
                    mark_pending(&mut item, true, true);
                    Some(JobSource::Modrinth { downloads: trusted })
                };
                match check_local(target, iso, &norm, &spec) {
                    LocalState::Resolved => items.push(None),
                    LocalState::Conflict => {
                        set_conflict(&mut item);
                        items.push(Some(item));
                    }
                    LocalState::Unsafe => {
                        set_failure(
                            &mut item,
                            "目标路径不安全或包含链接，已拒绝".into(),
                            "invalid_path",
                            false,
                            false,
                        );
                        items.push(Some(item));
                    }
                    LocalState::Missing => {
                        let idx = items.len();
                        items.push(Some(item));
                        if let Some(source_job) = job_source {
                            seed_jobs.push(Job {
                                indices: vec![idx],
                                rel: norm,
                                spec,
                                source: source_job,
                            });
                        }
                    }
                }
            }
            ImportEntry::CurseForge {
                project_id,
                file_id,
                meta,
            } => {
                let pid = project_id.to_string();
                let fid = file_id.to_string();
                let key = unique_key(&format!("curseforge:{pid}:{fid}"), &mut used_keys);
                match meta {
                    Err(e) => {
                        let (reason, kind) = classify_cf_error(&e);
                        let can = project_id > 0 && file_id > 0;
                        let mut item = RecordItem {
                            key,
                            source: "curseforge".into(),
                            project_id: Some(pid),
                            file_id: Some(fid),
                            relative_path: None,
                            reason: String::new(),
                            retryable: false,
                            official_url: None,
                            retry_capable: Some(false),
                            ..Default::default()
                        };
                        set_failure(&mut item, reason, kind, can, can);
                        items.push(Some(item));
                    }
                    Ok(file_meta) => {
                        let mut item = RecordItem {
                            key,
                            source: "curseforge".into(),
                            project_id: Some(pid),
                            file_id: Some(fid),
                            ..Default::default()
                        };
                        let idx = items.len();
                        let resolved =
                            apply_cf_meta(&mut item, file_meta, target, iso, &mut seed_jobs, idx);
                        items.push((!resolved).then_some(item));
                    }
                }
            }
        }
    }
    let total = items.len();
    prog.set_label("下载整合包文件");
    let result = run_plan(
        &instance,
        iso,
        &mut items,
        seed_jobs,
        app,
        cfg,
        prog,
        &mut sink,
    )
    .await;
    prog.ensure_not_cancelled()?;
    let remaining: Vec<RecordItem> = items.into_iter().flatten().collect();
    let mut rec = Record {
        schema: SCHEMA,
        name: target.name.clone(),
        isolated: Some(iso),
        source: source.to_string(),
        pack: meta.pack.clone(),
        pack_version: meta.pack_version.clone(),
        mc: meta.mc.clone(),
        loader: meta.loader.clone(),
        loader_version: meta.loader_version.clone(),
        updated_at: String::new(),
        items: remaining,
    };
    let save_res = persist_with_sink(&instance, &mut rec, reborrow_sink(&mut sink), prog);
    match (result, save_res) {
        (Ok(()), Ok(())) => {
            let missing: Vec<Item> = rec.items.iter().map(item_from_record).collect();
            let missing_lines: Vec<String> = rec.items.iter().map(display_line).collect();
            let ok = total.saturating_sub(rec.items.len());
            Ok(ImportOutcome {
                total,
                ok,
                missing,
                missing_lines,
            })
        }
        (Ok(()), Err(e)) => Err(e),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(se)) => Err(format!("{e}；写入缺件记录失败：{se}")),
    }
}

pub(crate) async fn retry(
    target: &Target,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
) -> Result<Vec<Item>, String> {
    let threads = cfg.download_threads as usize;
    retry_with_lookup(target, app, cfg, prog, move |ids| async move {
        lookup_cf_meta(ids, threads).await
    })
    .await
}

async fn retry_with_lookup<F, Fut>(
    target: &Target,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    lookup: F,
) -> Result<Vec<Item>, String>
where
    F: FnOnce(Vec<(u64, u64)>) -> Fut,
    Fut: Future<Output = Vec<((u64, u64), Result<FileMeta, String>)>>,
{
    let instance = Instance::open(target)?;
    prog.ensure_not_cancelled()?;
    let Some(mut rec) = read_record(target)? else {
        return Ok(Vec::new());
    };
    let _report = prog.keep_reporting(Some(app.clone()), "install-progress");
    detect_record(target, &mut rec)?;
    persist(&instance, &mut rec)?;
    let iso = rec.isolated.unwrap_or(target.isolated);
    let header = rec.clone();
    if prog.cancelled() {
        return Err("已取消".into());
    }
    let mut items: Vec<Option<RecordItem>> = std::mem::take(&mut rec.items)
        .into_iter()
        .map(Some)
        .collect();
    let mut seed_jobs: Vec<Job> = Vec::new();
    let mut cf_candidates: Vec<(usize, (u64, u64))> = Vec::new();
    for (idx, slot) in items.iter().enumerate() {
        let Some(item) = slot.as_ref() else {
            continue;
        };
        if !item.retryable || !capable(item) {
            continue;
        }
        if matches!(
            item.reason_kind.as_deref(),
            Some("forbidden" | "untrusted" | "invalid_path" | "conflict")
        ) {
            continue;
        }
        if item.reason.contains("未授权分发")
            || item.reason.contains("不可信")
            || item.reason.contains("无可信")
            || item.reason.contains("路径不安全")
            || item.reason.contains("非法路径")
            || item.reason.contains("冲突")
        {
            continue;
        }
        match item.source.as_str() {
            "modrinth" => {
                let Some(rel) = item.relative_path.clone() else {
                    continue;
                };
                let mut downloads = Vec::new();
                for url in &item.downloads {
                    if let Some(clean) = trusted_download_url(url) {
                        if !downloads.contains(&clean) {
                            downloads.push(clean);
                        }
                    }
                }
                if downloads.is_empty() {
                    continue;
                }
                let spec = spec_from_item(item);
                seed_jobs.push(Job {
                    indices: vec![idx],
                    rel,
                    spec,
                    source: JobSource::Modrinth { downloads },
                });
            }
            "curseforge" => {
                if let Some(ids) = parse_cf_ids(item) {
                    cf_candidates.push((idx, ids));
                }
            }
            _ => {}
        }
    }
    if !cf_candidates.is_empty() {
        if prog.cancelled() {
            let remaining: Vec<RecordItem> = items.into_iter().flatten().collect();
            let mut out_rec = make_record(target, iso, &header, remaining);
            return match persist(&instance, &mut out_rec) {
                Ok(()) => Err("已取消".into()),
                Err(se) => Err(format!("已取消；写入缺件记录失败：{se}")),
            };
        }
        let ids: Vec<(u64, u64)> = cf_candidates.iter().map(|(_, id)| *id).collect();
        let results = cancellable(prog, lookup(ids)).await?;
        instance.check()?;
        let mut map: HashMap<(u64, u64), Result<FileMeta, String>> = results.into_iter().collect();
        for (idx, id) in cf_candidates {
            let res = map.remove(&id);
            let mut resolved = false;
            if let Some(item) = items.get_mut(idx).and_then(|slot| slot.as_mut()) {
                match res {
                    Some(Ok(meta)) => {
                        resolved = apply_cf_meta(item, meta, target, iso, &mut seed_jobs, idx);
                    }
                    Some(Err(e)) => {
                        let (reason, kind) = classify_cf_error(&e);
                        set_failure(item, reason, kind, true, true);
                    }
                    None => {
                        set_failure(
                            item,
                            "CurseForge 查询网络错误，可稍后重试".into(),
                            "network",
                            true,
                            true,
                        );
                    }
                }
            }
            if resolved {
                items[idx] = None;
            }
        }
    }
    if prog.cancelled() {
        let remaining: Vec<RecordItem> = items.into_iter().flatten().collect();
        let mut out_rec = make_record(target, iso, &header, remaining);
        return match persist(&instance, &mut out_rec) {
            Ok(()) => Err("已取消".into()),
            Err(se) => Err(format!("已取消；写入缺件记录失败：{se}")),
        };
    }
    prog.set_label("重试缺失文件");
    let mut no_sink: Option<&mut (dyn UpgradeFileSink + 'static)> = None;
    let result = run_plan(&instance, iso, &mut items, seed_jobs, app, cfg, prog, &mut no_sink).await;
    let remaining: Vec<RecordItem> = items.into_iter().flatten().collect();
    let mut out_rec = make_record(target, iso, &header, remaining);
    let save_res = persist(&instance, &mut out_rec);
    match (result, save_res) {
        (Ok(()), Ok(())) => Ok(out_rec.items.iter().map(item_from_record).collect()),
        (Ok(()), Err(se)) => Err(se),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(se)) => Err(format!("{e}；写入缺件记录失败：{se}")),
    }
}

fn apply_cf_meta(
    item: &mut RecordItem,
    meta: FileMeta,
    target: &Target,
    iso: bool,
    seed_jobs: &mut Vec<Job>,
    idx: usize,
) -> bool {
    let file_name = super::sanitize_file_name(&meta.file_name);
    let spec = Spec::new(
        meta.size,
        (!meta.sha1.trim().is_empty()).then(|| meta.sha1.trim().to_string()),
        None,
    );
    let pid = item.project_id.clone();
    item.file_name = (!file_name.is_empty()).then(|| file_name.clone());
    item.class_id = Some(meta.class_id);
    item.sha1 = spec.sha1.clone();
    item.sha512 = None;
    item.size = (spec.size > 0).then_some(spec.size);
    item.official_url = cf_official_url(pid.as_deref(), Some(meta.class_id));
    if file_name.is_empty() {
        set_failure(
            item,
            "文件名无效，未发送请求".into(),
            "invalid_path",
            false,
            false,
        );
        return false;
    }
    let rel_candidate = format!("{}/{}", super::cf_subdir(meta.class_id), file_name);
    let norm = match validate_relative(&rel_candidate) {
        Ok(n) => n,
        Err(_) => {
            item.relative_path = None;
            set_failure(
                item,
                "文件名无效或路径不安全，未发送请求".into(),
                "invalid_path",
                false,
                false,
            );
            return false;
        }
    };
    item.relative_path = Some(norm.clone());
    let url = match (meta.url, meta.url_error) {
        (_, Some(e)) => {
            let (reason, kind) = classify_cf_error(&e);
            set_failure(item, reason, kind, true, true);
            None
        }
        (Some(raw), None) if !raw.trim().is_empty() => {
            if let Some(clean) = trusted_download_url(&raw) {
                mark_pending(item, true, true);
                Some(clean)
            } else {
                set_failure(
                    item,
                    "下载地址不可信或含签名参数，未发送请求".into(),
                    "untrusted",
                    false,
                    false,
                );
                None
            }
        }
        _ => {
            set_failure(
                item,
                "作者未授权分发（无分发授权），需要手动下载".into(),
                "forbidden",
                false,
                false,
            );
            None
        }
    };
    match check_local(target, iso, &norm, &spec) {
        LocalState::Resolved => true,
        LocalState::Conflict => {
            set_conflict(item);
            false
        }
        LocalState::Unsafe => {
            set_failure(
                item,
                "目标路径不安全或包含链接，已拒绝".into(),
                "invalid_path",
                false,
                false,
            );
            false
        }
        LocalState::Missing => {
            let Some(clean_url) = url else {
                return false;
            };
            seed_jobs.push(Job {
                indices: vec![idx],
                rel: norm,
                spec,
                source: JobSource::CurseForge { url: clean_url },
            });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn staged_handle_denies_in_place_writes() {
        let dir = std::env::temp_dir().join(format!("glaze-g10-share-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("file.jar");
        fs::write(&path, b"verified").unwrap();
        let handle = open_staged_file(&path).unwrap();
        assert!(fs::write(&path, b"tampered").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"verified");
        drop(handle);
        fs::write(&path, b"changed!").unwrap();
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    use sha1::{Digest, Sha1};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn root(tag: &str) -> PathBuf {
        crate::util::temp_test_dir(&format!("g03-{tag}-{}", uuid::Uuid::new_v4()))
    }

    fn sha(data: &[u8]) -> String {
        format!("{:x}", Sha1::digest(data))
    }

    fn make_target(game_root: &Path, name: &str, isolated: bool) -> Target {
        let target = Target {
            game_root: game_root.to_path_buf(),
            name: name.to_string(),
            isolated,
        };
        // 建出实例与元数据目录（不覆盖已有文件）
        let meta = game_root.join("versions").join(name).join("glaze");
        fs::create_dir_all(meta).unwrap();
        target
    }

    type Routes = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;
    type LookupOut = Vec<((u64, u64), Result<FileMeta, String>)>;

    async fn spawn_server(routes: Routes) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                let hits = hits2.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut req = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&req);
                    let path = text
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    hits.fetch_add(1, Ordering::Relaxed);
                    if path.starts_with("/slow") {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                    let entry = routes.lock().unwrap().get(&path).cloned();
                    let (status, body) = entry.unwrap_or((404, Vec::new()));
                    let head = format!(
                        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        if status == 200 { "OK" } else { "Not Found" },
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.flush().await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn set_route(routes: &Routes, path: &str, status: u16, body: &[u8]) {
        routes
            .lock()
            .unwrap()
            .insert(path.to_string(), (status, body.to_vec()));
    }

    fn cfg(engine: &str) -> Settings {
        Settings {
            download_engine: engine.into(),
            download_threads: 2,
            ..Settings::default()
        }
    }

    fn meta() -> PackMeta {
        PackMeta {
            pack: "Test Pack".into(),
            pack_version: "1.0".into(),
            mc: "1.21.1".into(),
            loader: "Fabric".into(),
            loader_version: "0.16".into(),
        }
    }

    fn save_item(target: &Target, iso: bool, items: Vec<RecordItem>) -> Record {
        let mut rec = Record {
            schema: SCHEMA,
            name: target.name.clone(),
            isolated: Some(iso),
            source: "modrinth".into(),
            items,
            ..Default::default()
        };
        save_record(target, &mut rec).unwrap();
        rec
    }

    fn mr_item(key: &str, rel: &str, url: &str, body: &[u8]) -> RecordItem {
        let spec = Spec::new(body.len() as u64, Some(sha(body)), None);
        RecordItem {
            key: key.into(),
            source: "modrinth".into(),
            relative_path: Some(rel.into()),
            downloads: vec![url.into()],
            size: Some(body.len() as u64),
            sha1: Some(sha(body)),
            retry_capable: Some(true),
            reason: "下载源不存在（HTTP 404），可稍后重试".into(),
            reason_kind: Some("not_found".into()),
            base_reason: Some("下载源不存在（HTTP 404），可稍后重试".into()),
            base_kind: Some("not_found".into()),
            retryable: true,
            ..Default::default()
        }
        .tap_spec(&spec)
    }

    trait TapSpec {
        fn tap_spec(self, spec: &Spec) -> Self;
    }
    impl TapSpec for RecordItem {
        fn tap_spec(mut self, spec: &Spec) -> Self {
            self.size = (spec.size > 0).then_some(spec.size);
            self.sha1 = spec.sha1.clone();
            self.sha512 = spec.sha512.clone();
            self
        }
    }

    #[tokio::test]
    async fn mr_import_mixed_404_success_retry_and_recheck_clear_both_engines() {
        for engine in ["v2", "v1"] {
            let dir = root(&format!("mr-{engine}"));
            let target = make_target(&dir, "Pack", true);
            let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
            let good = b"good".to_vec();
            set_route(&routes, "/ok", 200, &good);
            set_route(&routes, "/missing", 404, b"");
            let (base, hits) = spawn_server(routes.clone()).await;
            let entries = vec![
                ImportEntry::Modrinth {
                    path: "mods/a.jar".into(),
                    downloads: vec![format!("{base}/ok")],
                    size: good.len() as u64,
                    sha1: Some(sha(&good)),
                    sha512: None,
                },
                ImportEntry::Modrinth {
                    path: "mods/b.jar".into(),
                    downloads: vec![format!("{base}/missing")],
                    size: good.len() as u64,
                    sha1: Some(sha(&good)),
                    sha512: None,
                },
                ImportEntry::Modrinth {
                    path: "mods/c.jar".into(),
                    downloads: vec![],
                    size: 1,
                    sha1: Some(sha(b"x")),
                    sha512: None,
                },
                ImportEntry::Modrinth {
                    path: "../evil.jar".into(),
                    downloads: vec![format!("{base}/ok")],
                    size: good.len() as u64,
                    sha1: Some(sha(&good)),
                    sha512: None,
                },
            ];
            let app = Emitter::new(|_, _| {});
            let prog = Progress::new("测试");
            let outcome = process_import(
                &target,
                &meta(),
                "modrinth",
                entries,
                &app,
                &cfg(engine),
                &prog,
            )
            .await
            .unwrap();
            assert_eq!(outcome.total, 4);
            assert_eq!(outcome.ok, 1);
            assert_eq!(outcome.missing_lines.len(), 3);
            let dest_a = dir.join("versions/Pack/mods/a.jar");
            assert_eq!(fs::read(&dest_a).unwrap(), good);
            assert!(!dir.join("versions/evil.jar").exists());
            assert!(!dir.join("evil.jar").exists());
            let loaded = load(&target).unwrap();
            assert_eq!(loaded.len(), 3);
            let b = loaded
                .iter()
                .find(|i| i.relative_path.as_deref() == Some("mods/b.jar"))
                .unwrap();
            assert!(b.retryable);
            assert!(b.reason.contains("404"));
            let c = loaded
                .iter()
                .find(|i| i.relative_path.as_deref() == Some("mods/c.jar"))
                .unwrap();
            assert!(!c.retryable);
            assert!(c.reason.contains("未授权"));
            let bad = loaded
                .iter()
                .find(|i| i.source == "modrinth" && i.relative_path.is_none())
                .unwrap();
            assert!(!bad.retryable);
            assert!(bad.reason.contains("路径不安全"));
            let json_text =
                fs::read_to_string(dir.join("versions/Pack/glaze/missing-files.json")).unwrap();
            assert!(!json_text.contains(&dir.to_string_lossy().to_string()));
            assert!(!json_text.contains("../evil"));

            // 服务恢复后重试：只重试可下载项，禁分发与非法路径仍保留
            set_route(&routes, "/missing", 200, &good);
            let hits_before = hits.load(Ordering::Relaxed);
            let remaining = retry(&target, &app, &cfg(engine), &Progress::new("测试"))
                .await
                .unwrap();
            assert_eq!(remaining.len(), 2);
            assert!(remaining.iter().all(|i| !i.retryable));
            assert_eq!(
                fs::read(dir.join("versions/Pack/mods/b.jar")).unwrap(),
                good
            );
            assert!(hits.load(Ordering::Relaxed) > hits_before);
            assert_eq!(load(&target).unwrap().len(), 2);
            assert!(dir.join("versions/Pack/glaze/missing-files.txt").exists());
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn cf_import_mixed_404_and_success_both_engines() {
        for engine in ["v2", "v1"] {
            let dir = root(&format!("cf-mixed-{engine}"));
            let target = make_target(&dir, "Pack", true);
            let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
            let good = b"good".to_vec();
            set_route(&routes, "/ok", 200, &good);
            set_route(&routes, "/missing", 404, b"");
            let (base, _) = spawn_server(routes.clone()).await;
            let entries = vec![
                ImportEntry::CurseForge {
                    project_id: 10,
                    file_id: 1,
                    meta: Ok(FileMeta {
                        file_name: "ok.jar".into(),
                        sha1: sha(&good),
                        url: Some(format!("{base}/ok")),
                        size: good.len() as u64,
                        url_error: None,
                        class_id: 6,
                    }),
                },
                ImportEntry::CurseForge {
                    project_id: 11,
                    file_id: 2,
                    meta: Ok(FileMeta {
                        file_name: "missing.jar".into(),
                        sha1: sha(&good),
                        url: Some(format!("{base}/missing")),
                        size: good.len() as u64,
                        url_error: None,
                        class_id: 6,
                    }),
                },
            ];
            let outcome = process_import(
                &target,
                &meta(),
                "curseforge",
                entries,
                &Emitter::new(|_, _| {}),
                &cfg(engine),
                &Progress::new("测试"),
            )
            .await
            .unwrap();
            assert_eq!(outcome.total, 2);
            assert_eq!(outcome.ok, 1);
            assert_eq!(outcome.missing_lines.len(), 1);
            assert_eq!(
                fs::read(dir.join("versions/Pack/mods/ok.jar")).unwrap(),
                good
            );
            let loaded = load(&target).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].project_id.as_deref(), Some("11"));
            assert_eq!(loaded[0].relative_path.as_deref(), Some("mods/missing.jar"));
            assert!(loaded[0].retryable);
            assert!(loaded[0].reason.contains("404"));
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn retry_clears_record_and_stale_txt_does_not_revive() {
        let dir = root("clear");
        let target = make_target(&dir, "Pack", true);
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        let good = b"good".to_vec();
        set_route(&routes, "/missing", 404, b"");
        let (base, _hits) = spawn_server(routes.clone()).await;
        let outcome = process_import(
            &target,
            &meta(),
            "modrinth",
            vec![ImportEntry::Modrinth {
                path: "mods/b.jar".into(),
                downloads: vec![format!("{base}/missing")],
                size: good.len() as u64,
                sha1: Some(sha(&good)),
                sha512: None,
            }],
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
        )
        .await
        .unwrap();
        assert_eq!(outcome.missing_lines.len(), 1);
        set_route(&routes, "/missing", 200, &good);
        let remaining = retry(
            &target,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
        )
        .await
        .unwrap();
        assert!(remaining.is_empty());
        assert!(load(&target).unwrap().is_empty());
        assert!(!dir.join("versions/Pack/glaze/missing-files.txt").exists());
        // 清零后即使残留旧 TXT 也不复活
        fs::write(
            dir.join("versions/Pack/glaze/missing-files.txt"),
            format!("{TXT_HEADER}\n\nmods/b.jar\n"),
        )
        .unwrap();
        assert!(load(&target).unwrap().is_empty());
        assert!(recheck(&target).unwrap().is_empty());
        assert!(!dir.join("versions/Pack/glaze/missing-files.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_fill_and_conflict_preserves_original() {
        let dir = root("manual");
        let target = make_target(&dir, "Pack", true);
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        let good = b"good".to_vec();
        let (base, hits) = spawn_server(routes.clone()).await;
        let _ = save_item(
            &target,
            true,
            vec![mr_item(
                "modrinth:path:mods/a.jar",
                "mods/a.jar",
                &format!("{base}/ok"),
                &good,
            )],
        );
        let dest = dir.join("versions/Pack/mods/a.jar");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"wrong").unwrap();
        let items = recheck(&target).unwrap();
        assert_eq!(items.len(), 1);
        assert!(!items[0].retryable);
        assert!(items[0].reason.contains("冲突"));
        assert_eq!(fs::read(&dest).unwrap(), b"wrong");
        // 冲突不发请求
        let app = Emitter::new(|_, _| {});
        let err = retry_with_lookup(
            &target,
            &app,
            &cfg("v2"),
            &Progress::new("测试"),
            |_| async { panic!("不应查询 CF") },
        )
        .await
        .unwrap();
        assert_eq!(err.len(), 1);
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(&dest).unwrap(), b"wrong");
        // 手工替换为正确文件后重新检测
        fs::write(&dest, &good).unwrap();
        assert!(recheck(&target).unwrap().is_empty());
        assert!(load(&target).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn target_appearing_during_download_is_conflict_not_overwritten() {
        for engine in ["v2", "v1"] {
            let dir = root(&format!("race-{engine}"));
            let target = make_target(&dir, "Pack", true);
            let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
            let good = b"good".to_vec();
            set_route(&routes, "/slow", 200, &good);
            let (base, _hits) = spawn_server(routes.clone()).await;
            let _ = save_item(
                &target,
                true,
                vec![mr_item(
                    "modrinth:path:mods/a.jar",
                    "mods/a.jar",
                    &format!("{base}/slow"),
                    &good,
                )],
            );
            let dest = dir.join("versions/Pack/mods/a.jar");
            let app = Emitter::new(|_, _| {});
            let cfg = cfg(engine);
            let prog = Progress::new("测试");
            let write_task = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                fs::create_dir_all(dest.parent().unwrap()).unwrap();
                fs::write(&dest, b"appeared").unwrap();
            };
            let retry_task =
                retry_with_lookup(&target, &app, &cfg, &prog, |_| async { LookupOut::new() });
            let (res, _) = tokio::join!(retry_task, write_task);
            let remaining = res.unwrap();
            assert_eq!(remaining.len(), 1);
            assert!(!remaining[0].retryable);
            assert!(remaining[0].reason.contains("冲突"));
            assert_eq!(fs::read(&dest).unwrap(), b"appeared");
            let stage_left = fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".glaze-missing-")
            });
            assert!(!stage_left);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn retry_cancel_keeps_recoverable_list_and_cleans_staging() {
        for engine in ["v2", "v1"] {
            let dir = root(&format!("cancel-{engine}"));
            let target = make_target(&dir, "Pack", true);
            let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
            let good = b"good".to_vec();
            set_route(&routes, "/slow", 200, &good);
            let (base, _hits) = spawn_server(routes.clone()).await;
            let _ = save_item(
                &target,
                true,
                vec![mr_item(
                    "modrinth:path:mods/a.jar",
                    "mods/a.jar",
                    &format!("{base}/slow"),
                    &good,
                )],
            );
            let app = Emitter::new(|_, _| {});
            let cfg = cfg(engine);
            let prog = Progress::new("测试");
            let cancel_prog = prog.clone();
            let timer = async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                cancel_prog.cancel.store(true, Ordering::Relaxed);
            };
            let retry_task =
                retry_with_lookup(&target, &app, &cfg, &prog, |_| async { LookupOut::new() });
            let (res, _) = tokio::join!(retry_task, timer);
            assert!(res.unwrap_err().contains("取消"));
            let loaded = load(&target).unwrap();
            assert_eq!(loaded.len(), 1);
            assert!(loaded[0].retryable);
            let dest = dir.join("versions/Pack/mods/a.jar");
            assert!(!dest.exists());
            {
                let stage_left = fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".glaze-missing-")
                });
                assert!(!stage_left);
            }
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn legacy_txt_paths_unknown_text_and_recheck() {
        let dir = root("legacy");
        let target = make_target(&dir, "Pack", true);
        let txt = dir.join("versions/Pack/glaze/missing-files.txt");
        let unknown1 = "未知说明文字（手动处理）";
        let unknown2 = "（作者未授权分发，需要手动下载）";
        fs::write(
            &txt,
            format!("{TXT_HEADER}\n\nmods/a.jar\n{unknown1}\n{unknown2}\n"),
        )
        .unwrap();
        let loaded = load(&target).unwrap();
        assert_eq!(loaded.len(), 3);
        let path_item = loaded
            .iter()
            .find(|i| i.relative_path.as_deref() == Some("mods/a.jar"))
            .unwrap();
        assert!(!path_item.retryable);
        assert_eq!(path_item.source, "legacy");
        let texts: Vec<&str> = loaded
            .iter()
            .filter(|i| i.relative_path.is_none())
            .map(|i| i.reason.as_str())
            .collect();
        assert!(texts.contains(&unknown1));
        assert!(texts.contains(&unknown2));
        // 旧文本重试不发请求
        let app = Emitter::new(|_, _| {});
        let remaining = retry_with_lookup(
            &target,
            &app,
            &cfg("v2"),
            &Progress::new("测试"),
            |_| async { panic!("旧记录不应查询") },
        )
        .await
        .unwrap();
        assert_eq!(remaining.len(), 3);
        // 本地补齐旧路径
        let dest = dir.join("versions/Pack/mods/a.jar");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"any").unwrap();
        let left = recheck(&target).unwrap();
        assert_eq!(left.len(), 2);
        assert!(left
            .iter()
            .all(|i| i.relative_path.is_none() && !i.retryable));
        let json_text =
            fs::read_to_string(dir.join("versions/Pack/glaze/missing-files.json")).unwrap();
        assert!(json_text.contains("\"schema\": 1"));
        assert!(!json_text.contains("mods/a.jar"));
        assert!(fs::read_to_string(&txt).unwrap().contains(unknown1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn isolated_and_shared_modes_follow_record() {
        let dir = root("modes");
        let target = make_target(&dir, "Pack", true);
        let good = b"good".to_vec();
        let _ = save_item(
            &target,
            true,
            vec![mr_item(
                "modrinth:path:mods/a.jar",
                "mods/a.jar",
                "http://127.0.0.1:1/never",
                &good,
            )],
        );
        // 记录里是共享模式：即便 Target.isolated=true 也按记录恢复
        fs::write(
            dir.join("versions/Pack/glaze/missing-files.json"),
            serde_json::to_string_pretty(&Record {
                schema: 1,
                name: "Pack".into(),
                isolated: Some(false),
                source: "modrinth".into(),
                items: vec![mr_item(
                    "modrinth:path:mods/a.jar",
                    "mods/a.jar",
                    "http://127.0.0.1:1/never",
                    &good,
                )],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let shared_dest = dir.join("mods/a.jar");
        fs::create_dir_all(shared_dest.parent().unwrap()).unwrap();
        fs::write(&shared_dest, &good).unwrap();
        assert!(recheck(&target).unwrap().is_empty());
        assert_eq!(fs::read(&shared_dest).unwrap(), good);
        assert!(!dir.join("versions/Pack/mods/a.jar").exists());

        // 导入时共享模式写到游戏根
        let target2 = make_target(&dir, "SharedPack", false);
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        set_route(&routes, "/ok", 200, &good);
        let (base, _) = spawn_server(routes).await;
        let entries = vec![ImportEntry::Modrinth {
            path: "mods/s.jar".into(),
            downloads: vec![format!("{base}/ok")],
            size: good.len() as u64,
            sha1: Some(sha(&good)),
            sha512: None,
        }];
        let outcome = process_import(
            &target2,
            &meta(),
            "modrinth",
            entries,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
        )
        .await
        .unwrap();
        assert!(outcome.missing.is_empty());
        assert_eq!(fs::read(dir.join("mods/s.jar")).unwrap(), good);
        assert!(!dir.join("versions/SharedPack/mods/s.jar").exists());
        let json_text =
            fs::read_to_string(dir.join("versions/SharedPack/glaze/missing-files.json")).unwrap();
        assert!(json_text.contains("\"isolated\": false"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cf_forbidden_zero_requests_manual_fill_and_requery_restriction() {
        let dir = root("cf-forbidden");
        let target = make_target(&dir, "Pack", true);
        let good = b"good".to_vec();
        let entries = vec![ImportEntry::CurseForge {
            project_id: 238222,
            file_id: 4567,
            meta: Ok(FileMeta {
                file_name: "forbidden.jar".into(),
                sha1: sha(&good),
                url: None,
                size: good.len() as u64,
                url_error: None,
                class_id: 6,
            }),
        }];
        let outcome = process_import(
            &target,
            &meta(),
            "curseforge",
            entries,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
        )
        .await
        .unwrap();
        assert_eq!(outcome.total, 1);
        assert_eq!(outcome.ok, 0);
        let loaded = load(&target).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded[0].relative_path.as_deref(),
            Some("mods/forbidden.jar")
        );
        assert!(!loaded[0].retryable);
        assert!(loaded[0].reason.contains("未授权"));
        assert_eq!(loaded[0].project_id.as_deref(), Some("238222"));
        assert_eq!(loaded[0].file_id.as_deref(), Some("4567"));
        assert_eq!(
            loaded[0].official_url.as_deref(),
            Some("https://www.curseforge.com/minecraft/mc-mods/238222")
        );
        let json_text =
            fs::read_to_string(dir.join("versions/Pack/glaze/missing-files.json")).unwrap();
        assert!(json_text.contains("forbidden.jar"));
        assert!(json_text.contains("\"class_id\": 6"));
        // 禁分发重试零请求（不查询 CF、不下载）
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let remaining = retry_with_lookup(
            &target,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
            move |_| {
                calls2.fetch_add(1, Ordering::Relaxed);
                async { LookupOut::new() }
            },
        )
        .await
        .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        // 手动补齐后重读
        let dest = dir.join("versions/Pack/mods/forbidden.jar");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, &good).unwrap();
        assert!(recheck(&target).unwrap().is_empty());
        assert!(load(&target).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cf_retry_queries_id_and_respects_new_distribution_restriction() {
        // 之前可下载（404）的项，重试时重新查 ID：若现在无直链则不下载
        let dir = root("cf-requery");
        let target = make_target(&dir, "Pack", true);
        let good = b"good".to_vec();
        let _ = save_item(
            &target,
            true,
            vec![RecordItem {
                key: "curseforge:1:2".into(),
                source: "curseforge".into(),
                project_id: Some("1".into()),
                file_id: Some("2".into()),
                relative_path: Some("mods/x.jar".into()),
                reason: "下载源不存在（HTTP 404），可稍后重试".into(),
                reason_kind: Some("not_found".into()),
                base_reason: Some("下载源不存在（HTTP 404），可稍后重试".into()),
                base_kind: Some("not_found".into()),
                retryable: true,
                retry_capable: Some(true),
                size: Some(good.len() as u64),
                sha1: Some(sha(&good)),
                file_name: Some("x.jar".into()),
                class_id: Some(6),
                ..Default::default()
            }],
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let good2 = good.clone();
        let remaining = retry_with_lookup(
            &target,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
            move |ids| {
                calls2.fetch_add(1, Ordering::Relaxed);
                assert_eq!(ids, vec![(1, 2)]);
                let body = good2.clone();
                async move {
                    LookupOut::from([(
                        (1, 2),
                        Ok::<FileMeta, String>(FileMeta {
                            file_name: "x.jar".into(),
                            sha1: sha(&body),
                            url: None,
                            size: body.len() as u64,
                            url_error: None,
                            class_id: 6,
                        }),
                    )])
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(remaining.len(), 1);
        assert!(!remaining[0].retryable);
        assert!(remaining[0].reason.contains("未授权"));
        assert!(!dir.join("versions/Pack/mods/x.jar").exists());

        // 现在有直链：重新查 ID 后下载成功
        let dir2 = root("cf-download");
        let target2 = make_target(&dir2, "Pack", true);
        let _ = save_item(
            &target2,
            true,
            vec![RecordItem {
                key: "curseforge:1:2".into(),
                source: "curseforge".into(),
                project_id: Some("1".into()),
                file_id: Some("2".into()),
                relative_path: Some("mods/x.jar".into()),
                reason: "下载源不存在（HTTP 404），可稍后重试".into(),
                reason_kind: Some("not_found".into()),
                retryable: true,
                retry_capable: Some(true),
                size: Some(good.len() as u64),
                sha1: Some(sha(&good)),
                ..Default::default()
            }],
        );
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        set_route(&routes, "/ok", 200, &good);
        let (base, _) = spawn_server(routes).await;
        let url = format!("{base}/ok");
        let body = good.clone();
        let remaining = retry_with_lookup(
            &target2,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
            move |_| {
                let url = url.clone();
                let body = body.clone();
                async move {
                    LookupOut::from([(
                        (1, 2),
                        Ok::<FileMeta, String>(FileMeta {
                            file_name: "x.jar".into(),
                            sha1: sha(&body),
                            url: Some(url),
                            size: body.len() as u64,
                            url_error: None,
                            class_id: 6,
                        }),
                    )])
                }
            },
        )
        .await
        .unwrap();
        assert!(remaining.is_empty());
        assert_eq!(
            fs::read(dir2.join("versions/Pack/mods/x.jar")).unwrap(),
            good
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn signed_url_is_not_requested_or_persisted() {
        let dir = root("signed");
        let target = make_target(&dir, "Pack", true);
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        let good = b"good".to_vec();
        set_route(&routes, "/ok", 200, &good);
        let (base, hits) = spawn_server(routes).await;
        let outcome = process_import(
            &target,
            &meta(),
            "modrinth",
            vec![ImportEntry::Modrinth {
                path: "mods/signed.jar".into(),
                downloads: vec![format!("{base}/ok?token=secret")],
                size: good.len() as u64,
                sha1: Some(sha(&good)),
                sha512: None,
            }],
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
        )
        .await
        .unwrap();
        assert_eq!(outcome.ok, 0);
        assert_eq!(outcome.missing_lines.len(), 1);
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        let json_text =
            fs::read_to_string(dir.join("versions/Pack/glaze/missing-files.json")).unwrap();
        assert!(!json_text.contains("token=secret"));
        assert!(!json_text.contains(&format!("{base}/ok")));
        let loaded = load(&target).unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(!loaded[0].retryable);
        assert!(loaded[0].reason.contains("不可信"));
        let remaining = retry_with_lookup(
            &target,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::new("测试"),
            |_| async { LookupOut::new() },
        )
        .await
        .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        assert!(!dir.join("versions/Pack/mods/signed.jar").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mr_ids_and_trusted_urls_strict() {
        assert_eq!(
            mr_ids_from_url("https://cdn.modrinth.com/data/AbC123xy/versions/V1de456z/mod.jar"),
            Some(("AbC123xy".into(), "V1de456z".into()))
        );
        assert!(
            mr_ids_from_url("https://evil.example/data/AbC123xy/versions/V1de456z/mod.jar")
                .is_none()
        );
        assert!(mr_ids_from_url(
            "https://cdn.modrinth.com/data/AbC123xy/versions/V1de456z/mod.jar?sig=secret"
        )
        .is_none());
        assert!(
            mr_ids_from_url("https://cdn.modrinth.com/data/../versions/V1de456z/mod.jar").is_none()
        );
        assert_eq!(
            mr_official_url(Some("AbC123xy")),
            Some("https://modrinth.com/project/AbC123xy".into())
        );
        assert!(mr_official_url(Some("bad/id")).is_none());
        assert!(trusted_download_url("http://127.0.0.1:9/a.jar").is_some());
        assert!(trusted_download_url("https://cdn.modrinth.com/a.jar?token=x").is_none());
        assert!(trusted_download_url("file:///C:/secret.jar").is_none());
        assert!(trusted_download_url("https://user:pass@example.com/a.jar").is_none());
        assert!(is_trusted_official_url(
            "https://www.curseforge.com/minecraft/mc-mods/238222"
        ));
        assert!(!is_trusted_official_url(
            "https://www.curseforge.com/minecraft/mc-mods/238222?x=1"
        ));
        assert!(!is_trusted_official_url(
            "https://evil.curseforge.com/minecraft/mc-mods/238222"
        ));
    }

    #[test]
    fn damaged_record_and_write_failures_are_explicit_errors() {
        let dir = root("errors");
        let target = make_target(&dir, "Pack", true);
        let json = dir.join("versions/Pack/glaze/missing-files.json");
        fs::write(&json, "{broken").unwrap();
        assert!(load(&target).unwrap_err().contains("损坏"));
        assert!(recheck(&target).unwrap_err().contains("损坏"));
        fs::write(&json, r#"{"schema":2,"items":[]}"#).unwrap();
        assert!(load(&target).unwrap_err().contains("版本"));
        fs::remove_file(&json).unwrap();
        // 写入失败：把游戏根指向一个普通文件，创建记录目录必然失败
        let blocker = dir.join("not-a-dir");
        fs::write(&blocker, b"x").unwrap();
        let bad_target = Target {
            game_root: blocker,
            name: "Pack".into(),
            isolated: true,
        };
        let mut rec = Record {
            schema: 1,
            isolated: Some(true),
            items: vec![],
            ..Default::default()
        };
        let err = save_record(&bad_target, &mut rec).unwrap_err();
        assert!(err.contains("失败") || err.contains("目录") || err.contains("路径"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    fn create_test_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:GLAZE_TEST_LINK -Target $env:GLAZE_TEST_TARGET | Out-Null"])
            .env("GLAZE_TEST_LINK", link)
            .env("GLAZE_TEST_TARGET", target)
            .status()
            .expect("创建测试联接点");
        assert!(status.success(), "创建测试联接点失败：{link:?}");
        assert!(fs::symlink_metadata(link).is_ok());
    }

    #[test]
    fn refused_paths_and_symlink_escape_are_rejected() {
        for rel in [
            "GLAZE/missing-files.json",
            "Versions/Other/mods/test.jar",
            "VERSIO~1/Pack/test.jar",
            "mods/com¹.txt",
            "C:/evil.jar",
            "/abs.jar",
            "\\\\server\\share\\evil.jar",
            "mods/../../evil.jar",
            "mods/con.jar",
            "mods/aux.txt",
            "mods/trailing.",
            "mods/trailing ",
            "mods/a?b.jar",
            "mods/a:b.jar",
        ] {
            assert!(validate_relative(rel).is_err(), "{rel} should be rejected");
        }
        assert_eq!(validate_relative("mods\\ok.jar").unwrap(), "mods/ok.jar");
        let dir = root("links");
        let target = make_target(&dir, "Pack", true);
        assert!(resolve_dest(&target, false, "versions/Other/glaze/missing-files.json").is_err());
        #[cfg(windows)]
        {
            let outside = dir.join("outside");
            fs::create_dir_all(&outside).unwrap();
            let mods = dir.join("versions/Pack/mods");
            fs::create_dir_all(mods.parent().unwrap()).unwrap();
            create_test_junction(&mods, &outside);
            assert!(resolve_dest(&target, true, "mods/evil.jar").is_err());
            fs::remove_dir(&mods).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, dir.join("versions/Pack/mods")).unwrap();
            assert!(resolve_dest(&target, true, "mods/evil.jar").is_err());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cf_metadata_error_reasons_distinguish_network_and_unauthorized() {
        assert_eq!(classify_cf_error("连接超时").1, "network");
        assert_eq!(classify_cf_error("401 Unauthorized").1, "unauthorized");
        assert!(classify_cf_error("401 Unauthorized").0.contains("无授权"));
        assert!(classify_cf_error("400").0.contains("网络"));
        assert_eq!(classify_cf_error("404 not found").1, "not_found");
        assert!(classify_cf_error("404").0.contains("404"));
        assert_eq!(classify_download_error("HTTP 404 Not Found").1, "not_found");
        assert!(classify_download_error("HTTP 404 Not Found")
            .0
            .contains("404"));
    }

    #[tokio::test]
    async fn mr_local_match_invalid_digest_and_duplicates_do_not_fetch() {
        let dir = root("mr-bounds");
        let target = make_target(&dir, "Pack", true);
        let mods = dir.join("versions/Pack/mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join("manual.jar"), b"good").unwrap();
        fs::write(mods.join("bad.jar"), b"abcd").unwrap();
        let (base, hits) = spawn_server(Arc::new(Mutex::new(HashMap::new()))).await;
        let entry = |name: &str, digest: Option<String>, manual: bool| ImportEntry::Modrinth {
            path: format!("mods/{name}.jar"),
            size: 4,
            sha1: digest,
            sha512: None,
            downloads: if manual {
                Vec::new()
            } else {
                vec![format!("{base}/file")]
            },
        };
        let entries = vec![
            entry("manual", Some(sha(b"good")), true),
            entry("bad", Some("invalid".into()), false),
            entry("dup", Some(sha(b"aaaa")), false),
            entry(
                if cfg!(windows) { "DUP" } else { "dup" },
                Some(sha(b"bbbb")),
                false,
            ),
            entry("no-hash", None, false),
            entry("no-hash", None, false),
        ];
        let outcome = process_import(
            &target,
            &meta(),
            "modrinth",
            entries,
            &Emitter::new(|_, _| {}),
            &cfg("v2"),
            &Progress::default(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.ok, 1);
        assert_eq!(outcome.missing.len(), 5);
        assert!(outcome.missing.iter().all(|it| !it.retryable));
        assert_eq!(recheck(&target).unwrap().len(), 5);
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(mods.join("bad.jar")).unwrap(), b"abcd");
        assert!(!mods.join("dup.jar").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cf_metadata_cancel_preserves_retry_after_auth_and_transport_error() {
        let dir = root("cf-cancel");
        let target = make_target(&dir, "Pack", true);
        let app = Emitter::new(|_, _| {});
        let cfg = cfg("v2");
        let entries = vec![
            ImportEntry::CurseForge {
                project_id: 10,
                file_id: 1,
                meta: Err("401 Unauthorized".into()),
            },
            ImportEntry::CurseForge {
                project_id: 20,
                file_id: 2,
                meta: Ok(FileMeta {
                    file_name: "known.jar".into(),
                    class_id: 6,
                    url: None,
                    url_error: Some("HTTP 429".into()),
                    size: 4,
                    sha1: sha(b"good"),
                }),
            },
        ];
        let outcome = process_import(
            &target,
            &meta(),
            "curseforge",
            entries,
            &app,
            &cfg,
            &Progress::default(),
        )
        .await
        .unwrap();
        assert!(outcome
            .missing
            .iter()
            .all(|i| i.retryable && i.official_url.is_some()));
        assert_eq!(
            outcome.missing[1].relative_path.as_deref(),
            Some("mods/known.jar")
        );
        let prog = Progress::default();
        let cancel = prog.cancel.clone();
        let task = retry_with_lookup(&target, &app, &cfg, &prog, |ids| async move {
            assert_eq!(ids, vec![(10, 1), (20, 2)]);
            cancel.store(true, Ordering::Relaxed);
            std::future::pending::<LookupOut>().await
        });
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap();
        assert!(result.unwrap_err().contains("取消"));
        assert!(load(&target).unwrap().iter().all(|i| i.retryable));
        let remaining = retry_with_lookup(
            &target,
            &app,
            &cfg,
            &Progress::default(),
            |ids| async move {
                ids.into_iter()
                    .map(|id| {
                        (
                            id,
                            Ok(FileMeta {
                                file_name: "known.jar".into(),
                                class_id: 6,
                                url: None,
                                url_error: None,
                                size: 4,
                                sha1: sha(b"good"),
                            }),
                        )
                    })
                    .collect()
            },
        )
        .await
        .unwrap();
        assert!(remaining
            .iter()
            .all(|i| !i.retryable && i.reason.contains("未授权分发")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn detached_or_replaced_instance_cannot_publish_or_persist() {
        for replace in [false, true] {
            let dir = root("replaced");
            let target = make_target(&dir, "Pack", true);
            let original = dir.join("versions/Pack");
            let entry = ImportEntry::CurseForge {
                project_id: 1,
                file_id: 2,
                meta: Err("HTTP 404".into()),
            };
            let app = Emitter::new(|_, _| {});
            let cfg = cfg("v1");
            process_import(
                &target,
                &meta(),
                "curseforge",
                vec![entry],
                &app,
                &cfg,
                &Progress::default(),
            )
            .await
            .unwrap();
            let result = retry_with_lookup(&target, &app, &cfg, &Progress::default(), |_| async {
                fs::rename(&original, dir.join("versions/Old")).unwrap();
                if replace {
                    fs::create_dir(&original).unwrap();
                }
                vec![(
                    (1, 2),
                    Ok(FileMeta {
                        file_name: "new.jar".into(),
                        size: 4,
                        sha1: sha(b"good"),
                        class_id: 6,
                        url: Some("http://127.0.0.1:1/never".into()),
                        url_error: None,
                    }),
                )]
            })
            .await;
            assert!(result.is_err());
            assert_eq!(original.exists(), replace);
            assert!(!original.join("glaze").exists());
            assert!(!original.join("mods").exists());
            assert!(dir.join("versions/Old/glaze/missing-files.json").exists());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn record_leaf_links_and_directories_are_rejected() {
        let dir = root("manifest-links");
        let target = make_target(&dir, "Pack", true);
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        for leaf in ["missing-files.json", "missing-files.txt"] {
            let path = dir.join("versions/Pack/glaze").join(leaf);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            #[cfg(windows)]
            create_test_junction(&path, &outside);
            assert!(load(&target).is_err());
            assert!(recheck(&target).is_err());
            assert!(save_record(&target, &mut Record::default()).is_err());
            #[cfg(windows)]
            fs::remove_dir(&path).unwrap();
            #[cfg(unix)]
            fs::remove_file(&path).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
