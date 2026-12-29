//! G12 只读检查适配：实例环境配置快照、加载器证据与 Mod 元数据解析。
//!
//! 严格只读、离线，不执行 Java，不写任何文件。

use sha2::{Digest, Sha256};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::Error;
use crate::instance::InstanceSettings;
use crate::mc::install::cloning::{self, DirErr, FileSnap};
use crate::mc::install::safe_fs::{local_dir_pins, same_path, sanitize_text, validate_segment};
use crate::mc::launch;
use crate::mc::manifest;
use crate::mc::model::*;
use crate::net::Progress;
use crate::settings::Settings;

const MAX_OVERRIDE: u64 = 64 * 1024;
const MAX_VERSION_DEPTH: usize = 128;
const MAX_VERSION_JSON: u64 = 16 * 1024 * 1024;
const MAX_INSTALL_MANIFEST: u64 = 16 * 1024 * 1024;
const MAX_META_FILE: u64 = 2 * 1024 * 1024;
const MAX_META_JAR: u64 = 8 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 65_536;

// ---------------------------------------------------------------------------
// 公共数据结构
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BisectProvideDecl {
    pub(super) id: String,
    pub(super) version: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BisectCmpOp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BisectRange {
    Any,
    Preds(Vec<(BisectCmpOp, Vec<u64>)>),
    Maven {
        low: Option<(Vec<u64>, bool)>,
        high: Option<(Vec<u64>, bool)>,
    },
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BisectDepDecl {
    pub(super) id: String,
    pub(super) range: BisectRange,
    pub(super) conditional: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BisectModDecl {
    pub(super) id: String,
    pub(super) version: Option<String>,
    pub(super) provides: Vec<BisectProvideDecl>,
    pub(super) depends: Vec<BisectDepDecl>,
    pub(super) nested: bool,
    pub(super) uncertain: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BisectFileMeta {
    pub(super) decls: Vec<BisectModDecl>,
    pub(super) cross_format_issue: Option<String>,
    /// 实际选用的元数据来源格式（例如 Fabric / Forge / mcmod.info）。
    pub(super) formats: Vec<String>,
    /// 仅由旧版 mcmod.info 提供元数据：依赖声明不完整，G12 拒绝执行。
    pub(super) legacy_mcmod: bool,
}

/// 实际启动会使用的有效窗口配置（全局配置严格读取 + 实例覆盖合并）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BisectWindow {
    pub(super) window_mode: String,
    pub(super) width: u32,
    pub(super) height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BisectVerdict {
    Match,
    Mismatch,
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BisectLoaderEvidence {
    pub(super) mc: Option<String>,
    pub(super) loader: Option<String>,
    pub(super) loader_version: Option<String>,
    pub(super) reliable: bool,
    pub(super) issues: Vec<String>,
}

// ---------------------------------------------------------------------------
// 内部路径与读取辅助
// ---------------------------------------------------------------------------

fn dir_err_message(err: DirErr) -> String {
    match err {
        DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
    }
}

fn validate_rel_path(rel: &str) -> Result<String, String> {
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
        validate_segment(seg)?;
        out.push(seg);
    }
    Ok(out.join("/"))
}

fn join_rel(root: &Path, rel: &str) -> PathBuf {
    cloning::rel_to_path(root, rel)
}

fn inspect_rel_exists(
    root_path: &Path,
    root_canonical: &Path,
    rel: &str,
) -> Result<bool, String> {
    let rel = validate_rel_path(rel)?;
    let segs: Vec<&str> = rel.split('/').collect();
    let mut current = root_path.to_path_buf();
    let mut prefix = String::new();
    for seg in &segs[..segs.len().saturating_sub(1)] {
        let seg = *seg;
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                    return Err("路径包含符号链接或联接点".into());
                }
                if !meta.is_dir() {
                    return Err("路径中间项不是目录".into());
                }
                let (handle, _id, canonical) =
                    cloning::open_plain_dir_locked(&current, "路径目录")
                        .map_err(dir_err_message)?;
                drop(handle);
                let expected = cloning::canonical_child(root_canonical, &prefix);
                if !same_path(&canonical, &expected) {
                    return Err("路径解析超出游戏根目录或存在别名".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("检查路径失败：{e}")),
        }
    }
    let Some(last) = segs.last().copied() else {
        return Err("路径为空".into());
    };
    let target = current.join(last);
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                return Err("目标路径是符号链接、联接点或重解析点".into());
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("检查目标路径失败：{e}")),
    }
}

enum PlainErr {
    Message(String),
    Cancelled,
}

fn read_plain_limited(
    path: &Path,
    what: &str,
    max: u64,
    prog: &Progress,
) -> Result<Vec<u8>, PlainErr> {
    if prog.cancelled() {
        return Err(PlainErr::Cancelled);
    }
    let (mut file, _) = cloning::open_plain_file(path, what).map_err(|e| match e {
        cloning::FsErr::Link(m) | cloning::FsErr::Missing(m) | cloning::FsErr::Other(m) => {
            PlainErr::Message(m)
        }
        cloning::FsErr::Cancelled => PlainErr::Cancelled,
    })?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if prog.cancelled() {
            return Err(PlainErr::Cancelled);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| PlainErr::Message(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| PlainErr::Message(format!("{what}超过读取上限")))?;
        if total > max {
            return Err(PlainErr::Message(format!(
                "{what}超过读取上限（{max} 字节）"
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// 环境配置快照
// ---------------------------------------------------------------------------

fn read_instance_override_snapshot(
    game_root: &Path,
    version: &str,
) -> Result<Option<(InstanceSettings, FileSnap)>, String> {
    let root_path = if game_root.is_absolute() {
        game_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(game_root)
    };
    let game_root = root_path.as_path();
    let _ancestors =
        local_dir_pins(game_root).ok_or_else(|| "游戏根目录或上级路径不安全".to_string())?;
    validate_segment(version)?;
    let (root, _, root_canon) =
        cloning::open_plain_dir_locked(game_root, "游戏根目录").map_err(dir_err_message)?;
    let mut pins = vec![root];
    let mut parent = game_root.to_path_buf();
    let mut rel = String::new();
    for (i, seg) in ["versions", version, "glaze"].into_iter().enumerate() {
        parent.push(seg);
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(seg);
        let (handle, _, canon) = match cloning::open_plain_dir_locked(&parent, "实例配置父目录")
        {
            Ok(v) => v,
            Err(DirErr::Gone(_)) if i == 2 => return Ok(None),
            Err(e) => return Err(dir_err_message(e)),
        };
        if !same_path(&canon, &cloning::canonical_child(&root_canon, &rel)) {
            return Err("实例配置父目录超出游戏根或存在别名".into());
        }
        pins.push(handle);
    }
    let path = parent.join("config.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查实例配置：{e}")),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
        return Err("实例配置不是普通文件（可能为链接）".into());
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let file = opts
        .open(&path)
        .map_err(|e| format!("无法安全打开实例配置：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("无法复核实例配置：{e}"))?;
    let (id, links) = cloning::file_identity_links(&file).map_err(|e| e.to_string())?;
    if cloning::is_reparse(&meta) || !meta.is_file() || links != 1 || meta.len() > MAX_OVERRIDE {
        return Err("实例配置含链接、非普通文件或超过 64 KiB 上限".into());
    }
    let mut data = Vec::new();
    file.take(MAX_OVERRIDE + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("读取实例配置失败：{e}"))?;
    if data.len() as u64 > MAX_OVERRIDE {
        return Err("实例配置超过 64 KiB 上限".into());
    }
    let ins = serde_json::from_slice::<InstanceSettings>(&data)
        .map_err(|e| format!("实例覆盖配置 JSON 损坏：{e}"))?;
    if ins.schema > 1 {
        return Err("实例覆盖配置 schema 不受支持".into());
    }
    drop(pins);
    let snap = FileSnap {
        size: data.len() as u64,
        sha: Sha256::digest(&data).into(),
        id,
    };
    Ok(Some((ins, snap)))
}

fn read_global_settings_snapshot() -> Result<Option<(Settings, [u8; 32])>, String> {
    let raw_path = crate::paths::config_path();
    let path = if raw_path.is_absolute() {
        raw_path
    } else {
        std::env::current_dir()
            .map_err(|e| format!("无法解析启动器配置目录：{e}"))?
            .join(raw_path)
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查启动器全局配置：{e}")),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
        return Err("启动器全局配置不是安全普通文件".into());
    }
    let parent = path
        .parent()
        .ok_or_else(|| "启动器全局配置缺少父目录".to_string())?;
    let _pins =
        local_dir_pins(parent).ok_or_else(|| "启动器配置目录或上级路径不安全".to_string())?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("无法安全打开启动器全局配置：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("无法复核启动器全局配置：{e}"))?;
    let (id, links) = cloning::file_identity_links(&file).map_err(|e| e.to_string())?;
    if cloning::is_reparse(&meta) || !meta.is_file() || links != 1 || meta.len() > MAX_OVERRIDE {
        return Err("启动器全局配置含链接、非普通文件或超过 64 KiB 上限".into());
    }
    let mut data = Vec::new();
    file.by_ref()
        .take(MAX_OVERRIDE + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("读取启动器全局配置失败：{e}"))?;
    if data.len() as u64 > MAX_OVERRIDE {
        return Err("启动器全局配置超过 64 KiB 上限".into());
    }
    let (id2, links2) = cloning::file_identity_links(&file).map_err(|e| e.to_string())?;
    let meta2 = file
        .metadata()
        .map_err(|e| format!("无法复核启动器全局配置：{e}"))?;
    if id2 != id || links2 != 1 || meta2.len() != data.len() as u64 {
        return Err("启动器全局配置在读取期间发生变化".into());
    }
    let settings: Settings = serde_json::from_slice(&data)
        .map_err(|e| format!("启动器全局配置 JSON 损坏：{e}"))?;
    if !matches!(
        settings.window_mode.as_str(),
        "window" | "maximized" | "fullscreen"
    ) {
        return Err("启动器全局配置窗口模式无法严格确定".into());
    }
    let mut hasher = Sha256::new();
    hasher.update(&data);
    let sha: [u8; 32] = hasher.finalize().into();
    Ok(Some((settings, sha)))
}

/// G12 环境配置快照：严格读取全局配置与实例覆盖，合并得到实际窗口配置，
/// 并返回组合快照摘要（均缺失时为 (false, "")）。任何不安全/损坏/未知窗口模式
/// 都返回 Err，由 G12 拒绝执行。
pub(super) fn bisect_environment_snapshot(
    game_root: &Path,
    version: &str,
) -> Result<(bool, String, BisectWindow), String> {
    let global = read_global_settings_snapshot()?;
    let instance = read_instance_override_snapshot(game_root, version)?;
    let mut effective = match &global {
        Some((settings, _)) => settings.clone(),
        None => Settings::default(),
    };
    if let Some((settings, _)) = &instance {
        effective = crate::instance::merge(&effective, settings);
    }
    let window = BisectWindow {
        window_mode: effective.window_mode.clone(),
        width: effective.width,
        height: effective.height,
    };
    let present = global.is_some() || instance.is_some();
    if !present {
        return Ok((false, String::new(), window));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"glaze-bisect-env-v1");
    match &global {
        Some((_, sha)) => {
            hasher.update([1u8]);
            hasher.update(sha);
        }
        None => {
            hasher.update([0u8]);
        }
    }
    match &instance {
        Some((_, snap)) => {
            hasher.update([1u8]);
            hasher.update(snap.sha);
            hasher.update(snap.size.to_le_bytes());
        }
        None => {
            hasher.update([0u8]);
        }
    }
    let digest_bytes: [u8; 32] = hasher.finalize().into();
    let mut digest = String::with_capacity(64);
    for b in digest_bytes {
        digest.push_str(&format!("{b:02x}"));
    }
    Ok((true, digest, window))
}

// ---------------------------------------------------------------------------
// 加载器证据读取
// ---------------------------------------------------------------------------

struct LayerInfo {
    name: String,
    rel: String,
    parsed: VersionJson,
}

struct LoaderScanState {
    root_path: PathBuf,
    root_canonical: PathBuf,
    loader: Option<String>,
    loader_version: Option<String>,
    loader_reliable: bool,
    loader_conflict: bool,
    issues: Vec<String>,
    seen_keys: HashSet<String>,
}

impl LoaderScanState {
    fn push_issue(&mut self, key: String, title: &str, evidence: String) {
        if self.seen_keys.insert(key.clone()) {
            if key.starts_with("loader/") || key.starts_with("metadata/loader/") {
                self.loader_conflict = true;
            }
            self.issues.push(format!("{title}：{evidence}"));
        }
    }
}

fn token12(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let bytes: [u8; 32] = h.finalize().into();
    let mut out = String::new();
    for b in &bytes[..6] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn parse_version_json(bytes: &[u8]) -> Result<VersionJson, String> {
    let value: Value =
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
    ];
    if !known.iter().any(|k| obj.contains_key(*k)) {
        return Err("版本 JSON 缺少可识别的版本字段".into());
    }
    serde_json::from_value::<VersionJson>(value).map_err(|e| format!("版本 JSON 结构无效：{e}"))
}

fn read_version_chain(
    state: &mut LoaderScanState,
    version: &str,
    prog: &Progress,
) -> Result<(Vec<LayerInfo>, Option<VersionJson>, bool), Error> {
    let mut layers: Vec<LayerInfo> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = version.to_string();
    let mut complete = true;

    loop {
        if prog.cancelled() {
            return Err(Error::Cancelled);
        }
        if layers.len() >= MAX_VERSION_DEPTH {
            state.push_issue(
                "metadata/version-json/depth".into(),
                "版本元数据异常",
                format!("版本继承超过 {MAX_VERSION_DEPTH} 层上限，已停止解析"),
            );
            complete = false;
            break;
        }
        if !visited.insert(current.clone()) {
            state.push_issue(
                format!("metadata/version-json/cycle/{}", token12(&current)),
                "版本元数据异常",
                format!("版本继承存在循环：{}", sanitize_text(&current, 120)),
            );
            complete = false;
            break;
        }
        if let Err(e) = validate_segment(&current) {
            state.push_issue(
                format!("metadata/version-json/inherits-name/{}", token12(&current)),
                "路径安全风险",
                format!(
                    "inheritsFrom 声明的父版本名不安全（{}）：{}",
                    sanitize_text(&current, 120),
                    sanitize_text(&e, 120)
                ),
            );
            complete = false;
            break;
        }
        let rel = format!("versions/{current}/{current}.json");
        let exists = match inspect_rel_exists(&state.root_path, &state.root_canonical, &rel) {
            Ok(v) => v,
            Err(e) => {
                state.push_issue(
                    format!("metadata/version-json/unsafe/{}", token12(&current)),
                    "路径安全风险",
                    sanitize_text(&e, 200),
                );
                complete = false;
                break;
            }
        };
        if !exists {
            state.push_issue(
                format!("metadata/version-json/missing/{}", token12(&current)),
                "版本元数据异常",
                format!("版本层 {current} 的 JSON 文件不存在"),
            );
            complete = false;
            break;
        }
        let path = join_rel(&state.root_path, &rel);
        let bytes = match read_plain_limited(&path, "版本 JSON", MAX_VERSION_JSON, prog) {
            Ok(v) => v,
            Err(PlainErr::Cancelled) => return Err(Error::Cancelled),
            Err(PlainErr::Message(reason)) => {
                state.push_issue(
                    format!("metadata/version-json/unreadable/{}", token12(&current)),
                    "版本元数据无法读取",
                    sanitize_text(&reason, 200),
                );
                complete = false;
                break;
            }
        };
        match parse_version_json(&bytes) {
            Err(msg) => {
                state.push_issue(
                    format!("metadata/version-json/damaged/{}", token12(&current)),
                    "版本元数据异常",
                    sanitize_text(&msg, 200),
                );
                complete = false;
                break;
            }
            Ok(parsed) => {
                let parent = parsed
                    .inherits_from
                    .clone()
                    .filter(|p| !p.trim().is_empty());
                layers.push(LayerInfo {
                    name: current.clone(),
                    rel,
                    parsed,
                });
                match parent {
                    Some(p) => current = p,
                    None => break,
                }
            }
        }
    }

    let merged = if complete {
        match crate::mc::install::load_merged_with(version, |id| {
            layers
                .iter()
                .find(|l| l.name == id)
                .map(|l| l.parsed.clone())
                .ok_or_else(|| format!("缺少版本层 {id}"))
        }) {
            Ok(m) => Some(m),
            Err(e) => {
                state.push_issue(
                    "metadata/version-json/merge".into(),
                    "版本元数据异常",
                    sanitize_text(&e, 200),
                );
                None
            }
        }
    } else {
        None
    };
    if merged.is_none() {
        complete = false;
    }
    Ok((layers, merged, complete))
}

fn read_install_manifest(
    state: &mut LoaderScanState,
    version: &str,
    prog: &Progress,
) -> Result<Option<manifest::InstallManifest>, Error> {
    let rel = format!("versions/{version}/glaze/install.json");
    match inspect_rel_exists(&state.root_path, &state.root_canonical, &rel) {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) => {
            state.push_issue(
                "metadata/install-manifest/unsafe".into(),
                "路径安全风险",
                sanitize_text(&e, 200),
            );
            return Ok(None);
        }
    }
    let path = join_rel(&state.root_path, &rel);
    let bytes = match read_plain_limited(&path, "安装清单", MAX_INSTALL_MANIFEST, prog) {
        Ok(v) => v,
        Err(PlainErr::Cancelled) => return Err(Error::Cancelled),
        Err(PlainErr::Message(reason)) => {
            state.push_issue(
                "metadata/install-manifest/unreadable".into(),
                "元数据无法确定",
                sanitize_text(&reason, 200),
            );
            return Ok(None);
        }
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            state.push_issue(
                "metadata/install-manifest/damaged".into(),
                "元数据无法确定",
                format!("安装清单 JSON 解析失败：{}", sanitize_text(&e.to_string(), 160)),
            );
            return Ok(None);
        }
    };
    if value.get("schema").and_then(Value::as_u64) != Some(1) {
        state.push_issue(
            "metadata/install-manifest/schema".into(),
            "元数据无法确定",
            "安装清单 schema 不是 1，未用于交叉核对".into(),
        );
        return Ok(None);
    }
    match serde_json::from_value::<manifest::InstallManifest>(value) {
        Ok(m) => Ok(Some(m)),
        Err(e) => {
            state.push_issue(
                "metadata/install-manifest/damaged".into(),
                "元数据无法确定",
                format!("安装清单结构无效：{}", sanitize_text(&e.to_string(), 160)),
            );
            Ok(None)
        }
    }
}

fn looks_like_vanilla_root(v: &VersionJson) -> bool {
    v.downloads
        .as_ref()
        .and_then(|d| d.client.as_ref())
        .is_some_and(|c| !c.url.trim().is_empty())
        || v.asset_index.is_some()
        || v.main_class.trim() == "net.minecraft.client.main.Main"
}

fn resolve_mc(
    state: &mut LoaderScanState,
    layers: &[LayerInfo],
    manifest: Option<&manifest::InstallManifest>,
    chain_complete: bool,
) -> Option<String> {
    let mut json_values: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for layer in layers {
        let cv = layer.parsed.client_version.trim();
        if !cv.is_empty() && seen.insert(cv.to_string()) {
            json_values.push((layer.rel.clone(), cv.to_string()));
        }
    }
    let mut contradiction = false;
    let mut mc_from_json: Option<String> = None;
    if json_values.len() > 1 {
        contradiction = true;
        let evidence = json_values
            .iter()
            .map(|(rel, v)| format!("{rel} 声明 {v}"))
            .collect::<Vec<_>>()
            .join("；");
        state.push_issue(
            "metadata/mc/contradiction".into(),
            "版本元数据异常",
            format!("多个版本层对 Minecraft 版本声明不一致：{}", sanitize_text(&evidence, 220)),
        );
    } else if let Some((_, v)) = json_values.first() {
        mc_from_json = Some(v.clone());
    }
    if mc_from_json.is_none() && !contradiction {
        if let Some(root) = layers.last() {
            let inherits = root.parsed.inherits_from.as_deref().unwrap_or("").trim();
            if inherits.is_empty() && looks_like_vanilla_root(&root.parsed) {
                let id = root.parsed.id.trim();
                if !id.is_empty() {
                    mc_from_json = Some(id.to_string());
                }
            }
        }
    }
    if !chain_complete {
        return mc_from_json;
    }

    let manifest_mc = manifest
        .map(|m| m.mc_version.trim().to_string())
        .filter(|s| !s.is_empty());
    match (mc_from_json, manifest_mc) {
        (Some(a), Some(b)) if a != b => {
            state.push_issue(
                "metadata/mc/manifest-mismatch".into(),
                "版本元数据异常",
                format!(
                    "版本 JSON 指向 Minecraft {a}，安装清单记录为 {b}，双方矛盾，未自动选择",
                    a = sanitize_text(&a, 60),
                    b = sanitize_text(&b, 60)
                ),
            );
            None
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) if !contradiction => Some(b),
        _ => None,
    }
}

fn loader_coord(name: &str) -> Option<(&'static str, String)> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let raw = parts[2].trim();
    if raw.is_empty() {
        return None;
    }
    let artifact = format!("{}:{}", parts[0], parts[1]);
    let kind = match artifact.as_str() {
        "net.fabricmc:fabric-loader" => "Fabric",
        "org.quiltmc:quilt-loader" => "Quilt",
        "net.minecraftforge:forge" | "net.minecraftforge:fmlloader" => "Forge",
        "net.neoforged:neoforge" | "net.neoforged:forge" | "net.neoforged:fmlloader" => "NeoForge",
        _ => return None,
    };
    Some((kind, raw.to_string()))
}

fn norm_loader_ver(kind: &str, ver: &str, mc: Option<&str>) -> String {
    let ver = ver.trim();
    if matches!(kind, "Forge" | "NeoForge") {
        if let Some(mc) = mc {
            let prefix = format!("{mc}-");
            if let Some(rest) = ver.strip_prefix(prefix.as_str()) {
                return rest.to_string();
            }
        }
    }
    ver.to_string()
}

fn manifest_loader(manifest: Option<&manifest::InstallManifest>) -> Option<(String, String)> {
    let li = manifest?.loader.as_ref()?;
    let kind = li.kind.trim();
    if kind.is_empty() || kind.eq_ignore_ascii_case("vanilla") {
        return None;
    }
    Some((kind.to_string(), li.version.trim().to_string()))
}

fn push_main_clue_unknown(state: &mut LoaderScanState, main: &str, clue: Option<&str>) {
    let desc = match clue {
        Some("Fabric") => "主类包名指向 Fabric，但缺少可靠的加载器库坐标，无法确认加载器版本",
        Some("Quilt") => "主类包名指向 Quilt，但缺少可靠的加载器库坐标，无法确认加载器版本",
        Some("ambiguous") => {
            "主类属于启动包装/转换器，可能对应多个加载器，无法确认具体加载器及版本"
        }
        _ => "仅发现自定义主类线索，无法确认加载器及版本",
    };
    state.push_issue(
        format!("loader/main-class-clue/{}", token12(main)),
        "元数据无法确定",
        format!("{desc}（mainClass={}）", sanitize_text(main, 120)),
    );
}

fn resolve_loader(
    state: &mut LoaderScanState,
    merged: Option<&VersionJson>,
    manifest: Option<&manifest::InstallManifest>,
    mc: Option<&str>,
    chain_complete: bool,
    window: &BisectWindow,
) {
    state.loader = None;
    state.loader_version = None;
    state.loader_reliable = false;
    let Some(merged) = merged else {
        return;
    };
    if !chain_complete {
        return;
    }
    let features = launch::launch_features(&window.window_mode, window.width, window.height);
    let mut found: BTreeMap<&'static str, BTreeSet<(String, String)>> = BTreeMap::new();
    for lib in &merged.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        if let Some((kind, ver)) = loader_coord(&lib.name) {
            found
                .entry(kind)
                .or_default()
                .insert((lib.name.clone(), ver));
        }
    }
    if found.len() > 1 {
        let kinds: Vec<&str> = found.keys().copied().collect();
        let coords: Vec<String> = found
            .iter()
            .flat_map(|(k, set)| set.iter().map(move |(name, v)| format!("{k}: {name} ({v})")))
            .collect();
        state.push_issue(
            format!("loader/conflict/{}", kinds.join("-").to_lowercase()),
            "加载器冲突",
            format!(
                "生效库同时包含多个互斥加载器声明：{}",
                sanitize_text(&coords.join("；"), 240)
            ),
        );
        return;
    }
    if let Some((&kind, versions)) = found.iter().next() {
        let mut normalized: BTreeSet<String> = BTreeSet::new();
        for (_, ver) in versions {
            normalized.insert(norm_loader_ver(kind, ver, mc));
        }
        let loader_version = if normalized.len() == 1 {
            normalized.iter().next().cloned()
        } else {
            let raw = versions
                .iter()
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
                .join("、");
            state.push_issue(
                format!("loader/version-unknown/{}", kind.to_lowercase()),
                "元数据无法确定",
                format!("同一加载器组件版本不一致：{kind} {raw}"),
            );
            None
        };
        state.loader = Some(kind.to_string());
        state.loader_version = loader_version.clone();
        state.loader_reliable = true;

        if let Some((mk, mv)) = manifest_loader(manifest) {
            if !mk.eq_ignore_ascii_case(kind) {
                state.push_issue(
                    "metadata/loader/manifest-mismatch".into(),
                    "版本元数据异常",
                    format!(
                        "生效库声明加载器 {kind}，安装清单记录为 {mk}，双方矛盾，未自动选择",
                        mk = sanitize_text(&mk, 60)
                    ),
                );
                state.loader = None;
                state.loader_version = None;
                state.loader_reliable = false;
                return;
            }
            if !mv.is_empty() {
                if let Some(lv) = loader_version.as_deref() {
                    if !mv.eq_ignore_ascii_case(lv) {
                        state.push_issue(
                            "metadata/loader/version-mismatch".into(),
                            "元数据无法确定",
                            format!(
                                "生效库声明 {kind} {lv}，安装清单记录为 {kind} {mv}，未自动选择",
                                mv = sanitize_text(&mv, 60)
                            ),
                        );
                        state.loader_version = None;
                    }
                }
            }
        }
        return;
    }

    let main = merged.main_class.trim();
    let main_lower = main.to_lowercase();
    let vanilla_main = main.is_empty() || main_lower == "net.minecraft.client.main.main";
    let clue = if main_lower.contains("quiltmc") {
        Some("Quilt")
    } else if main_lower.contains("fabricmc") {
        Some("Fabric")
    } else if main_lower.contains("bootstraplauncher")
        || main_lower.contains("modlauncher")
        || main_lower.contains("launchwrapper")
        || main_lower.contains("minecraftforge")
        || main_lower.contains("neoforged")
    {
        Some("ambiguous")
    } else if !vanilla_main {
        Some("unknown")
    } else {
        None
    };
    if let Some((mk, _mv)) = manifest_loader(manifest) {
        if vanilla_main {
            state.push_issue(
                "loader/manifest-without-evidence".into(),
                "版本元数据异常",
                format!(
                    "安装清单记录加载器 {}，但版本主类为原版且未找到加载器库坐标，无法确认加载器",
                    sanitize_text(&mk, 60)
                ),
            );
        } else if let Some(k) = clue {
            if k != "ambiguous" && k != "unknown" && !k.eq_ignore_ascii_case(&mk) {
                state.push_issue(
                    "loader/clue-manifest-mismatch".into(),
                    "版本元数据异常",
                    format!(
                        "主类线索指向 {k}，安装清单记录为 {}，双方矛盾，未自动选择",
                        sanitize_text(&mk, 60)
                    ),
                );
            } else {
                push_main_clue_unknown(state, main, clue);
            }
        } else {
            push_main_clue_unknown(state, main, clue);
        }
    } else if !vanilla_main {
        push_main_clue_unknown(state, main, clue);
    }
}

/// G12 只读加载器证据入口：只解析版本链、安装清单与加载器库坐标，
/// 不检查游戏文件、Java 或 Mod，也不写任何文件。
pub(super) fn bisect_loader_evidence(
    game_root: &Path,
    version: &str,
    isolated: bool,
    window: &BisectWindow,
    prog: &Progress,
) -> Result<BisectLoaderEvidence, Error> {
    if prog.cancelled() {
        return Err(Error::Cancelled);
    }
    if game_root.as_os_str().is_empty() {
        return Err(Error::InvalidState("实例目标无效：游戏根目录为空".into()));
    }
    if let Err(e) = validate_segment(version) {
        return Err(Error::InvalidState(format!("实例目标无效：版本名不安全：{e}")));
    }
    crate::mc::install::validate_name(version)
        .map_err(|e| Error::InvalidState(format!("实例目标无效：版本名无效：{e}")))?;
    let root_path = if game_root.is_absolute() {
        game_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| Error::InvalidState(format!("实例目标无效：无法解析游戏根目录：{e}")))?
            .join(game_root)
    };
    let _root_ancestors = local_dir_pins(&root_path)
        .ok_or_else(|| Error::UnsafePath("游戏根目录或上级路径不安全，已拒绝检查".into()))?;
    let (root_handle, _root_id, root_canonical) =
        cloning::open_plain_dir_locked(&root_path, "游戏根目录")
            .map_err(|e| Error::InvalidState(format!("实例目标无效：{}", dir_err_message(e))))?;
    drop(root_handle);
    let versions_path = root_path.join("versions");
    let (versions_handle, _versions_id, _versions_canonical) =
        cloning::open_plain_dir_locked(&versions_path, "版本目录")
            .map_err(|e| Error::InvalidState(format!("实例目标无效：{}", dir_err_message(e))))?;
    drop(versions_handle);
    let instance_path = versions_path.join(version);
    let (instance_handle, _instance_id, _instance_canonical) =
        cloning::open_plain_dir_locked(&instance_path, "实例目录").map_err(|e| {
            Error::InvalidState(format!(
                "实例目标无效：找不到或无法安全访问实例：{}",
                dir_err_message(e)
            ))
        })?;
    drop(instance_handle);
    let game_path = crate::paths::instance_dir_at(&root_path, version, isolated);
    let (game_handle, _game_id, _game_canonical) =
        cloning::open_plain_dir_locked(&game_path, "实例游戏目录")
            .map_err(|e| Error::InvalidState(format!("实例目标无效：{}", dir_err_message(e))))?;
    drop(game_handle);

    let mut state = LoaderScanState {
        root_path,
        root_canonical,
        loader: None,
        loader_version: None,
        loader_reliable: false,
        loader_conflict: false,
        issues: Vec::new(),
        seen_keys: HashSet::new(),
    };
    let (layers, merged, chain_complete) = read_version_chain(&mut state, version, prog)?;
    let manifest_parsed = read_install_manifest(&mut state, version, prog)?;
    let mc = resolve_mc(&mut state, &layers, manifest_parsed.as_ref(), chain_complete);
    resolve_loader(
        &mut state,
        merged.as_ref(),
        manifest_parsed.as_ref(),
        mc.as_deref(),
        chain_complete,
        window,
    );
    let reliable = state.loader_reliable
        && state.loader.is_some()
        && state.loader_version.is_some()
        && !state.loader_conflict;
    Ok(BisectLoaderEvidence {
        mc,
        loader: state.loader,
        loader_version: state.loader_version,
        reliable,
        issues: state.issues,
    })
}

// ---------------------------------------------------------------------------
// Mod 元数据解析与版本区间求值
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ModFmt {
    Fabric,
    Quilt,
    Forge,
    NeoForge,
    Mcmod,
}

impl ModFmt {
    fn filename(self) -> &'static str {
        match self {
            Self::Fabric => "fabric.mod.json",
            Self::Quilt => "quilt.mod.json",
            Self::Forge => "META-INF/mods.toml",
            Self::NeoForge => "META-INF/neoforge.mods.toml",
            Self::Mcmod => "mcmod.info",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Fabric => "Fabric",
            Self::Quilt => "Quilt",
            Self::Forge => "Forge",
            Self::NeoForge => "NeoForge",
            Self::Mcmod => "mcmod.info",
        }
    }
}

const ALL_FORMATS: [ModFmt; 5] = [
    ModFmt::Fabric,
    ModFmt::Quilt,
    ModFmt::Forge,
    ModFmt::NeoForge,
    ModFmt::Mcmod,
];

fn parse_simple_ver(raw: &str) -> Option<Vec<u64>> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    let mut out = Vec::new();
    for seg in s.split('.') {
        if seg.is_empty() || seg.len() > 18 || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out.push(seg.parse::<u64>().ok()?);
        if out.len() > 8 {
            return None;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn cmp_ver(a: &[u64], b: &[u64]) -> Ordering {
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

fn parse_range(raw: &str) -> BisectRange {
    let s = raw.trim();
    if s.is_empty() || s == "*" {
        return BisectRange::Any;
    }
    if s.contains('$') || s.contains('+') || s.contains('-') {
        return BisectRange::Unknown;
    }
    if s.starts_with('[') || s.starts_with('(') {
        if !s.ends_with(']') && !s.ends_with(')') {
            return BisectRange::Unknown;
        }
        let inner = &s[1..s.len() - 1];
        if inner.contains(['[', ']', '(', ')']) {
            return BisectRange::Unknown;
        }
        let incl_low = s.starts_with('[');
        let incl_high = s.ends_with(']');
        if let Some((l, h)) = inner.split_once(',') {
            if h.contains(',') {
                return BisectRange::Unknown;
            }
            let low = if l.trim().is_empty() {
                None
            } else {
                match parse_simple_ver(l.trim()) {
                    Some(v) => Some((v, incl_low)),
                    None => return BisectRange::Unknown,
                }
            };
            let high = if h.trim().is_empty() {
                None
            } else {
                match parse_simple_ver(h.trim()) {
                    Some(v) => Some((v, incl_high)),
                    None => return BisectRange::Unknown,
                }
            };
            if low.is_none() && high.is_none() {
                return BisectRange::Unknown;
            }
            return BisectRange::Maven { low, high };
        }
        if !s.starts_with('[') || !s.ends_with(']') {
            return BisectRange::Unknown;
        }
        return match parse_simple_ver(inner.trim()) {
            Some(v) => BisectRange::Preds(vec![(BisectCmpOp::Eq, v)]),
            None => BisectRange::Unknown,
        };
    }
    if s.contains([',', '[', ']', '(', ')', '|', '~', '^']) {
        return BisectRange::Unknown;
    }
    let mut preds = Vec::new();
    for tok in s.split_whitespace() {
        let (op, rest) = if let Some(r) = tok.strip_prefix(">=") {
            (BisectCmpOp::Ge, r)
        } else if let Some(r) = tok.strip_prefix("<=") {
            (BisectCmpOp::Le, r)
        } else if let Some(r) = tok.strip_prefix('>') {
            (BisectCmpOp::Gt, r)
        } else if let Some(r) = tok.strip_prefix('<') {
            (BisectCmpOp::Lt, r)
        } else if let Some(r) = tok.strip_prefix('=') {
            (BisectCmpOp::Eq, r)
        } else {
            (BisectCmpOp::Eq, tok)
        };
        if rest.is_empty() {
            return BisectRange::Unknown;
        }
        match parse_simple_ver(rest) {
            Some(v) => preds.push((op, v)),
            None => return BisectRange::Unknown,
        }
    }
    if preds.is_empty() {
        BisectRange::Unknown
    } else {
        BisectRange::Preds(preds)
    }
}

pub(super) fn bisect_eval_range(range: &BisectRange, actual: Option<&str>) -> BisectVerdict {
    match range {
        BisectRange::Any => return BisectVerdict::Match,
        BisectRange::Unknown => return BisectVerdict::Unknown,
        _ => {}
    }
    let Some(actual) = actual else {
        return BisectVerdict::Unknown;
    };
    let Some(v) = parse_simple_ver(actual) else {
        return BisectVerdict::Unknown;
    };
    let ok = match range {
        BisectRange::Preds(preds) => preds.iter().all(|(op, want)| {
            let ord = cmp_ver(&v, want);
            match op {
                BisectCmpOp::Ge => ord != Ordering::Less,
                BisectCmpOp::Gt => ord == Ordering::Greater,
                BisectCmpOp::Le => ord != Ordering::Greater,
                BisectCmpOp::Lt => ord == Ordering::Less,
                BisectCmpOp::Eq => ord == Ordering::Equal,
            }
        }),
        BisectRange::Maven { low, high } => {
            let low_ok = match low {
                Some((v0, incl)) => {
                    let ord = cmp_ver(&v, v0);
                    if *incl {
                        ord != Ordering::Less
                    } else {
                        ord == Ordering::Greater
                    }
                }
                None => true,
            };
            let high_ok = match high {
                Some((v0, incl)) => {
                    let ord = cmp_ver(&v, v0);
                    if *incl {
                        ord != Ordering::Greater
                    } else {
                        ord == Ordering::Less
                    }
                }
                None => true,
            };
            low_ok && high_ok
        }
        _ => return BisectVerdict::Unknown,
    };
    if ok {
        BisectVerdict::Match
    } else {
        BisectVerdict::Mismatch
    }
}

fn clean_id(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().count() > 160 || t.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(t.to_string())
}

fn version_from_json(v: Option<&Value>) -> Option<String> {
    let raw = match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return None,
    };
    if raw.is_empty() || raw.contains("${") {
        None
    } else {
        Some(raw)
    }
}

fn version_from_toml(v: Option<&toml::Value>) -> Option<String> {
    let raw = v?.as_str()?.trim().to_string();
    if raw.is_empty() || raw.contains("${") {
        None
    } else {
        Some(raw)
    }
}

fn parse_json_range(v: Option<&Value>) -> BisectRange {
    match v {
        Some(Value::String(s)) => parse_range(s),
        _ => BisectRange::Unknown,
    }
}

fn parse_map_deps(v: Option<&Value>) -> Result<Vec<(String, BisectRange)>, String> {
    let Some(val) = v else {
        return Ok(Vec::new());
    };
    let Some(map) = val.as_object() else {
        return Err("依赖声明不是对象".into());
    };
    let mut out = Vec::new();
    for (id, range_val) in map {
        let Some(id) = clean_id(id) else {
            return Err("依赖 ID 为空或含非法字符".into());
        };
        out.push((id, parse_json_range(Some(range_val))));
    }
    Ok(out)
}

fn parse_provides_json(v: Option<&Value>) -> Result<Vec<BisectProvideDecl>, String> {
    let Some(val) = v else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err("provides 声明不是数组".into());
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                if let Some(id) = clean_id(s) {
                    out.push(BisectProvideDecl { id, version: None });
                }
            }
            Value::Object(obj) => {
                if let Some(id) = obj.get("id").and_then(Value::as_str).and_then(clean_id) {
                    out.push(BisectProvideDecl {
                        id,
                        version: version_from_json(obj.get("version")),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_fabric(text: &str) -> Result<Vec<BisectModDecl>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("解析失败：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "顶层不是对象".to_string())?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .and_then(clean_id)
        .ok_or_else(|| "缺少有效的顶层 id".to_string())?;
    if obj.get("environment").and_then(Value::as_str) == Some("server") {
        return Err("声明仅适用于服务端，不依此判定客户端依赖或冲突".into());
    }
    let version = version_from_json(obj.get("version"));
    let depends = parse_map_deps(obj.get("depends"))?
        .into_iter()
        .map(|(id, range)| BisectDepDecl {
            id,
            range,
            conditional: false,
        })
        .collect();
    let provides = parse_provides_json(obj.get("provides"))?;
    let nested = obj
        .get("jars")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    Ok(vec![BisectModDecl {
        id,
        version,
        provides,
        depends,
        nested,
        uncertain: None,
    }])
}

fn parse_quilt_dep_array(v: &Value) -> Result<Vec<BisectDepDecl>, String> {
    let Some(arr) = v.as_array() else {
        return Err("Quilt 依赖声明不是数组".into());
    };
    let mut deps = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err("Quilt 依赖条目不是对象".into());
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .and_then(clean_id)
            .ok_or_else(|| "Quilt 依赖条目缺少 id".to_string())?;
        if obj.get("optional").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let conditional =
            obj.contains_key("unless") || obj.contains_key("any") || obj.contains_key("all");
        let range = match obj.get("versions") {
            None => BisectRange::Any,
            Some(Value::String(s)) => parse_range(s),
            Some(_) => BisectRange::Unknown,
        };
        deps.push(BisectDepDecl {
            id,
            range,
            conditional,
        });
    }
    Ok(deps)
}

fn parse_quilt(text: &str) -> Result<Vec<BisectModDecl>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("解析失败：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "顶层不是对象".to_string())?;
    let loader = obj
        .get("quilt_loader")
        .and_then(Value::as_object)
        .ok_or_else(|| "缺少 quilt_loader 对象".to_string())?;
    let id = loader
        .get("id")
        .and_then(Value::as_str)
        .and_then(clean_id)
        .ok_or_else(|| "quilt_loader 缺少有效 id".to_string())?;
    let version = version_from_json(loader.get("version"));
    let mut depends = Vec::new();
    match loader.get("depends") {
        None => {}
        Some(v @ Value::Array(_)) => {
            depends.extend(parse_quilt_dep_array(v)?);
        }
        Some(v @ Value::Object(_)) => {
            depends.extend(parse_map_deps(Some(v))?.into_iter().map(|(id, range)| {
                BisectDepDecl {
                    id,
                    range,
                    conditional: false,
                }
            }));
        }
        Some(_) => return Err("Quilt depends 结构无法解析".into()),
    }
    let provides = parse_provides_json(loader.get("provides"))?;
    let nested = loader
        .get("jars")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || obj
            .get("jars")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    Ok(vec![BisectModDecl {
        id,
        version,
        provides,
        depends,
        nested,
        uncertain: None,
    }])
}

fn parse_mods_toml(text: &str) -> Result<Vec<BisectModDecl>, String> {
    let value: toml::Value = toml::from_str(text).map_err(|e| format!("解析 TOML 失败：{e}"))?;
    let root = value
        .as_table()
        .ok_or_else(|| "TOML 顶层不是表".to_string())?;
    let mods_arr = root
        .get("mods")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "缺少 [[mods]] 声明".to_string())?;
    if mods_arr.is_empty() {
        return Err("[[mods]] 为空".into());
    }
    let mut decls: Vec<BisectModDecl> = Vec::new();
    let mut id_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    for item in mods_arr {
        let table = item
            .as_table()
            .ok_or_else(|| "[[mods]] 条目不是表".to_string())?;
        let id = table
            .get("modId")
            .and_then(toml::Value::as_str)
            .and_then(clean_id)
            .ok_or_else(|| "[[mods]] 缺少有效 modId".to_string())?;
        let version = version_from_toml(table.get("version"));
        let mut provides: Vec<BisectProvideDecl> = Vec::new();
        if let Some(arr) = table.get("provides").and_then(toml::Value::as_array) {
            for p in arr {
                if let Some(pid) = p.as_str().and_then(clean_id) {
                    provides.push(BisectProvideDecl {
                        id: pid,
                        version: None,
                    });
                }
            }
        }
        if let Some(&idx) = id_to_idx.get(&id) {
            let existing: &mut BisectModDecl = &mut decls[idx];
            if existing.version != version {
                existing.version = None;
                existing.uncertain = Some("同一 JAR 内重复声明同一 Mod ID 但版本不一致".into());
            }
            existing.provides.extend(provides);
        } else {
            id_to_idx.insert(id.clone(), decls.len());
            decls.push(BisectModDecl {
                id,
                version,
                provides,
                depends: Vec::new(),
                nested: false,
                uncertain: None,
            });
        }
    }

    if let Some(deps_val) = root.get("dependencies") {
        let Some(deps_table) = deps_val.as_table() else {
            for d in &mut decls {
                d.uncertain = Some("dependencies 不是表，依赖声明无法解析".into());
            }
            return Ok(decls);
        };
        for (source_id, entries_val) in deps_table {
            let source_clean = clean_id(source_id);
            let Some(entries) = entries_val.as_array() else {
                for d in &mut decls {
                    d.uncertain = Some("依赖声明条目不是数组，依赖无法解析".into());
                }
                continue;
            };
            let target_idx = source_clean
                .as_deref()
                .and_then(|s| id_to_idx.get(s).copied());
            for entry_val in entries {
                let Some(table) = entry_val.as_table() else {
                    if let Some(i) = target_idx {
                        decls[i].uncertain = Some("依赖条目不是表，依赖无法解析".into());
                    }
                    continue;
                };
                let Some(target_id) = table
                    .get("modId")
                    .and_then(toml::Value::as_str)
                    .and_then(clean_id)
                else {
                    if let Some(i) = target_idx {
                        decls[i].uncertain = Some("依赖条目缺少 modId，无法解析".into());
                    }
                    continue;
                };
                let side = table
                    .get("side")
                    .and_then(toml::Value::as_str)
                    .map(|s| s.trim().to_ascii_uppercase())
                    .unwrap_or_else(|| "BOTH".to_string());
                if side == "SERVER" {
                    continue;
                }
                let side_unknown = !matches!(side.as_str(), "CLIENT" | "BOTH");
                let typ = table
                    .get("type")
                    .and_then(toml::Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let mandatory = table.get("mandatory").and_then(toml::Value::as_bool);
                let range = match table.get("versionRange").and_then(toml::Value::as_str) {
                    Some(s) => parse_range(s),
                    None => BisectRange::Unknown,
                };
                let mut required = false;
                let is_conflict = matches!(typ.as_deref(), Some("incompatible" | "discouraged"));
                match typ.as_deref() {
                    Some("required") => required = true,
                    Some("optional" | "incompatible" | "discouraged") => {}
                    Some(_) => {
                        if let Some(i) = target_idx {
                            decls[i].uncertain = Some("依赖条目包含无法识别的 type".into());
                        }
                        continue;
                    }
                    None => match mandatory {
                        Some(true) => required = true,
                        Some(false) => {}
                        None => {
                            if let Some(i) = target_idx {
                                decls[i].uncertain =
                                    Some("依赖条目缺少 mandatory/type，无法判定是否必需".into());
                            }
                            continue;
                        }
                    },
                }
                if side_unknown {
                    if let Some(i) = target_idx {
                        decls[i].uncertain = Some("依赖条目的 side 无法识别".into());
                    }
                    continue;
                }
                if !is_conflict && required {
                    if let Some(i) = target_idx {
                        decls[i].depends.push(BisectDepDecl {
                            id: target_id,
                            range,
                            conditional: false,
                        });
                    }
                }
            }
            if target_idx.is_none() {
                for d in &mut decls {
                    d.uncertain = Some("依赖声明挂载的 Mod ID 未在 [[mods]] 中找到".into());
                }
            }
        }
    }
    Ok(decls)
}

fn parse_mcmod(text: &str) -> Result<Vec<BisectModDecl>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("解析失败：{e}"))?;
    let list = if let Some(arr) = value.get("modList").and_then(Value::as_array) {
        arr
    } else if let Some(arr) = value.as_array() {
        arr
    } else {
        return Err("既不是 modList 对象也不是数组".into());
    };
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("modid").and_then(Value::as_str).and_then(clean_id) else {
            continue;
        };
        out.push(BisectModDecl {
            id,
            version: version_from_json(obj.get("version")),
            provides: Vec::new(),
            depends: Vec::new(),
            nested: false,
            uncertain: None,
        });
    }
    if out.is_empty() {
        return Err("mcmod.info 中没有可用的 modid 声明".into());
    }
    Ok(out)
}

fn parse_format(fmt: ModFmt, text: &str) -> Result<Vec<BisectModDecl>, String> {
    match fmt {
        ModFmt::Fabric => parse_fabric(text),
        ModFmt::Quilt => parse_quilt(text),
        ModFmt::Forge | ModFmt::NeoForge => parse_mods_toml(text),
        ModFmt::Mcmod => parse_mcmod(text),
    }
}

enum MetaReadErr {
    Cancelled,
    Unknown(String),
}

fn read_metadata(
    zip: &mut zip::ZipArchive<fs::File>,
    slots: &BTreeMap<ModFmt, Vec<usize>>,
    prog: &Progress,
) -> Result<BTreeMap<ModFmt, String>, MetaReadErr> {
    let mut out = BTreeMap::new();
    let mut jar_total = 0u64;
    for (fmt, indices) in slots {
        if indices.len() != 1 {
            return Err(MetaReadErr::Unknown("ZIP 内存在重复的元数据条目".into()));
        }
        let idx = indices[0];
        let mut entry = zip.by_index(idx).map_err(|e| {
            MetaReadErr::Unknown(format!("读取 {} 元数据条目失败：{e}", fmt.filename()))
        })?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        let mut file_total = 0u64;
        loop {
            if prog.cancelled() {
                return Err(MetaReadErr::Cancelled);
            }
            let n = entry.read(&mut chunk).map_err(|e| {
                MetaReadErr::Unknown(format!("读取 {} 元数据失败：{e}", fmt.filename()))
            })?;
            if n == 0 {
                break;
            }
            file_total = file_total
                .checked_add(n as u64)
                .ok_or_else(|| MetaReadErr::Unknown("元数据大小溢出".into()))?;
            if file_total > MAX_META_FILE {
                return Err(MetaReadErr::Unknown(format!(
                    "{} 解压内容超过单文件 2 MiB 上限",
                    fmt.filename()
                )));
            }
            jar_total = jar_total
                .checked_add(n as u64)
                .ok_or_else(|| MetaReadErr::Unknown("元数据总量溢出".into()))?;
            if jar_total > MAX_META_JAR {
                return Err(MetaReadErr::Unknown(
                    "JAR 元数据解压总量超过 8 MiB 上限".into(),
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let text = String::from_utf8(buf)
            .map_err(|_| MetaReadErr::Unknown(format!("{} 不是合法 UTF-8", fmt.filename())))?;
        out.insert(*fmt, text);
    }
    Ok(out)
}

fn select_formats(
    present: &BTreeMap<ModFmt, String>,
    loader: Option<&str>,
) -> Result<(Vec<ModFmt>, Option<String>), String> {
    match loader.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("fabric") => {
            if present.contains_key(&ModFmt::Fabric) {
                Ok((vec![ModFmt::Fabric], None))
            } else {
                Err(
                    "加载器为 Fabric，但未找到可解析的 fabric.mod.json（不使用文件名作为 ID）"
                        .into(),
                )
            }
        }
        Some("quilt") => {
            if present.contains_key(&ModFmt::Quilt) {
                Ok((vec![ModFmt::Quilt], None))
            } else {
                Err(
                    "加载器为 Quilt，但未找到可解析的 quilt.mod.json（不把 Quilt 默认视为 Fabric）"
                        .into(),
                )
            }
        }
        Some("forge") => {
            if present.contains_key(&ModFmt::Forge) {
                Ok((vec![ModFmt::Forge], None))
            } else if present.contains_key(&ModFmt::Mcmod) {
                Ok((vec![ModFmt::Mcmod], None))
            } else {
                Err("加载器为 Forge，但未找到可解析的 mods.toml 或 mcmod.info".into())
            }
        }
        Some("neoforge") => {
            if present.contains_key(&ModFmt::NeoForge) {
                Ok((vec![ModFmt::NeoForge], None))
            } else if present.contains_key(&ModFmt::Forge) {
                Ok((vec![ModFmt::Forge], None))
            } else if present.contains_key(&ModFmt::Mcmod) {
                Ok((vec![ModFmt::Mcmod], None))
            } else {
                Err(
                    "加载器为 NeoForge，但未找到可解析的 neoforge.mods.toml / mods.toml / mcmod.info"
                        .into(),
                )
            }
        }
        Some(_) => Err("加载器类型无法识别，无法按实际加载器解释 Mod 元数据".into()),
        None => {
            if present.is_empty() {
                return Err("未找到受支持的 Mod 元数据（不使用文件名作为 ID）".into());
            }
            let fmts: Vec<ModFmt> = present.keys().copied().collect();
            if fmts.len() > 1 {
                Ok((
                    fmts,
                    Some("加载器无法确认，JAR 同时包含多种元数据格式，跨格式关系保持未知".into()),
                ))
            } else {
                Ok((fmts, None))
            }
        }
    }
}

fn physical_central_entry_count(
    file: &mut fs::File,
    central_start: u64,
    prog: &Progress,
) -> Result<usize, MetaReadErr> {
    use std::io::{Seek, SeekFrom};
    let len = file
        .metadata()
        .map_err(|e| MetaReadErr::Unknown(e.to_string()))?
        .len();
    let mut pos = central_start;
    let mut count = 0usize;
    loop {
        if prog.cancelled() {
            return Err(MetaReadErr::Cancelled);
        }
        if pos.checked_add(4).is_none_or(|end| end > len) {
            return Err(MetaReadErr::Unknown("ZIP 中央目录边界无效".into()));
        }
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        let mut sig = [0u8; 4];
        file.read_exact(&mut sig)
            .map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        match &sig {
            b"PK\x01\x02" => {}
            b"PK\x05\x06" | b"PK\x06\x06" | b"PK\x05\x05" => return Ok(count),
            _ => return Err(MetaReadErr::Unknown("ZIP 中央目录签名无效".into())),
        }
        count += 1;
        if count > MAX_ZIP_ENTRIES {
            return Err(MetaReadErr::Unknown("ZIP 中央目录条目超过上限".into()));
        }
        let mut fixed = [0u8; 42];
        file.read_exact(&mut fixed)
            .map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        let name_len = u16::from_le_bytes([fixed[24], fixed[25]]) as u64;
        let extra_len = u16::from_le_bytes([fixed[26], fixed[27]]) as u64;
        let comment_len = u16::from_le_bytes([fixed[28], fixed[29]]) as u64;
        pos = pos
            .checked_add(46 + name_len + extra_len + comment_len)
            .filter(|end| *end <= len)
            .ok_or_else(|| MetaReadErr::Unknown("ZIP 中央目录记录越界".into()))?;
    }
}

pub(super) fn bisect_metadata_file(
    path: &Path,
    name_display: &str,
    prog: &Progress,
    loader: Option<&str>,
) -> Result<BisectFileMeta, String> {
    let inner = (|| -> Result<BisectFileMeta, MetaReadErr> {
        let (file, _) = cloning::open_plain_file(path, "Mod 文件").map_err(|e| match e {
            cloning::FsErr::Cancelled => MetaReadErr::Cancelled,
            cloning::FsErr::Link(m) | cloning::FsErr::Missing(m) | cloning::FsErr::Other(m) => {
                MetaReadErr::Unknown(m)
            }
        })?;
        let mut central = file
            .try_clone()
            .map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        let mut zip = zip::ZipArchive::new(file)
            .map_err(|e| MetaReadErr::Unknown(format!("不是有效的 JAR/ZIP：{e}")))?;
        let raw_count =
            physical_central_entry_count(&mut central, zip.central_directory_start(), prog)?;
        if raw_count != zip.len() {
            return Err(MetaReadErr::Unknown(
                "ZIP 内存在重复文件名或中央目录声明异常".into(),
            ));
        }
        if zip.len() > MAX_ZIP_ENTRIES {
            return Err(MetaReadErr::Unknown(format!(
                "ZIP 条目数超过 {MAX_ZIP_ENTRIES} 上限"
            )));
        }
        let names: Vec<String> = zip.file_names().map(str::to_string).collect();
        let jar_in_jar = names
            .iter()
            .any(|name| name.eq_ignore_ascii_case("META-INF/jarjar/metadata.json"));
        let mut slots: BTreeMap<ModFmt, Vec<usize>> = BTreeMap::new();
        for fmt in ALL_FORMATS {
            let want = fmt.filename();
            let mut hits = Vec::new();
            for (i, name) in names.iter().enumerate() {
                if name.eq_ignore_ascii_case(want) {
                    hits.push(i);
                }
            }
            if !hits.is_empty() {
                slots.insert(fmt, hits);
            }
        }
        let texts = read_metadata(&mut zip, &slots, prog)?;
        let (selected_formats, cross_format_issue) =
            select_formats(&texts, loader).map_err(MetaReadErr::Unknown)?;
        let mut merged: BTreeMap<String, BisectModDecl> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        for fmt in &selected_formats {
            let Some(text) = texts.get(fmt) else {
                continue;
            };
            let decls = parse_format(*fmt, text).map_err(|e| {
                MetaReadErr::Unknown(format!("{} 元数据无法解析：{e}", fmt.label()))
            })?;
            for decl in decls {
                if let Some(prev) = merged.get_mut(&decl.id) {
                    if prev.version != decl.version {
                        prev.version = None;
                        prev.uncertain =
                            Some("同一 JAR 内同一声明在多种元数据中版本不一致".into());
                    }
                    prev.provides.extend(decl.provides);
                    prev.depends.extend(decl.depends);
                    prev.nested |= decl.nested;
                    if decl.uncertain.is_some() && prev.uncertain.is_none() {
                        prev.uncertain = decl.uncertain;
                    }
                } else {
                    order.push(decl.id.clone());
                    merged.insert(decl.id.clone(), decl);
                }
            }
        }
        if merged.is_empty() {
            return Err(MetaReadErr::Unknown(format!(
                "{name_display} 未从中解析出任何 Mod ID"
            )));
        }
        let mut decls = Vec::new();
        for id in order {
            if let Some(mut d) = merged.remove(&id) {
                d.nested |= jar_in_jar;
                decls.push(d);
            }
        }
        let formats = selected_formats
            .iter()
            .map(|f| f.label().to_string())
            .collect();
        let legacy_mcmod = selected_formats
            .iter()
            .any(|f| matches!(*f, ModFmt::Mcmod));
        Ok(BisectFileMeta {
            decls,
            cross_format_issue,
            formats,
            legacy_mcmod,
        })
    })();
    match inner {
        Ok(v) => Ok(v),
        Err(MetaReadErr::Unknown(m)) => Err(m),
        Err(MetaReadErr::Cancelled) => Err("已取消".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_read_is_bounded_and_rejects_hardlink() {
        let base = std::env::temp_dir().join(format!(
            "glaze-bisect-override-{}",
            uuid::Uuid::new_v4()
        ));
        let game = base.join("game");
        let parent = game.join("versions/Inst/glaze");
        fs::create_dir_all(&parent).unwrap();
        let config = parent.join("config.json");
        assert!(read_instance_override_snapshot(&game, "Inst")
            .unwrap()
            .is_none());
        fs::write(&config, br#"{"schema":1,"width":900}"#).unwrap();
        assert_eq!(
            read_instance_override_snapshot(&game, "Inst")
                .unwrap()
                .unwrap()
                .0
                .width,
            Some(900)
        );
        fs::write(&config, vec![b' '; (MAX_OVERRIDE + 1) as usize]).unwrap();
        assert!(read_instance_override_snapshot(&game, "Inst").is_err());
        fs::remove_file(&config).unwrap();
        let outside = base.join("sentinel.json");
        fs::write(&outside, br#"{"schema":1,"width":666}"#).unwrap();
        fs::hard_link(&outside, &config).unwrap();
        assert!(read_instance_override_snapshot(&game, "Inst").is_err());
        assert_eq!(fs::read(&outside).unwrap(), br#"{"schema":1,"width":666}"#);
        fs::remove_dir_all(&base).unwrap();
    }
}
