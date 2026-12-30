//! G10：整合包升级（旧实例只读）。
//!
//! 本地选包 → 同卷隐藏暂存根内导入新版包内容 → 比较两份实例差异并生成预览 →
//! 用户确认后仅一次无覆盖发布到新实例。旧实例、共享 libraries/assets 与全局游戏根
//! 状态都不在写入范围内；暂存计划取消/失效时只清理本事务创建并记录的条目。

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[cfg(windows)]
use super::{delete_dir_checked, delete_file_checked};
use super::super::saves::{SaveError, SessionLockGuard};
use super::{
    absolute_root, canonical_child, check_target_available_plan, clone_mutex,
    create_staging_dir_with_prefix, directory_id, extract_inherits, file_identity_links,
    is_already_exists_error, is_reparse, open_plain_dir, open_plain_dir_locked, open_plain_file,
    plan_clone, platform_publish_supported, push_generated, read_plain_file_with_snap, rel_to_path,
    rename_dir_no_replace, resolve_mc_version, safe_component, validate_source_name,
    validate_target_name, verify_source_snapshot, verify_target_free, ChainNode, CloneError,
    ClonePlan, DirErr, DirRef, Faults, FileId, FileSnap, FileSource, FsErr, OutFile, StagingGuard,
};
use crate::mc::modpack;
use crate::mc::mods::batch;
use crate::mc::{loader, manifest};
use crate::net::Progress;
use crate::report::Emitter;
use crate::settings::Settings;

const UPGRADE_STAGE_PREFIX: &str = ".glaze-upgrade-";
const CHUNK: usize = 64 * 1024;
const RECONFIRM: &str = "升级计划已过期：源实例、暂存目标或底座发生变化，请重新预览";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpgradePreview {
    pub source: String,
    pub target: String,
    pub old_pack: String,
    pub old_version: String,
    pub new_pack: String,
    pub new_version: String,
    pub origin: String,
    pub mc: String,
    pub loader: String,
    pub worlds: Vec<String>,
    pub config_conflicts: Vec<String>,
    pub old_only_configs: Vec<String>,
    pub changes: Vec<String>,
    pub missing: Vec<String>,
    pub warnings: Vec<String>,
    pub required_bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpgradeError {
    Cancelled,
    Changed(String),
    Failed(String),
}

fn failed(msg: impl Into<String>) -> UpgradeError {
    UpgradeError::Failed(msg.into())
}

fn changed(msg: impl Into<String>) -> UpgradeError {
    UpgradeError::Changed(msg.into())
}

fn cancel_check(prog: &Progress) -> Result<(), UpgradeError> {
    if prog.cancelled() {
        Err(UpgradeError::Cancelled)
    } else {
        Ok(())
    }
}

fn map_clone(e: CloneError) -> UpgradeError {
    match e {
        CloneError::Cancelled => UpgradeError::Cancelled,
        CloneError::Changed(m) => UpgradeError::Changed(m),
        CloneError::Failed(m) => UpgradeError::Failed(m),
    }
}

fn map_save(e: SaveError) -> UpgradeError {
    match e {
        SaveError::Cancelled => UpgradeError::Cancelled,
        SaveError::Changed(m)
        | SaveError::Busy(m)
        | SaveError::InvalidBackup(m)
        | SaveError::Failed(m) => UpgradeError::Failed(m),
    }
}

fn map_pack_err(e: String, prog: &Progress) -> UpgradeError {
    if prog.cancelled() || e.contains("取消") {
        UpgradeError::Cancelled
    } else {
        UpgradeError::Failed(e)
    }
}

fn map_fs_plan(e: FsErr, what: &str) -> UpgradeError {
    match e {
        FsErr::Cancelled => UpgradeError::Cancelled,
        FsErr::Link(m) | FsErr::Other(m) => failed(format!("{what}：{m}")),
        FsErr::Missing(m) => changed(format!("{RECONFIRM}（{what}缺失：{m}）")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UpEntry {
    Dir,
    File(FileSnap),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TreeScan {
    entries: BTreeMap<String, UpEntry>,
    dir_ids: BTreeMap<String, (u64, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExpectedEntry {
    Dir,
    File { size: u64, sha: [u8; 32] },
}

type BeforePublishHook = Box<dyn FnOnce(&Path)>;
type BaseMatch = (String, ClonePlan, Option<(loader::Kind, String)>);
type ConflictOld = (String, FileSnap);

#[derive(Default)]
struct UpgradeFaults {
    free_bytes: Option<u64>,
    base_write_fail_at: Option<usize>,
    old_write_fail_at: Option<usize>,
    apply_write_fail_at: Option<usize>,
    before_publish: Option<BeforePublishHook>,
}

pub(crate) struct UpgradePlan {
    preview: UpgradePreview,
    target: String,
    game_root: PathBuf,
    root_ref: DirRef,
    versions_ref: DirRef,
    versions_path: PathBuf,
    source_ref: DirRef,
    source_path: PathBuf,
    source_canon: PathBuf,
    base_plan: ClonePlan,
    old_scan: TreeScan,
    stage_path: PathBuf,
    stage_canon: PathBuf,
    guard: Option<StagingGuard>,
    target_canon: PathBuf,
    target_scan: TreeScan,
    expected_target: BTreeMap<String, ExpectedEntry>,
    conflict_old: BTreeMap<String, ConflictOld>,
}

impl std::fmt::Debug for UpgradePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpgradePlan")
            .field("preview", &self.preview)
            .finish_non_exhaustive()
    }
}

impl UpgradePlan {
    pub(crate) fn preview(&self) -> &UpgradePreview {
        &self.preview
    }
}

impl Drop for UpgradePlan {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            if let Some(residual) = cleanup_guard(&mut guard) {
                crate::log_warn!(
                    "升级计划已释放，但暂存目录清理失败，残留路径：{}",
                    residual.display()
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 只读树快照与校验
// ---------------------------------------------------------------------------

fn scan_tree(
    root_path: &Path,
    root_canon: &Path,
    what: &str,
    prog: &Progress,
) -> Result<TreeScan, UpgradeError> {
    cancel_check(prog)?;
    let (root_handle, root_id, actual_canon) = match open_plain_dir(root_path, what) {
        Ok(v) => v,
        Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
        Err(DirErr::Gone(m)) => return Err(changed(format!("{RECONFIRM}（{what}缺失：{m}）"))),
    };
    drop(root_handle);
    if actual_canon != root_canon {
        return Err(changed(format!("{RECONFIRM}（{what}路径已被替换）")));
    }
    let mut scan = TreeScan {
        entries: BTreeMap::new(),
        dir_ids: BTreeMap::new(),
    };
    scan.dir_ids.insert(String::new(), root_id);
    walk_scan(root_path, root_canon, "", &mut scan, what, prog)?;
    let mut lower: HashSet<String> = HashSet::new();
    for rel in scan.entries.keys() {
        for seg in rel.split('/') {
            crate::mc::install::safe_fs::validate_segment(seg)
                .map_err(|e| failed(format!("{what}路径 {rel} 不安全：{e}")))?;
        }
        if !lower.insert(rel.to_lowercase()) {
            return Err(failed(format!("{what}存在大小写碰撞路径：{rel}")));
        }
    }
    Ok(scan)
}

fn walk_scan(
    dir: &Path,
    root_canon: &Path,
    rel: &str,
    out: &mut TreeScan,
    what: &str,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    cancel_check(prog)?;
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(changed(format!("{RECONFIRM}（{what}目录缺失）")))
        }
        Err(e) => return Err(failed(format!("读取{what}失败 {}：{e}", dir.display()))),
    };
    let mut entries = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| failed(format!("读取{what}失败 {}：{e}", dir.display())))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        cancel_check(prog)?;
        let os_name = entry.file_name();
        let name = os_name
            .to_str()
            .ok_or_else(|| failed(format!("{what}包含无法识别的文件名：{}", dir.display())))?;
        if !validate_rel_name(name) {
            return Err(failed(format!(
                "{what}包含非法文件名：{}",
                entry.path().display()
            )));
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(changed(format!("{RECONFIRM}（{what}条目已消失）")))
            }
            Err(e) => return Err(failed(format!("检查{what}条目失败 {}：{e}", path.display()))),
        };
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
            let (handle, id, canonical) = match open_plain_dir(&path, what) {
                Ok(v) => v,
                Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
                Err(DirErr::Gone(m)) => {
                    return Err(changed(format!("{RECONFIRM}（{what}目录缺失：{m}）")))
                }
            };
            drop(handle);
            if canonical != canonical_child(root_canon, &child_rel) {
                return Err(failed(format!("{what}路径异常：{child_rel}")));
            }
            out.dir_ids.insert(child_rel.clone(), id);
            out.entries.insert(child_rel.clone(), UpEntry::Dir);
            walk_scan(&path, root_canon, &child_rel, out, what, prog)?;
        } else if meta.is_file() {
            let (mut file, _) = open_plain_file(&path, what).map_err(|e| map_fs_plan(e, what))?;
            let (id, links) = file_identity_links(&file).map_err(|e| {
                failed(format!("读取{what}身份失败 {}：{e}", path.display()))
            })?;
            if links != 1 {
                return Err(failed(format!(
                    "{what}包含硬链接或链接数异常，已拒绝：{child_rel}"
                )));
            }
            let mut hasher = Sha256::new();
            let mut buf = [0u8; CHUNK];
            let mut total = 0u64;
            loop {
                cancel_check(prog)?;
                let n = file
                    .read(&mut buf)
                    .map_err(|e| failed(format!("读取{what}失败 {}：{e}", path.display())))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                total = total
                    .checked_add(n as u64)
                    .ok_or_else(|| failed(format!("{what}大小溢出")))?;
            }
            let sha: [u8; 32] = hasher.finalize().into();
            out.entries.insert(
                child_rel,
                UpEntry::File(FileSnap {
                    size: total,
                    sha,
                    id,
                }),
            );
        } else {
            return Err(failed(format!(
                "{what}包含不支持的条目类型：{}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_rel_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
}

fn verify_tree(
    root_path: &Path,
    root_canon: &Path,
    expected: &TreeScan,
    what: &str,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    let current = scan_tree(root_path, root_canon, what, prog)?;
    if &current != expected {
        return Err(changed(format!("{RECONFIRM}（{what}内容已变化）")));
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn short_sha(sha: &[u8; 32]) -> String {
    hex(&sha[..6])
}

// ---------------------------------------------------------------------------
// 底座匹配：只复用 MC 与加载器种类/版本完全一致的现有实例
// ---------------------------------------------------------------------------

fn norm_loader_ver(kind: loader::Kind, ver: &str, mc: &str) -> String {
    let ver = ver.trim();
    match kind {
        loader::Kind::Forge | loader::Kind::NeoForge => {
            let prefix = format!("{mc}-");
            ver.strip_prefix(prefix.as_str()).unwrap_or(ver).to_string()
        }
        _ => ver.to_string(),
    }
}

fn loader_from_library(name: &str, mc: &str) -> Option<(loader::Kind, String)> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let artifact = format!("{}:{}", parts[0], parts[1]);
    let raw = parts[2].trim();
    if raw.is_empty() {
        return None;
    }
    let (kind, ver) = match artifact.as_str() {
        "net.fabricmc:fabric-loader" => (loader::Kind::Fabric, raw.to_string()),
        "org.quiltmc:quilt-loader" => (loader::Kind::Quilt, raw.to_string()),
        "net.neoforged:neoforge" => (loader::Kind::NeoForge, raw.to_string()),
        "net.neoforged:forge" => (loader::Kind::NeoForge, raw.to_string()),
        "net.neoforged:fmlloader" => (loader::Kind::NeoForge, raw.to_string()),
        "net.minecraftforge:forge" => (loader::Kind::Forge, raw.to_string()),
        "net.minecraftforge:fmlloader" => (loader::Kind::Forge, raw.to_string()),
        _ => return None,
    };
    Some((kind, norm_loader_ver(kind, &ver, mc)))
}

fn loader_from_value(value: &Value, mc: &str) -> Result<Option<(loader::Kind, String)>, String> {
    let mut found: Option<(loader::Kind, String)> = None;
    if let Some(libs) = value.get("libraries").and_then(Value::as_array) {
        for lib in libs {
            let Some(name) = lib.get("name").and_then(Value::as_str) else {
                continue;
            };
            if let Some(found_loader) = loader_from_library(name, mc) {
                if let Some(prev) = &found {
                    if prev != &found_loader {
                        return Err("底座版本 JSON 的加载器信息存在冲突".into());
                    }
                } else {
                    found = Some(found_loader);
                }
            }
        }
    }
    if found.is_some() {
        return Ok(found);
    }
    let main = value
        .get("mainClass")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if main == "net.minecraft.client.main.main" {
        Ok(None)
    } else if main.contains("fabric")
        || main.contains("quilt")
        || main.contains("forge")
        || main.contains("bootstraplauncher")
        || main.contains("modlauncher")
        || main.contains("launchwrapper")
    {
        Err("底座版本 JSON 声明了加载器但无法确认确切版本".into())
    } else {
        Err("无法从底座版本 JSON 确认加载器".into())
    }
}

fn probe_candidate(
    versions_path: &Path,
    id: &str,
) -> Option<(String, Option<(loader::Kind, String)>)> {
    if !safe_component(id) || crate::mc::install::safe_fs::validate_segment(id).is_err() {
        return None;
    }
    let json_path = versions_path.join(id).join(format!("{id}.json"));
    let (bytes, _) = read_plain_file_with_snap(&json_path, "底座版本文件").ok()?;
    let source_value: Value = serde_json::from_slice(&bytes).ok()?;
    if !source_value.is_object() {
        return None;
    }
    let mut chain: Vec<ChainNode> = vec![ChainNode {
        id: id.to_string(),
        value: source_value.clone(),
    }];
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(id.to_lowercase());
    let mut current = source_value.clone();
    while let Some(parent_id) = extract_inherits(&current).ok()? {
        if chain.len() > 128 || !safe_component(&parent_id) {
            return None;
        }
        if crate::mc::install::safe_fs::validate_segment(&parent_id).is_err()
            || !visited.insert(parent_id.to_lowercase())
        {
            return None;
        }
        let parent_path = versions_path
            .join(&parent_id)
            .join(format!("{parent_id}.json"));
        let (pbytes, _) = read_plain_file_with_snap(&parent_path, "继承父版本文件").ok()?;
        let pval: Value = serde_json::from_slice(&pbytes).ok()?;
        if !pval.is_object() {
            return None;
        }
        chain.push(ChainNode {
            id: parent_id,
            value: pval.clone(),
        });
        current = pval;
    }
    let manifest_path = versions_path
        .join(id)
        .join("glaze")
        .join("install.json");
    let manifest_value = read_plain_file_with_snap(&manifest_path, "底座安装清单")
        .ok()
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok());
    let mc = resolve_mc_version(&source_value, &chain, manifest_value.as_ref())?;
    let mut loader_found: Option<(loader::Kind, String)> = None;
    for node in &chain {
        match loader_from_value(&node.value, &mc) {
            Ok(Some(found)) => {
                if let Some(prev) = &loader_found {
                    if prev != &found {
                        return None;
                    }
                } else {
                    loader_found = Some(found);
                }
            }
            Ok(None) => {}
            Err(_) => return None,
        }
    }
    Some((mc, loader_found))
}

fn format_loader(loader: &Option<(loader::Kind, String)>) -> String {
    match loader {
        Some((kind, ver)) => format!("{} {ver}", kind.label()),
        None => "无".into(),
    }
}

fn package_loader_matches(
    found: &Option<(loader::Kind, String)>,
    wanted: &Option<(loader::Kind, String)>,
    mc: &str,
) -> bool {
    match (found, wanted) {
        (None, None) => true,
        (Some((fk, fv)), Some((wk, wv))) => {
            fk == wk && norm_loader_ver(*fk, fv, mc) == norm_loader_ver(*wk, wv, mc)
        }
        _ => false,
    }
}

fn find_matching_base(
    game_root: &Path,
    versions_path: &Path,
    info: &modpack::UpgradePackInfo,
    target: &str,
    prog: &Progress,
) -> Result<BaseMatch, UpgradeError> {
    let rd = fs::read_dir(versions_path).map_err(|e| {
        failed(format!(
            "读取版本目录失败 {}：{e}",
            versions_path.display()
        ))
    })?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| {
            failed(format!(
                "读取版本目录失败 {}：{e}",
                versions_path.display()
            ))
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        names.push(name);
    }
    names.sort();
    let mut last_error: Option<String> = None;
    for name in names {
        cancel_check(prog)?;
        if name.eq_ignore_ascii_case(target) {
            continue;
        }
        let dir = versions_path.join(&name);
        let meta = match fs::symlink_metadata(&dir) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_dir() || is_reparse(&meta) || meta.file_type().is_symlink() {
            continue;
        }
        let Some((mc, found_loader)) = probe_candidate(versions_path, &name) else {
            continue;
        };
        if mc != info.mc || !package_loader_matches(&found_loader, &info.loader, &info.mc) {
            continue;
        }
        let plan = match plan_clone(game_root, &name, target, false, prog) {
            Ok(p) => p,
            Err(e) => {
                last_error = Some(format!("底座 {name} 无法安全复用：{}", clone_err_text(e)));
                continue;
            }
        };
        // 复验 G08 生成的合并 JSON 与包要求完全一致，绝不使用旧加载器冒充新版。
        let Some(vbytes) = plan
            .snap
            .outputs
            .iter()
            .find(|o| o.rel == format!("{target}.json"))
            .and_then(|o| match &o.source {
                FileSource::Bytes(b) => Some(b.clone()),
                _ => None,
            })
        else {
            last_error = Some(format!("底座 {name} 没有生成有效的版本 JSON"));
            continue;
        };
        let Ok(vval) = serde_json::from_slice::<Value>(&vbytes) else {
            last_error = Some(format!("底座 {name} 生成的版本 JSON 无法解析"));
            continue;
        };
        let vmc = vval
            .get("clientVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if vmc != info.mc {
            last_error = Some(format!("底座 {name} 的 Minecraft 版本与目标包不一致"));
            continue;
        }
        let vloader = match loader_from_value(&vval, &info.mc) {
            Ok(v) => v,
            Err(e) => {
                last_error = Some(format!("底座 {name} 的加载器无法确认：{e}"));
                continue;
            }
        };
        if !package_loader_matches(&vloader, &info.loader, &info.mc) {
            last_error = Some(format!("底座 {name} 的加载器与目标包不一致"));
            continue;
        }
        return Ok((name, plan, vloader));
    }
    let wanted = format_loader(&info.loader);
    let detail = match last_error {
        Some(e) => format!("；{e}"),
        None => String::new(),
    };
    Err(failed(format!(
        "未找到与目标整合包完全一致的现有底座（Minecraft {}，加载器 {}）。为避免用旧加载器冒充新版或修改全局游戏目录，已安全拒绝；请先安装该版本的底座后再升级{detail}",
        info.mc, wanted
    )))
}

fn clone_err_text(e: CloneError) -> String {
    match e {
        CloneError::Cancelled => "已取消".into(),
        CloneError::Changed(m) | CloneError::Failed(m) => m,
    }
}

// ---------------------------------------------------------------------------
// 目标 manifest
// ---------------------------------------------------------------------------

fn output_bytes(plan: &ClonePlan, rel: &str) -> Option<Vec<u8>> {
    plan.snap
        .outputs
        .iter()
        .find(|o| o.rel == rel)
        .and_then(|o| match &o.source {
            FileSource::Bytes(b) => Some(b.clone()),
            _ => None,
        })
}

fn build_target_manifest(
    base_plan: &ClonePlan,
    target: &str,
    info: &modpack::UpgradePackInfo,
    actual_loader: &Option<(loader::Kind, String)>,
) -> Result<Vec<u8>, UpgradeError> {
    let mut m: manifest::InstallManifest = output_bytes(base_plan, "glaze/install.json")
        .and_then(|b| serde_json::from_slice::<manifest::InstallManifest>(&b).ok())
        .unwrap_or_default();
    if m.asset_index.trim().is_empty() {
        if let Some(bytes) = output_bytes(base_plan, &format!("{target}.json")) {
            if let Ok(v) = serde_json::from_slice::<crate::mc::model::VersionJson>(&bytes) {
                m.asset_index = v.assets;
            }
        }
    }
    m.schema = 1;
    m.source = "modpack".into();
    m.pack_name = info.pack_name.clone();
    m.pack_version = info.pack_version.clone();
    m.loader = actual_loader.as_ref().map(|(kind, ver)| manifest::LoaderInfo {
        kind: kind.name().to_string(),
        version: ver.clone(),
    });
    if m.base_id.trim().is_empty() {
        m.base_id = info.mc.clone();
    }
    m.mc_version = info.mc.clone();
    m.installed_at = manifest::now_iso();
    serde_json::to_vec_pretty(&m)
        .map_err(|e| failed(format!("序列化新实例安装清单失败：{e}")))
}

// ---------------------------------------------------------------------------
// 差异分析与旧数据映射
// ---------------------------------------------------------------------------

fn is_managed_top(rel: &str, id: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let first = lower.split('/').next().unwrap_or("");
    let self_json = format!("{}.json", id.to_lowercase());
    let self_jar = format!("{}.jar", id.to_lowercase());
    matches!(first, "glaze" | "natives" | "pcl")
        || first.starts_with(".glaze-")
        || first == self_json
        || first == self_jar
}

fn fold_case(s: &str) -> String {
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s.to_string()
    }
}

fn name_matches(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

#[derive(Default)]
struct SpecialRoots {
    saves: Option<String>,
    config: Option<String>,
    defaultconfigs: Option<String>,
    options: Option<String>,
}

fn top_entry(entries: &BTreeMap<String, UpEntry>, wanted: &str) -> Option<String> {
    entries
        .keys()
        .find(|k| !k.contains('/') && name_matches(k, wanted))
        .cloned()
}

fn special_roots(entries: &BTreeMap<String, UpEntry>) -> SpecialRoots {
    SpecialRoots {
        saves: top_entry(entries, "saves"),
        config: top_entry(entries, "config"),
        defaultconfigs: top_entry(entries, "defaultconfigs"),
        options: top_entry(entries, "options.txt"),
    }
}

fn rel_in_root(rel: &str, root: &Option<String>) -> bool {
    let Some(root) = root.as_deref() else { return false };
    rel == root || rel.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

fn is_config_in(rel: &str, roots: &SpecialRoots) -> bool {
    rel_in_root(rel, &roots.config)
        || rel_in_root(rel, &roots.defaultconfigs)
        || roots.options.as_deref() == Some(rel)
}

fn worlds_from(entries: &BTreeMap<String, UpEntry>, saves: &Option<String>) -> BTreeMap<String, ()> {
    let mut out = BTreeMap::new();
    let Some(root) = saves else { return out };
    let prefix = format!("{root}/");
    for rel in entries.keys() {
        let Some(rest) = rel.strip_prefix(prefix.as_str()) else {
            continue;
        };
        let name = rest.split('/').next().unwrap_or("");
        if !name.is_empty() {
            out.insert(name.to_string(), ());
        }
    }
    out
}

fn find_child_ci(dir: &Path, name: &str) -> Result<Option<String>, UpgradeError> {
    let rd = fs::read_dir(dir)
        .map_err(|e| failed(format!("读取目录失败 {}：{e}", dir.display())))?;
    let mut found: Option<String> = None;
    for entry in rd {
        let entry = entry.map_err(|e| failed(format!("读取目录失败：{e}")))?;
        let Some(found_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name_matches(&found_name, name) {
            if found.is_some() {
                return Err(failed(format!(
                    "目录 {} 存在大小写歧义条目：{name}",
                    dir.display()
                )));
            }
            found = Some(found_name);
        }
    }
    Ok(found)
}

fn check_old_worlds_free(source_path: &Path) -> Result<(), UpgradeError> {
    let Some(saves_name) = find_child_ci(source_path, "saves")? else {
        return Ok(());
    };
    let saves = source_path.join(&saves_name);
    let meta = match fs::symlink_metadata(&saves) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(failed(format!(
                "检查旧存档目录失败 {}：{e}",
                saves.display()
            )))
        }
    };
    if is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(failed("旧存档目录是符号链接或联接点，已拒绝"));
    }
    if !meta.is_dir() {
        return Err(failed("旧存档路径不是普通目录"));
    }
    let rd = fs::read_dir(&saves)
        .map_err(|e| failed(format!("读取旧存档目录失败 {}：{e}", saves.display())))?;
    let mut entries = Vec::new();
    for entry in rd {
        entries.push(entry.map_err(|e| failed(format!("读取旧存档目录失败：{e}")))?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| failed(format!("检查旧存档条目失败 {}：{e}", path.display())))?;
        if is_reparse(&meta) || meta.file_type().is_symlink() {
            return Err(failed(format!(
                "旧存档目录包含符号链接或联接点，已拒绝：{}",
                path.display()
            )));
        }
        if meta.is_dir() {
            let lock = SessionLockGuard::acquire(&path, "旧存档").map_err(map_save)?;
            drop(lock);
        }
    }
    Ok(())
}

fn old_world_paths(scan: &TreeScan, source_path: &Path) -> Result<Vec<PathBuf>, UpgradeError> {
    let roots = special_roots(&scan.entries);
    let Some(root) = roots.saves else {
        return Ok(Vec::new());
    };
    let prefix = format!("{root}/");
    let mut out = Vec::new();
    for rel in scan.dir_ids.keys() {
        if rel.is_empty() {
            continue;
        }
        let Some(rest) = rel.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if !rest.contains('/') && matches!(scan.entries.get(rel), Some(UpEntry::Dir)) {
            out.push(rel_to_path(source_path, rel));
        }
    }
    out.sort();
    Ok(out)
}

struct OldAnalysis {
    worlds: Vec<String>,
    config_conflicts: Vec<String>,
    old_only_configs: Vec<String>,
    changes: Vec<String>,
    warnings: Vec<String>,
    copy_old_to_new: Vec<(String, String, FileSnap)>,
    copy_dirs: Vec<(String, String)>,
    copy_bytes: u64,
    conflict_old: BTreeMap<String, ConflictOld>,
}

fn analyze_trees(
    old_scan: &TreeScan,
    new_scan: &TreeScan,
    old_id: &str,
    new_id: &str,
) -> Result<OldAnalysis, UpgradeError> {
    let old_entries = &old_scan.entries;
    let new_entries = &new_scan.entries;
    let mut out = OldAnalysis {
        worlds: Vec::new(),
        config_conflicts: Vec::new(),
        old_only_configs: Vec::new(),
        changes: Vec::new(),
        warnings: Vec::new(),
        copy_old_to_new: Vec::new(),
        copy_dirs: Vec::new(),
        copy_bytes: 0,
        conflict_old: BTreeMap::new(),
    };
    let old_roots = special_roots(old_entries);
    let new_roots = special_roots(new_entries);
    let mut new_lower: BTreeMap<String, String> = BTreeMap::new();
    let mut old_lower: BTreeMap<String, String> = BTreeMap::new();
    for rel in new_entries.keys() {
        new_lower.insert(fold_case(rel), rel.clone());
    }
    for rel in old_entries.keys() {
        old_lower.insert(fold_case(rel), rel.clone());
    }

    // ---- 存档：旧世界默认复制；同名则保留双方并给出明确的新副本名 ----
    let old_worlds = worlds_from(old_entries, &old_roots.saves);
    let new_worlds = worlds_from(new_entries, &new_roots.saves);
    if let Some(root) = new_roots.saves.as_ref().filter(|root| {
        !old_worlds.is_empty() && !matches!(new_entries.get(root.as_str()), Some(UpEntry::Dir))
    }) {
        return Err(failed(format!(
            "存档路径类型冲突：新版 {root} 不是普通目录"
        )));
    }
    let dest_saves_root = new_roots
        .saves
        .clone()
        .or_else(|| old_roots.saves.clone());
    let mut used_world_lower: HashSet<String> =
        new_worlds.keys().map(|s| fold_case(s)).collect();
    for name in old_worlds.keys() {
        let dest_saves_root = dest_saves_root
            .as_ref()
            .ok_or_else(|| failed("内部错误：缺少存档根目录拼写"))?;
        let mut copy_name = name.clone();
        if used_world_lower.contains(&fold_case(&copy_name)) {
            let base = format!("{name} (旧实例)");
            copy_name = base.clone();
            let mut n = 2usize;
            while used_world_lower.contains(&fold_case(&copy_name)) {
                copy_name = format!("{name} (旧实例 {n})");
                n += 1;
                if n > 999 {
                    return Err(failed(format!("无法为旧存档 {name} 生成安全的副本名")));
                }
            }
            crate::mc::install::safe_fs::validate_segment(&copy_name)
                .map_err(|e| failed(format!("旧存档副本名不安全：{e}")))?;
            out.warnings.push(format!(
                "旧存档 {name} 与新版同名，将作为新副本 {copy_name} 保留双方。"
            ));
            out.worlds
                .push(format!("{name} → {copy_name}（同名世界保留双方）"));
        } else {
            out.worlds.push(name.clone());
        }
        used_world_lower.insert(fold_case(&copy_name));
        let old_saves = old_roots
            .saves
            .as_ref()
            .ok_or_else(|| failed("内部错误：缺少旧存档根目录"))?;
        let prefix = format!("{old_saves}/{name}");
        let prefix_slash = format!("{prefix}/");
        for old_rel in old_entries.keys() {
            let tail = if old_rel.as_str() == prefix.as_str() {
                ""
            } else if let Some(t) = old_rel.as_str().strip_prefix(prefix_slash.as_str()) {
                t
            } else {
                continue;
            };
            let dest_world = format!("{dest_saves_root}/{copy_name}");
            let new_rel = if tail.is_empty() {
                dest_world
            } else {
                format!("{dest_world}/{tail}")
            };
            let Some(entry) = old_entries.get(old_rel.as_str()) else {
                continue;
            };
            match entry {
                UpEntry::Dir => out.copy_dirs.push((old_rel.clone(), new_rel)),
                UpEntry::File(snap) => {
                    out.copy_bytes = out
                        .copy_bytes
                        .checked_add(snap.size)
                        .ok_or_else(|| failed("旧存档复制大小溢出"))?;
                    out.copy_old_to_new
                        .push((old_rel.clone(), new_rel, snap.clone()));
                }
            }
        }
    }
    for name in new_worlds.keys() {
        out.worlds.push(format!("{name}（新版自带）"));
    }

    // ---- 配置：旧独有默认复制；同名不同内容列为可选冲突 ----
    let mut old_config_paths: Vec<&String> = old_entries
        .keys()
        .filter(|rel| is_config_in(rel.as_str(), &old_roots) && !is_managed_top(rel.as_str(), old_id))
        .collect();
    old_config_paths.sort();
    for rel in old_config_paths {
        let old_entry = old_entries
            .get(rel.as_str())
            .ok_or_else(|| failed("内部错误：旧配置路径缺失"))?;
        let key = fold_case(rel);
        if let Some(dest_rel) = new_lower.get(&key) {
            let new_entry = new_entries
                .get(dest_rel.as_str())
                .ok_or_else(|| failed("内部错误：新版配置路径缺失"))?;
            match (old_entry, new_entry) {
                (UpEntry::Dir, UpEntry::Dir) => {}
                (UpEntry::Dir, UpEntry::File(_)) => {
                    return Err(failed(format!(
                        "配置路径类型冲突：{dest_rel}（旧实例为目录，新版为文件）"
                    )))
                }
                (UpEntry::File(_), UpEntry::Dir) => {
                    return Err(failed(format!(
                        "配置路径类型冲突：{dest_rel}（旧实例为文件，新版为目录）"
                    )))
                }
                (UpEntry::File(old_snap), UpEntry::File(new_snap)) => {
                    if old_snap.size != new_snap.size || old_snap.sha != new_snap.sha {
                        out.config_conflicts.push(dest_rel.clone());
                        out.conflict_old
                            .insert(dest_rel.clone(), (rel.clone(), old_snap.clone()));
                    }
                }
            }
            continue;
        }
        let mut dest_rel = String::new();
        for seg in rel.split('/') {
            let candidate = if dest_rel.is_empty() {
                seg.to_string()
            } else {
                format!("{dest_rel}/{seg}")
            };
            dest_rel = new_lower
                .get(&fold_case(&candidate))
                .cloned()
                .unwrap_or(candidate);
        }
        match old_entry {
            UpEntry::Dir => out.copy_dirs.push((rel.clone(), dest_rel)),
            UpEntry::File(snap) => {
                out.old_only_configs.push(dest_rel.clone());
                out.copy_bytes = out
                    .copy_bytes
                    .checked_add(snap.size)
                    .ok_or_else(|| failed("旧配置复制大小溢出"))?;
                out.copy_old_to_new
                    .push((rel.clone(), dest_rel, snap.clone()));
            }
        }
    }
    out.config_conflicts.sort();
    out.old_only_configs.sort();

    // ---- 其他内容差异：按路径与摘要展示，不把旧 Mod/资源混入新版 ----
    let skip_saves = |rel: &str, roots: &SpecialRoots| -> bool {
        roots.saves.as_deref().is_some_and(|root| {
            rel == root
                || rel
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    };
    let mut all_keys: BTreeSet<&String> = BTreeSet::new();
    for rel in old_entries.keys() {
        if !is_managed_top(rel.as_str(), old_id) && !skip_saves(rel, &old_roots) {
            all_keys.insert(rel);
        }
    }
    for rel in new_entries.keys() {
        if !is_managed_top(rel.as_str(), new_id) && !skip_saves(rel, &new_roots) {
            all_keys.insert(rel);
        }
    }
    for rel in all_keys {
        let old = old_entries.get(rel.as_str());
        let new = new_entries.get(rel.as_str());
        let old_is_cfg = is_config_in(rel.as_str(), &old_roots);
        let new_is_cfg = is_config_in(rel.as_str(), &new_roots);
        if (old_is_cfg || new_is_cfg)
            && (old.is_some() || old_lower.contains_key(&fold_case(rel)))
        {
            // 配置冲突/旧独有/同名异拼写的配置已单独处理，不在 changes 重复。
            continue;
        }
        match (old, new) {
            (Some(UpEntry::File(o)), None) => out
                .changes
                .push(format!("旧独有：{rel}（sha256 {}）", short_sha(&o.sha))),
            (None, Some(UpEntry::File(n))) => out
                .changes
                .push(format!("新独有：{rel}（sha256 {}）", short_sha(&n.sha))),
            (Some(UpEntry::File(o)), Some(UpEntry::File(n))) => {
                if o.size != n.size || o.sha != n.sha {
                    out.changes.push(format!(
                        "同名不同内容：{rel}（旧 sha256 {} → 新 sha256 {}）",
                        short_sha(&o.sha),
                        short_sha(&n.sha)
                    ));
                }
            }
            (Some(UpEntry::Dir), Some(UpEntry::File(_))) => {
                out.changes
                    .push(format!("同名不同内容：{rel}（旧为目录，新为文件）"));
            }
            (Some(UpEntry::File(_)), Some(UpEntry::Dir)) => {
                out.changes
                    .push(format!("同名不同内容：{rel}（旧为文件，新为目录）"));
            }
            _ => {}
        }
    }
    out.changes.sort();
    Ok(out)
}

// ---------------------------------------------------------------------------
// 暂存输出构建与所有权
// ---------------------------------------------------------------------------

fn clone_source(src: &FileSource) -> FileSource {
    match src {
        FileSource::Copy { path, snap } => FileSource::Copy {
            path: path.clone(),
            snap: snap.clone(),
        },
        FileSource::Bytes(bytes) => FileSource::Bytes(bytes.clone()),
    }
}

fn add_parent_dirs(dirs: &mut BTreeSet<String>, rel: &str) {
    if let Some(pos) = rel.rfind('/') {
        let mut cur = &rel[..pos];
        loop {
            dirs.insert(cur.to_string());
            match cur.rfind('/') {
                Some(p) => cur = &cur[..p],
                None => break,
            }
        }
    }
}

fn build_base_outputs(
    target: &str,
    base_plan: &ClonePlan,
    manifest_bytes: Vec<u8>,
) -> Result<(Vec<OutFile>, BTreeSet<String>, u64), UpgradeError> {
    let mut outputs: Vec<OutFile> = Vec::new();
    let mut total = 0u64;
    let json_rel = format!("{target}.json");
    let jar_rel = format!("{target}.jar");
    for out in &base_plan.snap.outputs {
        if out.rel != json_rel
            && out.rel != jar_rel
            && out.rel != "natives"
            && !out.rel.starts_with("natives/")
        {
            continue;
        }
        total = total
            .checked_add(out.size)
            .ok_or_else(|| failed("底座复制大小溢出"))?;
        outputs.push(OutFile {
            rel: format!("versions/{target}/{}", out.rel),
            group: None,
            source: clone_source(&out.source),
            size: out.size,
            sha: out.sha,
            in_tree: out.in_tree,
        });
    }
    if !outputs.iter().any(|o| o.rel == format!("versions/{target}/{json_rel}"))
        || !outputs.iter().any(|o| o.rel == format!("versions/{target}/{jar_rel}"))
    {
        return Err(failed("底座缺少客户端 JSON/JAR，无法升级"));
    }
    let manifest_rel = format!("versions/{target}/glaze/install.json");
    total = total
        .checked_add(manifest_bytes.len() as u64)
        .ok_or_else(|| failed("底座复制大小溢出"))?;
    push_generated(&mut outputs, manifest_rel, None, manifest_bytes);
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert("versions".into());
    dirs.insert(format!("versions/{target}"));
    for out in &outputs {
        add_parent_dirs(&mut dirs, &out.rel);
    }
    for d in &base_plan.snap.dirs {
        if d.rel == "natives" || d.rel.starts_with("natives/") {
            let rel = format!("versions/{target}/{}", d.rel);
            add_parent_dirs(&mut dirs, &rel);
            dirs.insert(rel);
        }
    }
    Ok((outputs, dirs, total))
}

fn build_old_outputs(
    source_path: &Path,
    target: &str,
    analysis: &OldAnalysis,
) -> Result<(Vec<OutFile>, BTreeSet<String>, u64), UpgradeError> {
    let mut outputs = Vec::new();
    let mut total = 0u64;
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert("versions".into());
    dirs.insert(format!("versions/{target}"));
    for (old_rel, new_rel, snap) in &analysis.copy_old_to_new {
        total = total
            .checked_add(snap.size)
            .ok_or_else(|| failed("旧数据复制大小溢出"))?;
        let src_path = rel_to_path(source_path, old_rel);
        let out_rel = format!("versions/{target}/{new_rel}");
        add_parent_dirs(&mut dirs, &out_rel);
        outputs.push(OutFile {
            rel: out_rel,
            group: None,
            source: FileSource::Copy {
                path: src_path,
                snap: snap.clone(),
            },
            size: snap.size,
            sha: snap.sha,
            in_tree: true,
        });
    }
    for (_, new_rel) in &analysis.copy_dirs {
        let out_rel = format!("versions/{target}/{new_rel}");
        add_parent_dirs(&mut dirs, &out_rel);
        dirs.insert(out_rel);
    }
    Ok((outputs, dirs, total))
}

fn expected_insert(
    map: &mut BTreeMap<String, ExpectedEntry>,
    rel: String,
    entry: ExpectedEntry,
    source: &str,
) -> Result<(), UpgradeError> {
    match (map.get(&rel), &entry) {
        (Some(ExpectedEntry::Dir), ExpectedEntry::Dir) => Ok(()),
        (Some(_), _) => Err(failed(format!(
            "期望内容冲突：{source} 输出了重复路径 {rel}"
        ))),
        (None, _) => {
            map.insert(rel, entry);
            Ok(())
        }
    }
}

fn add_outputs_expected(
    map: &mut BTreeMap<String, ExpectedEntry>,
    target: &str,
    outputs: &[OutFile],
    source: &str,
) -> Result<(), UpgradeError> {
    let prefix = format!("versions/{target}/");
    for out in outputs {
        let Some(rel) = out.rel.strip_prefix(prefix.as_str()) else {
            if out.rel == format!("versions/{target}") {
                continue;
            }
            return Err(failed(format!("{source} 输出路径不在目标实例内：{}", out.rel)));
        };
        expected_insert(
            map,
            rel.to_string(),
            ExpectedEntry::File {
                size: out.size,
                sha: out.sha,
            },
            source,
        )?;
    }
    Ok(())
}

fn add_dirs_expected(
    map: &mut BTreeMap<String, ExpectedEntry>,
    target: &str,
    dirs: &BTreeSet<String>,
    source: &str,
) -> Result<(), UpgradeError> {
    let prefix = format!("versions/{target}/");
    for d in dirs {
        if d == &format!("versions/{target}") || d == "versions" {
            continue;
        }
        let Some(rel) = d.strip_prefix(prefix.as_str()) else {
            return Err(failed(format!("{source} 目录不在目标实例内：{d}")));
        };
        if rel.is_empty() {
            continue;
        }
        expected_insert(map, rel.to_string(), ExpectedEntry::Dir, source)?;
    }
    Ok(())
}

fn merge_expected(
    into: &mut BTreeMap<String, ExpectedEntry>,
    other: BTreeMap<String, ExpectedEntry>,
    source: &str,
) -> Result<(), UpgradeError> {
    for (rel, entry) in other {
        expected_insert(into, rel, entry, source)?;
    }
    Ok(())
}

fn validate_expected_paths(map: &BTreeMap<String, ExpectedEntry>) -> Result<(), UpgradeError> {
    let mut lower: BTreeMap<String, String> = BTreeMap::new();
    for rel in map.keys() {
        for seg in rel.split('/') {
            crate::mc::install::safe_fs::validate_segment(seg)
                .map_err(|e| failed(format!("期望路径 {rel} 不安全：{e}")))?;
        }
        let key = fold_case(rel);
        if let Some(prev) = lower.insert(key, rel.clone()) {
            return Err(failed(format!(
                "期望内容存在大小写碰撞路径：{prev} 与 {rel}"
            )));
        }
    }
    Ok(())
}

fn expected_bytes(map: &BTreeMap<String, ExpectedEntry>) -> Result<u64, UpgradeError> {
    map.values().try_fold(0u64, |sum, entry| -> Result<u64, UpgradeError> {
        match entry {
            ExpectedEntry::Dir => Ok(sum),
            ExpectedEntry::File { size, .. } => sum
                .checked_add(*size)
                .ok_or_else(|| failed("目标实例总大小溢出")),
        }
    })
}

fn ensure_space(
    root: &Path,
    needed: u64,
    what: &str,
    faults: &UpgradeFaults,
) -> Result<(), UpgradeError> {
    let free = faults.free_bytes.or_else(|| crate::util::free_space(root));
    if let Some(free) = free.filter(|&f| f < needed) {
        return Err(failed(format!(
            "磁盘空间不足，无法{what}：需要 {needed} 字节，可用 {free} 字节"
        )));
    }
    Ok(())
}

struct TempStage {
    id: (u64, u64),
    handle: fs::File,
}

struct StageWriter {
    stage_path: PathBuf,
    stage_canon: PathBuf,
    target: String,
    handles: BTreeMap<String, fs::File>,
    dir_ids: BTreeMap<String, (u64, u64)>,
    owned_dirs: Vec<(String, (u64, u64))>,
    owned_files: Vec<(String, FileId)>,
    expected: BTreeMap<String, ExpectedEntry>,
    temp_dirs: BTreeMap<PathBuf, TempStage>,
}

fn map_sink_io(rel: &str, e: std::io::Error) -> String {
    let space = matches!(e.raw_os_error(), Some(39) | Some(112))
        || (cfg!(unix) && e.raw_os_error() == Some(28));
    if space {
        format!("磁盘空间不足，写入暂存文件失败（{rel}）：{e}")
    } else {
        format!("写入暂存文件失败（{rel}）：{e}")
    }
}

impl StageWriter {
    fn new(
        guard: &StagingGuard,
        stage_path: &Path,
        stage_canon: &Path,
        target: &str,
    ) -> Result<Self, UpgradeError> {
        let mut handles = BTreeMap::new();
        let mut dir_ids = BTreeMap::new();
        let (root_handle, root_id, canonical) =
            match open_plain_dir_locked(stage_path, "暂存目录") {
                Ok(v) => v,
                Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
                Err(DirErr::Gone(_)) => return Err(failed("暂存目录缺失")),
            };
        if Some(root_id) != guard.owned.root || canonical != stage_canon {
            return Err(failed("暂存目录已被替换"));
        }
        dir_ids.insert(String::new(), root_id);
        handles.insert(String::new(), root_handle);
        for (rel, expected_id) in &guard.owned.dirs {
            let path = rel_to_path(stage_path, rel);
            let (handle, id, canon) = match open_plain_dir_locked(&path, "暂存目录") {
                Ok(v) => v,
                Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
                Err(DirErr::Gone(_)) => return Err(failed(format!("暂存目录缺失：{rel}"))),
            };
            if id != *expected_id || canon != canonical_child(stage_canon, rel) {
                return Err(failed(format!("暂存目录已被替换：{rel}")));
            }
            dir_ids.insert(rel.clone(), id);
            handles.insert(rel.clone(), handle);
        }
        let required_dirs = ["versions".to_string(), format!("versions/{target}")];
        for required in &required_dirs {
            if !handles.contains_key(required.as_str()) {
                return Err(failed(format!("暂存目录缺少已登记父链：{required}")));
            }
        }
        Ok(Self {
            stage_path: stage_path.to_path_buf(),
            stage_canon: stage_canon.to_path_buf(),
            target: target.to_string(),
            handles,
            dir_ids,
            owned_dirs: Vec::new(),
            owned_files: Vec::new(),
            expected: BTreeMap::new(),
            temp_dirs: BTreeMap::new(),
        })
    }

    fn cleanup_temp_impl(
        &mut self,
        dir: &Path,
        staged: Option<(&Path, Option<&mut fs::File>)>,
    ) -> Result<(), String> {
        let dir_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("下载暂存目录名无效，已保留：{}", dir.display()))?;
        let Some(temp) = self.temp_dirs.get(dir) else {
            return Err(format!("未登记的下载暂存目录，已保留：{}", dir.display()));
        };
        let actual = directory_id(&temp.handle)
            .map_err(|e| format!("读取下载暂存目录身份失败：{e}"))?;
        if actual != temp.id {
            return Err(format!("下载暂存目录身份异常，已保留：{}", dir.display()));
        }
        let (probe, id, canon) =
            match open_plain_dir_locked(dir, "下载暂存目录") {
                Ok(v) => v,
                Err(_) => return Err(format!("下载暂存目录不可验证，已保留：{}", dir.display())),
            };
        drop(probe);
        if id != temp.id || canon != canonical_child(&self.stage_canon, dir_name) {
            return Err(format!("下载暂存目录被替换，已保留：{}", dir.display()));
        }
        let mut names: Vec<String> = Vec::new();
        let rd = fs::read_dir(dir)
            .map_err(|e| format!("读取下载暂存目录失败，已保留 {}：{e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("读取下载暂存目录失败：{e}"))?;
            names.push(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| format!("下载暂存目录存在无法识别文件名，已保留：{}", dir.display()))?,
            );
        }
        names.sort();
        if let Some((staged_path, Some(handle))) = staged {
            let Some(staged_name) = staged_path.file_name().and_then(|s| s.to_str()) else {
                return Err(format!("下载暂存文件名为空，已保留：{}", dir.display()));
            };
            if names != vec![staged_name.to_string()] {
                return Err(format!(
                    "下载暂存目录存在无法确认归属的条目，已保留：{}",
                    dir.display()
                ));
            }
            let (hid, links) = file_identity_links(handle)
                .map_err(|e| format!("读取下载暂存文件身份失败：{e}"))?;
            if links != 1 {
                return Err(format!("下载暂存文件链接数异常，已保留：{}", dir.display()));
            }
            let (probe, _) = open_plain_file(staged_path, "下载暂存文件")
                .map_err(|_| format!("下载暂存文件不可验证，已保留：{}", dir.display()))?;
            let pid = file_identity_links(&probe)
                .map_err(|e| format!("读取下载暂存文件身份失败：{e}"))?
                .0;
            drop(probe);
            if pid != hid {
                return Err(format!(
                    "下载暂存文件在验证后被替换，已保留：{}",
                    dir.display()
                ));
            }
            #[cfg(windows)]
            delete_file_checked(staged_path, hid)
                .map_err(|e| format!("标记删除下载暂存文件失败，已保留 {}：{e}", dir.display()))?;
            #[cfg(not(windows))]
            return Err(format!("当前平台无法安全清理下载暂存，已保留：{}", dir.display()));
            return Ok(());
        }
        if !names.is_empty() {
            return Err(format!(
                "下载暂存目录存在无法确认归属的残留，已保留：{}",
                dir.display()
            ));
        }
        let Some(temp) = self.temp_dirs.remove(dir) else {
            return Err(format!("下载暂存目录状态丢失，已保留：{}", dir.display()));
        };
        drop(temp.handle);
        let (probe, id, canon) = match open_plain_dir_locked(dir, "下载暂存目录") {
            Ok(v) => v,
            Err(_) => return Err(format!("下载暂存目录不可删除，已保留：{}", dir.display())),
        };
        drop(probe);
        if id != temp.id || canon != canonical_child(&self.stage_canon, dir_name) {
            return Err(format!("下载暂存目录已变化，已保留：{}", dir.display()));
        }
        #[cfg(windows)]
        delete_dir_checked(dir, temp.id)
            .map_err(|e| format!("删除下载暂存目录失败，残留：{}：{e}", dir.display()))?;
        #[cfg(not(windows))]
        return Err(format!("当前平台无法安全删除下载暂存目录：{}", dir.display()));
        Ok(())
    }

    fn verify_dir_handle(&self, full_rel: &str) -> Result<(), String> {
        let Some(handle) = self.handles.get(full_rel) else {
            return Err(format!("暂存父目录未持有保护句柄：{full_rel}"));
        };
        let expected = self
            .dir_ids
            .get(full_rel)
            .ok_or_else(|| format!("暂存父目录身份未登记：{full_rel}"))?;
        let actual = directory_id(handle)
            .map_err(|e| format!("读取暂存目录身份失败（{full_rel}）：{e}"))?;
        if &actual != expected {
            return Err(format!("暂存父目录身份异常：{full_rel}"));
        }
        Ok(())
    }

    fn ensure_dir_impl(&mut self, rel: &str, prog: &Progress) -> Result<(), String> {
        if rel.is_empty() {
            return Ok(());
        }
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let mut cur_full = format!("versions/{}", self.target);
        let mut cur_rel = String::new();
        for seg in rel.split('/') {
            crate::mc::install::safe_fs::validate_segment(seg)?;
            if !cur_rel.is_empty() {
                cur_rel.push('/');
            }
            cur_rel.push_str(seg);
            cur_full.push('/');
            cur_full.push_str(seg);
            if self.handles.contains_key(&cur_full) {
                self.verify_dir_handle(&cur_full)?;
                continue;
            }
            let parent_rel = cur_full
                .rfind('/')
                .map(|p| &cur_full[..p])
                .ok_or_else(|| "缺少父目录".to_string())?;
            self.verify_dir_handle(parent_rel)?;
            let path = rel_to_path(&self.stage_path, &cur_full);
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(format!("目标路径已存在或被外部条目占用：{cur_rel}"));
                }
                Err(e) => return Err(format!("创建暂存目录失败（{cur_rel}）：{e}")),
            }
            let (handle, id, canon) = match open_plain_dir_locked(&path, "暂存目录") {
                Ok(v) => v,
                Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(m),
                Err(DirErr::Gone(_)) => return Err(format!("暂存目录缺失：{cur_rel}")),
            };
            if canon != canonical_child(&self.stage_canon, &cur_full) {
                return Err(format!("暂存目录路径异常：{cur_rel}"));
            }
            self.owned_dirs.push((cur_full.clone(), id));
            self.dir_ids.insert(cur_full.clone(), id);
            self.expected
                .insert(cur_rel.clone(), ExpectedEntry::Dir);
            self.handles.insert(cur_full.clone(), handle);
        }
        Ok(())
    }

    fn absorb(
        mut self,
        guard: &mut StagingGuard,
    ) -> Result<BTreeMap<String, ExpectedEntry>, UpgradeError> {
        let expected = std::mem::take(&mut self.expected);
        let mut error: Option<String> = None;
        let temp_paths: Vec<PathBuf> = self.temp_dirs.keys().cloned().collect();
        for path in temp_paths {
            if let Err(e) = self.cleanup_temp_impl(&path, None) {
                if error.is_none() {
                    error = Some(e);
                }
            }
        }
        for (rel, id) in self.owned_dirs.drain(..) {
            match guard.owned.dirs.get(&rel) {
                Some(prev) if *prev != id => {
                    error = Some(format!("暂存目录所有权冲突：{rel}"));
                }
                Some(_) => {}
                None => {
                    guard.owned.dirs.insert(rel, id);
                }
            }
        }
        for (rel, id) in self.owned_files.drain(..) {
            match guard.owned.files.get(&rel) {
                Some(prev) if *prev != id => {
                    error = Some(format!("暂存文件所有权冲突：{rel}"));
                }
                Some(_) => {}
                None => {
                    guard.owned.files.insert(rel, id);
                }
            }
        }
        if let Some(e) = error {
            Err(failed(e))
        } else {
            Ok(expected)
        }
    }
}

impl modpack::UpgradeFileSink for StageWriter {
    fn create_temp_stage(&mut self, dir_name: &str, prog: &Progress) -> Result<PathBuf, String> {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        if !dir_name.starts_with(".glaze-missing-") {
            return Err("下载暂存目录名不符合私有前缀".into());
        }
        crate::mc::install::safe_fs::validate_segment(dir_name)?;
        self.verify_dir_handle("")?;
        let path = self.stage_path.join(dir_name);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err("下载暂存目录已存在".into());
            }
            Err(e) => return Err(format!("创建下载暂存目录失败：{e}")),
        }
        let (handle, id, canon) = match open_plain_dir_locked(&path, "下载暂存目录") {
            Ok(v) => v,
            Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(m),
            Err(DirErr::Gone(_)) => return Err("下载暂存目录创建后缺失".into()),
        };
        if canon != canonical_child(&self.stage_canon, dir_name) {
            return Err("下载暂存目录路径异常".into());
        }
        self.temp_dirs.insert(
            path.clone(),
            TempStage { id, handle },
        );
        Ok(path)
    }

    fn cleanup_temp_stage(
        &mut self,
        staged: &Path,
        staged_handle: Option<&mut fs::File>,
        _prog: &Progress,
    ) -> Result<(), String> {
        let dir = staged
            .parent()
            .ok_or_else(|| format!("下载暂存文件缺少父目录：{}", staged.display()))?;
        match staged_handle {
            Some(handle) => self.cleanup_temp_impl(dir, Some((staged, Some(handle)))),
            None => self.cleanup_temp_impl(dir, None),
        }
    }

    fn create_file_from_reader(
        &mut self,
        rel: &str,
        reader: &mut dyn Read,
        prog: &Progress,
    ) -> Result<u64, String> {
        if rel.is_empty() {
            return Err("目标文件路径为空".into());
        }
        let leaf = rel.rsplit('/').next().unwrap_or(rel);
        crate::mc::install::safe_fs::validate_segment(leaf)?;
        let parent = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        if !parent.is_empty() {
            self.ensure_dir_impl(parent, prog)?;
        }
        let parent_full = if parent.is_empty() {
            format!("versions/{}", self.target)
        } else {
            format!("versions/{}/{}", self.target, parent)
        };
        self.verify_dir_handle(&parent_full)?;
        let full_rel = format!("versions/{}/{}", self.target, rel);
        let path = rel_to_path(&self.stage_path, &full_rel);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    || matches!(e.raw_os_error(), Some(80) | Some(183))
                {
                    format!("目标路径已存在或被外部条目占用：{rel}")
                } else {
                    map_sink_io(rel, e)
                }
            })?;
        let (id, links) = file_identity_links(&file)
            .map_err(|e| format!("读取暂存文件身份失败（{rel}）：{e}"))?;
        self.owned_files.push((full_rel.clone(), id));
        if links != 1 {
            return Err(format!("暂存文件链接数异常（{rel}）"));
        }
        let mut hasher = Sha256::new();
        let mut buf = [0u8; CHUNK];
        let mut total = 0u64;
        loop {
            if prog.cancelled() {
                return Err("已取消".into());
            }
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("读取整合包文件失败（{rel}）：{e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| map_sink_io(rel, e))?;
            hasher.update(&buf[..n]);
            total = total
                .checked_add(n as u64)
                .ok_or_else(|| format!("暂存文件大小溢出：{rel}"))?;
        }
        file.sync_all().map_err(|e| map_sink_io(rel, e))?;
        let (after_id, after_links) = file_identity_links(&file)
            .map_err(|e| format!("读取暂存文件身份失败（{rel}）：{e}"))?;
        if after_id != id || after_links != 1 {
            return Err(format!("暂存文件在写入期间被替换：{rel}"));
        }
        drop(file);
        let sha: [u8; 32] = hasher.finalize().into();
        self.expected.insert(
            rel.to_string(),
            ExpectedEntry::File { size: total, sha },
        );
        Ok(total)
    }
}

struct NestedTempGuard {
    stage_path: PathBuf,
    stage_canon: PathBuf,
    root_id: (u64, u64),
    path: PathBuf,
    id: FileId,
}

impl Drop for NestedTempGuard {
    fn drop(&mut self) {
        let ok = (|| -> Result<(), String> {
            let (root, id, canon) =
                open_plain_dir_locked(&self.stage_path, "暂存目录").map_err(|_| "暂存根不可验证".to_string())?;
            drop(root);
            if id != self.root_id || canon != self.stage_canon {
                return Err("暂存根已变化".into());
            }
            let (probe, _) =
                open_plain_file(&self.path, "嵌套包临时文件").map_err(|_| "临时文件不可验证".to_string())?;
            let (pid, links) =
                file_identity_links(&probe).map_err(|e| format!("临时文件身份失败：{e}"))?;
            drop(probe);
            if pid != self.id || links != 1 {
                return Err("临时文件身份已变化".into());
            }
            #[cfg(windows)]
            delete_file_checked(&self.path, self.id)?;
            #[cfg(not(windows))]
            return Err("当前平台无法安全删除嵌套包临时文件".into());
            Ok(())
        })();
        if let Err(e) = ok {
            crate::log_warn!(
                "嵌套包临时文件保留（{e}）：{}",
                self.path.display()
            );
        }
    }
}

struct StageNestedScratch {
    stage_path: PathBuf,
    stage_canon: PathBuf,
    root_id: (u64, u64),
    root_handle: fs::File,
}

impl StageNestedScratch {
    fn new(
        guard: &StagingGuard,
        stage_path: &Path,
        stage_canon: &Path,
    ) -> Result<Self, UpgradeError> {
        let (root_handle, root_id, canon) =
            match open_plain_dir_locked(stage_path, "暂存目录") {
                Ok(v) => v,
                Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
                Err(DirErr::Gone(_)) => return Err(failed("暂存目录缺失")),
            };
        if Some(root_id) != guard.owned.root || canon != stage_canon {
            return Err(failed("暂存目录已被替换"));
        }
        Ok(Self {
            stage_path: stage_path.to_path_buf(),
            stage_canon: stage_canon.to_path_buf(),
            root_id,
            root_handle,
        })
    }
}

impl modpack::UpgradeNestedScratch for StageNestedScratch {
    fn create_nested_package(
        &mut self,
        src: &mut dyn Read,
        prog: &Progress,
    ) -> Result<modpack::NestedPackage, String> {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let actual = directory_id(&self.root_handle)
            .map_err(|e| format!("读取暂存根身份失败：{e}"))?;
        if actual != self.root_id {
            return Err("暂存根身份异常".into());
        }
        for _ in 0..32 {
            if prog.cancelled() {
                return Err("已取消".into());
            }
            let name = format!(".glaze-nested-{}.mrpack", uuid::Uuid::new_v4().simple());
            let path = self.stage_path.join(&name);
            let mut options = fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
                // No concurrent writer or replacement while the nested ZIP handle lives.
                options.share_mode(FILE_SHARE_READ);
            }
            let mut file = match options.open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建嵌套包临时文件失败：{e}")),
            };
            let (id, links) = match file_identity_links(&file) {
                Ok(v) => v,
                Err(e) => {
                    return Err(format!(
                        "读取嵌套包临时文件身份失败，残留：{}：{e}",
                        path.display()
                    ))
                }
            };
            if links != 1 {
                #[cfg(windows)]
                let _ = delete_file_checked(&path, id);
                return Err("嵌套包临时文件链接数异常".into());
            }
            let guard: Box<dyn Send + 'static> = Box::new(NestedTempGuard {
                stage_path: self.stage_path.clone(),
                stage_canon: self.stage_canon.clone(),
                root_id: self.root_id,
                path: path.clone(),
                id,
            });
            let mut buf = [0u8; CHUNK];
            let result = (|| -> Result<(), String> {
                let mut total = 0u64;
                loop {
                    if prog.cancelled() {
                        return Err("已取消".into());
                    }
                    let n = src
                        .read(&mut buf)
                        .map_err(|e| format!("读取嵌套整合包失败：{e}"))?;
                    if n == 0 {
                        break;
                    }
                    total = total
                        .checked_add(n as u64)
                        .ok_or_else(|| "嵌套整合包大小溢出".to_string())?;
                    file.write_all(&buf[..n])
                        .map_err(|e| format!("写入嵌套包临时文件失败：{e}"))?;
                }
                file.sync_all()
                    .map_err(|e| format!("同步嵌套包临时文件失败：{e}"))?;
                let (after, links) = file_identity_links(&file)
                    .map_err(|e| format!("读取嵌套包临时文件身份失败：{e}"))?;
                if after != id || links != 1 || total == 0 {
                    return Err("嵌套包临时文件在写入期间发生变化".into());
                }
                Ok(())
            })();
            if let Err(e) = result {
                drop(file);
                drop(guard);
                return Err(e);
            }
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("定位嵌套包临时文件失败：{e}"))?;
            return Ok(modpack::NestedPackage { file, guard });
        }
        Err("无法创建唯一的嵌套包临时文件".into())
    }
}

fn cleanup_guard(guard: &mut StagingGuard) -> Option<PathBuf> {
    #[cfg(not(windows))]
    return guard.cleanup_owned();

    #[cfg(windows)]
    {
        if !guard.armed {
            return None;
        }
        let mut residual = guard.cleanup_owned();
        // Windows 上短暂占用会阻止删除，标记删除后也可能尚未关闭最后一个句柄。
        // 只对原事务重试，仍由同一套目录、文件身份检查决定哪些条目可删。
        for delay in [5, 10, 20, 40, 80, 160] {
            if matches!(fs::symlink_metadata(&guard.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
            if residual.is_some() {
                residual = super::cleanup_stage_owned(
                    &guard.path, &guard.canonical, &guard.owned, None,
                );
            }
        }
        match fs::symlink_metadata(&guard.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            _ => Some(guard.path.clone()),
        }
    }
}

fn attach_residual(err: UpgradeError, residual: Option<PathBuf>) -> UpgradeError {
    let Some(residual) = residual else {
        return err;
    };
    let note = format!("；暂存目录清理失败，残留路径：{}", residual.display());
    match err {
        UpgradeError::Cancelled => failed(format!("已取消{note}")),
        UpgradeError::Failed(mut m) => {
            m.push_str(&note);
            UpgradeError::Failed(m)
        }
        UpgradeError::Changed(mut m) => {
            m.push_str(&note);
            UpgradeError::Changed(m)
        }
    }
}

// ---------------------------------------------------------------------------
// 暂存目标核验与发布
// ---------------------------------------------------------------------------

fn stage_layout(
    guard: &StagingGuard,
    stage_path: &Path,
    stage_canon: &Path,
    target: &str,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    cancel_check(prog)?;
    let (handle, root_id, canonical) = match open_plain_dir_locked(stage_path, "暂存目录") {
        Ok(v) => v,
        Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
        Err(DirErr::Gone(m)) => return Err(changed(format!("{RECONFIRM}（{m}）"))),
    };
    drop(handle);
    if Some(root_id) != guard.owned.root || canonical != stage_canon {
        return Err(failed("暂存目录已被替换，已停止发布"));
    }
    let root_entries = plain_names(stage_path, "暂存目录")?;
    if root_entries != vec!["versions".to_string()] {
        return Err(failed(
            "暂存目录出现外部条目或残留内容，已停止发布；已保留外部条目",
        ));
    }
    let versions_path = stage_path.join("versions");
    let (handle, vid, vcanonical) = match open_plain_dir_locked(&versions_path, "暂存版本目录") {
        Ok(v) => v,
        Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
        Err(DirErr::Gone(_)) => return Err(failed("暂存版本目录缺失")),
    };
    drop(handle);
    if guard.owned.dirs.get("versions") != Some(&vid)
        || vcanonical != canonical_child(stage_canon, "versions")
    {
        return Err(failed("暂存版本目录已被替换，已停止发布"));
    }
    let v_entries = plain_names(&versions_path, "暂存版本目录")?;
    if v_entries != vec![target.to_string()] {
        return Err(failed("暂存版本目录出现外部条目，已停止发布"));
    }
    let target_path = versions_path.join(target);
    let (handle, tid, tcanonical) = match open_plain_dir_locked(&target_path, "暂存目标实例") {
        Ok(v) => v,
        Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
        Err(DirErr::Gone(_)) => return Err(failed("暂存目标实例缺失")),
    };
    drop(handle);
    let target_rel = format!("versions/{target}");
    if guard.owned.dirs.get(&target_rel) != Some(&tid)
        || tcanonical != canonical_child(stage_canon, &target_rel)
    {
        return Err(failed("暂存目标实例已被替换，已停止发布"));
    }
    Ok(())
}

fn plain_names(dir: &Path, what: &str) -> Result<Vec<String>, UpgradeError> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(changed(format!("{RECONFIRM}（{what}缺失）")))
        }
        Err(e) => return Err(failed(format!("检查{what}失败：{e}"))),
    };
    if !meta.is_dir() || is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(failed(format!("{what}不是普通目录")));
    }
    let rd = fs::read_dir(dir).map_err(|e| failed(format!("读取{what}失败：{e}")))?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| failed(format!("读取{what}失败：{e}")))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| failed(format!("{what}包含无法识别的文件名")))?;
        if !validate_rel_name(&name) {
            return Err(failed(format!("{what}包含非法文件名：{name}")));
        }
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn verify_ownership(
    guard: &StagingGuard,
    scan: &TreeScan,
    target: &str,
) -> Result<(), UpgradeError> {
    let prefix = format!("versions/{target}");
    let prefix_slash = format!("{prefix}/");
    let mut owned_files: BTreeMap<&str, FileId> = BTreeMap::new();
    for (k, v) in &guard.owned.files {
        if let Some(rel) = k.strip_prefix(prefix_slash.as_str()) {
            owned_files.insert(rel, *v);
        } else if k != &prefix {
            return Err(failed(format!("暂存所有权记录包含意外文件：{k}")));
        }
    }
    let mut files = 0usize;
    for (rel, entry) in &scan.entries {
        if let UpEntry::File(snap) = entry {
            files += 1;
            if owned_files.get(rel.as_str()) != Some(&snap.id) {
                return Err(failed(format!(
                    "暂存文件身份与本事务记录不一致：{rel}"
                )));
            }
        }
    }
    if owned_files.len() != files {
        return Err(failed("暂存文件集合与本事务记录不一致"));
    }
    let mut owned_dirs = 0usize;
    for (k, id) in &guard.owned.dirs {
        if k == &prefix {
            owned_dirs += 1;
            if scan.dir_ids.get("") != Some(id) {
                return Err(failed("暂存目标目录身份不一致"));
            }
        } else if let Some(rel) = k.strip_prefix(prefix_slash.as_str()) {
            owned_dirs += 1;
            if scan.dir_ids.get(rel) != Some(id) {
                return Err(failed(format!("暂存目录身份不一致：{rel}")));
            }
        }
    }
    if owned_dirs != scan.dir_ids.len() {
        return Err(failed("暂存目录集合与本事务记录不一致"));
    }
    Ok(())
}

fn scan_stage_target(
    plan: &UpgradePlan,
    guard: &StagingGuard,
    prog: &Progress,
) -> Result<TreeScan, UpgradeError> {
    stage_layout(guard, &plan.stage_path, &plan.stage_canon, &plan.target, prog)?;
    let target_path = rel_to_path(&plan.stage_path, &format!("versions/{}", plan.target));
    scan_tree(&target_path, &plan.target_canon, "暂存目标实例", prog)
}

fn verify_prepared_stage(
    plan: &UpgradePlan,
    guard: &StagingGuard,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    let current = scan_stage_target(plan, guard, prog)?;
    if current != plan.target_scan {
        return Err(changed(format!("{RECONFIRM}（暂存目标实例已变化）")));
    }
    verify_ownership(guard, &current, &plan.target)?;
    Ok(())
}

fn content_matches(
    scan: &TreeScan,
    expected: &BTreeMap<String, ExpectedEntry>,
) -> bool {
    if scan.entries.len() != expected.len() {
        return false;
    }
    for (rel, exp) in expected {
        match (scan.entries.get(rel), exp) {
            (Some(UpEntry::Dir), ExpectedEntry::Dir) => {}
            (
                Some(UpEntry::File(snap)),
                ExpectedEntry::File { size, sha },
            ) if snap.size == *size && snap.sha == *sha => {}
            _ => return false,
        }
    }
    true
}

fn verify_final_stage(
    plan: &UpgradePlan,
    guard: &StagingGuard,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    let current = scan_stage_target(plan, guard, prog)?;
    if !content_matches(&current, &plan.expected_target) {
        return Err(failed(
            "暂存内容校验失败：文件集合或摘要与本事务计划不一致，已停止发布",
        ));
    }
    verify_ownership(guard, &current, &plan.target)?;
    Ok(())
}

fn verify_sources(plan: &UpgradePlan, prog: &Progress) -> Result<(), UpgradeError> {
    cancel_check(prog)?;
    plan.root_ref.verify("游戏目录").map_err(map_clone)?;
    plan.versions_ref.verify("版本目录").map_err(map_clone)?;
    plan.source_ref.verify("源实例目录").map_err(map_clone)?;
    verify_tree(
        &plan.source_path,
        &plan.source_canon,
        &plan.old_scan,
        "源实例",
        prog,
    )?;
    let empty: HashSet<String> = HashSet::new();
    verify_source_snapshot(&plan.base_plan, &empty, prog).map_err(map_clone)?;
    verify_target_free(&plan.base_plan, prog).map_err(map_clone)?;
    match batch::has_unfinished_transaction(&plan.source_path) {
        Ok(true) => {
            return Err(failed(
                "该实例存在未完成的 Mod 批量更新事务，请先恢复后再升级",
            ))
        }
        Ok(false) => {}
        Err(e) => {
            return Err(failed(format!(
                "无法检查 Mod 批量事务，请先恢复后再升级：{e}"
            )))
        }
    }
    Ok(())
}

fn lock_stage_parents(
    guard: &StagingGuard,
    stage_path: &Path,
    stage_canon: &Path,
    full_rel: &str,
) -> Result<BTreeMap<String, fs::File>, UpgradeError> {
    let mut locked: BTreeMap<String, fs::File> = BTreeMap::new();
    let (root_handle, root_id, canonical) =
        match open_plain_dir_locked(stage_path, "暂存目录") {
            Ok(v) => v,
            Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
            Err(DirErr::Gone(_)) => return Err(failed("暂存目录缺失")),
        };
    if Some(root_id) != guard.owned.root || canonical != stage_canon {
        return Err(failed("暂存目录已被替换"));
    }
    locked.insert(String::new(), root_handle);
    let mut parts: Vec<&str> = full_rel.split('/').collect();
    parts.pop().ok_or_else(|| failed("内部错误：目标路径为空"))?;
    let mut cur = String::new();
    for seg in parts {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(seg);
        let path = rel_to_path(stage_path, &cur);
        let (handle, id, canon) = match open_plain_dir_locked(&path, "暂存目录") {
            Ok(v) => v,
            Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
            Err(DirErr::Gone(_)) => return Err(failed(format!("暂存目录缺失：{cur}"))),
        };
        if guard.owned.dirs.get(&cur) != Some(&id) || canon != canonical_child(stage_canon, &cur) {
            return Err(failed(format!("暂存目录已被替换：{cur}")));
        }
        locked.insert(cur.clone(), handle);
    }
    Ok(locked)
}

fn lock_final_parents(plan: &UpgradePlan) -> Result<BTreeMap<String, fs::File>, UpgradeError> {
    let mut locked = BTreeMap::new();
    let (root_handle, root_id, root_canon) =
        match open_plain_dir_locked(&plan.game_root, "游戏目录") {
            Ok(v) => v,
            Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
            Err(DirErr::Gone(_)) => return Err(failed("游戏目录缺失")),
        };
    if root_id != plan.root_ref.id || root_canon != plan.root_ref.canonical {
        return Err(failed("游戏目录已被替换，已停止发布"));
    }
    locked.insert(String::new(), root_handle);
    let (versions_handle, versions_id, versions_canon) =
        match open_plain_dir_locked(&plan.versions_path, "版本目录") {
            Ok(v) => v,
            Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
            Err(DirErr::Gone(_)) => return Err(failed("版本目录缺失")),
        };
    if versions_id != plan.versions_ref.id
        || versions_canon != plan.versions_ref.canonical
    {
        return Err(failed("版本目录已被替换，已停止发布"));
    }
    locked.insert("versions".to_string(), versions_handle);
    Ok(locked)
}

fn snapshot_file(path: &Path, what: &str, prog: &Progress) -> Result<FileSnap, UpgradeError> {
    cancel_check(prog)?;
    let (mut file, _) = open_plain_file(path, what).map_err(|e| match e {
        FsErr::Cancelled => UpgradeError::Cancelled,
        FsErr::Link(m) | FsErr::Other(m) => failed(m),
        FsErr::Missing(_) => changed(format!("{RECONFIRM}（{what}缺失）")),
    })?;
    let (id, links) = file_identity_links(&file)
        .map_err(|e| failed(format!("读取{what}身份失败：{e}")))?;
    if links != 1 {
        return Err(failed(format!("{what}链接数异常")));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; CHUNK];
    let mut total = 0u64;
    loop {
        cancel_check(prog)?;
        let n = file
            .read(&mut buf)
            .map_err(|e| failed(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| failed(format!("{what}大小溢出")))?;
    }
    let sha: [u8; 32] = hasher.finalize().into();
    Ok(FileSnap { size: total, sha, id })
}

fn verify_stage_file(
    path: &Path,
    expected: &FileSnap,
    what: &str,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    let current = snapshot_file(path, what, prog)?;
    if &current != expected {
        return Err(changed(format!(
            "{RECONFIRM}（{what}内容或文件身份已变化）"
        )));
    }
    Ok(())
}

fn read_package_snap(package: &Path, prog: &Progress) -> Result<FileSnap, UpgradeError> {
    match snapshot_file(package, "本地整合包", prog) {
        Ok(snap) => Ok(snap),
        Err(UpgradeError::Cancelled) => Err(UpgradeError::Cancelled),
        Err(UpgradeError::Changed(m)) | Err(UpgradeError::Failed(m)) => {
            Err(failed(format!("无法读取本地整合包：{m}")))
        }
    }
}

fn lock_local_package(package: &Path, expected: &FileSnap) -> Result<fs::File, UpgradeError> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options.share_mode(FILE_SHARE_READ);
    }
    let file = options.open(package).map_err(|e| failed(format!("无法锁定本地整合包：{e}")))?;
    let meta = file.metadata().map_err(|e| failed(format!("读取整合包文件属性失败：{e}")))?;
    let (id, links) = file_identity_links(&file)
        .map_err(|e| failed(format!("读取整合包文件身份失败：{e}")))?;
    if !meta.is_file() || is_reparse(&meta) || links != 1 || id != expected.id || meta.len() != expected.size {
        return Err(changed(format!("{RECONFIRM}（本地整合包已被替换）")));
    }
    Ok(file)
}

fn verify_package_snap(
    package: &Path,
    expected: &FileSnap,
    prog: &Progress,
) -> Result<(), UpgradeError> {
    let current = snapshot_file(package, "本地整合包", prog).map_err(|e| match e {
        UpgradeError::Cancelled => UpgradeError::Cancelled,
        UpgradeError::Changed(m) | UpgradeError::Failed(m) => {
            changed(format!("{RECONFIRM}（本地整合包已变化或无法读取：{m}）"))
        }
    })?;
    if &current != expected {
        return Err(changed(format!(
            "{RECONFIRM}（本地整合包在准备期间发生变化）"
        )));
    }
    Ok(())
}

fn apply_keep_configs(
    plan: &UpgradePlan,
    guard: &mut StagingGuard,
    keep: &BTreeSet<String>,
    prog: &Progress,
    faults: &mut UpgradeFaults,
) -> Result<(), UpgradeError> {
    if keep.is_empty() {
        return Ok(());
    }
    let mut total_needed = 0u64;
    for rel in keep {
        let Some((_, old_snap)) = plan.conflict_old.get(rel) else {
            return Err(failed(format!("不是预览中的配置冲突：{rel}")));
        };
        total_needed = total_needed
            .checked_add(old_snap.size)
            .ok_or_else(|| failed("保留配置大小溢出"))?;
    }
    ensure_space(&plan.game_root, total_needed, "保留旧配置", faults)?;

    for rel in keep {
        cancel_check(prog)?;
        let (old_rel, old_snap) = plan
            .conflict_old
            .get(rel)
            .ok_or_else(|| failed(format!("不是预览中的配置冲突：{rel}")))?;
        let Some(UpEntry::File(new_snap)) = plan.target_scan.entries.get(rel) else {
            return Err(changed(format!("{RECONFIRM}（新版配置 {rel} 缺失）")));
        };
        let old_path = rel_to_path(&plan.source_path, old_rel);
        verify_stage_file(&old_path, old_snap, "旧配置", prog)?;
        let full_rel = format!("versions/{}/{}", plan.target, rel);
        let dst = rel_to_path(&plan.stage_path, &full_rel);
        verify_stage_file(&dst, new_snap, "新版配置", prog)?;

        // 严格核对父链与目标文件身份后，删除暂存中的新版配置，再从旧实例无覆盖复制。
        {
            let locked =
                lock_stage_parents(guard, &plan.stage_path, &plan.stage_canon, &full_rel)?;
            super::verify_locked_parent(
                &plan.stage_path,
                &plan.stage_canon,
                &guard.owned,
                &locked,
                &full_rel,
            ).map_err(map_clone)?;
            #[cfg(windows)]
            delete_file_checked(&dst, new_snap.id)
                .map_err(|e| failed(format!("替换暂存配置失败（{rel}）：{e}")))?;
            #[cfg(not(windows))]
            {
                let _ = new_snap;
                return Err(failed(
                    "当前平台无法保证无覆盖发布，已安全拒绝升级",
                ));
            }
        }
        guard.owned.files.remove(&full_rel);

        let src_path = rel_to_path(&plan.source_path, old_rel);
        let out = OutFile {
            rel: full_rel.clone(),
            group: None,
            source: FileSource::Copy {
                path: src_path,
                snap: old_snap.clone(),
            },
            size: old_snap.size,
            sha: old_snap.sha,
            in_tree: true,
        };
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        add_parent_dirs(&mut dirs, &full_rel);
        let mut g8faults = Faults {
            write_fail_at: faults.apply_write_fail_at.take(),
            ..Default::default()
        };
        let refs = [&out];
        super::copy_outputs_to_stage(
            guard,
            &refs,
            &dirs,
            old_snap.size,
            prog,
            &mut g8faults,
        )
        .map_err(map_clone)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// prepare_upgrade
// ---------------------------------------------------------------------------

pub(crate) async fn prepare_upgrade(
    app: &Emitter,
    cfg: &Settings,
    game_root: &Path,
    source: &str,
    target: &str,
    package: &Path,
    prog: &Progress,
) -> Result<UpgradePlan, UpgradeError> {
    prepare_inner(app, cfg, game_root, source, target, package, prog, UpgradeFaults::default()).await
}

#[allow(clippy::too_many_arguments)]
async fn prepare_inner(
    app: &Emitter,
    cfg: &Settings,
    game_root: &Path,
    source: &str,
    target: &str,
    package: &Path,
    prog: &Progress,
    mut faults: UpgradeFaults,
) -> Result<UpgradePlan, UpgradeError> {
    cancel_check(prog)?;
    if !cfg.version_isolation {
        return Err(failed(
            "当前为共享目录模式：多个实例共用存档与配置，关闭版本隔离时不能安全升级整合包。请先在设置中启用版本隔离；旧实例不会被修改。",
        ));
    }
    validate_source_name(source).map_err(failed)?;
    validate_target_name(target).map_err(failed)?;
    if source.eq_ignore_ascii_case(target) {
        return Err(failed("目标实例名不能与原实例相同"));
    }
    let game_root = absolute_root(game_root).map_err(failed)?;
    prog.set_label("检查源实例与目标");
    let root_ref = DirRef::open(&game_root, "游戏目录").map_err(failed)?;
    let versions_path = game_root.join("versions");
    let versions_ref = DirRef::open(&versions_path, "版本目录").map_err(failed)?;
    if versions_ref.canonical.parent() != Some(root_ref.canonical.as_path())
        || versions_ref.canonical.file_name() != Some(std::ffi::OsStr::new("versions"))
    {
        return Err(failed(format!(
            "版本目录路径异常：{}",
            versions_path.display()
        )));
    }
    let source_path = versions_path.join(source);
    let source_ref = DirRef::open(&source_path, "源实例目录")
        .map_err(|e| failed(format!("找不到源实例 {source}：{e}")))?;
    if source_ref.canonical.parent() != Some(versions_ref.canonical.as_path())
        || source_ref.canonical.file_name() != Some(std::ffi::OsStr::new(source))
    {
        return Err(failed(format!(
            "源实例目录路径异常：{}",
            source_path.display()
        )));
    }
    check_target_available_plan(&versions_path, target).map_err(failed)?;
    match batch::has_unfinished_transaction(&source_path) {
        Ok(true) => {
            return Err(failed(
                "该实例存在未完成的 Mod 批量更新事务，请先恢复后再升级",
            ))
        }
        Ok(false) => {}
        Err(e) => {
            return Err(failed(format!(
                "无法检查 Mod 批量事务，请先恢复后再升级：{e}"
            )))
        }
    }

    let (stage_path, stage_canon, stage_id) = create_staging_dir_with_prefix(
        &game_root,
        &root_ref.canonical,
        &versions_ref.canonical,
        UPGRADE_STAGE_PREFIX,
        prog,
    )
    .map_err(map_clone)?;
    let mut guard = StagingGuard::new(stage_path.clone(), stage_canon.clone(), stage_id);

    let prepared = async {
        cancel_check(prog)?;
        prog.set_label("解析本地整合包");
        let package_snap = read_package_snap(package, prog)?;
        let package_file = lock_local_package(package, &package_snap)?;
        let info = {
            let mut scratch = StageNestedScratch::new(&guard, &stage_path, &stage_canon)?;
            let res = modpack::inspect_upgrade_pack(package, &package_file, &mut scratch, prog);
            drop(scratch);
            res.map_err(failed)?
        };
        verify_package_snap(package, &package_snap, prog)?;

        prog.set_label("校验旧实例");
        check_old_worlds_free(&source_path)?;
        let source_canon = source_ref.canonical.clone();
        let old_scan = scan_tree(&source_path, &source_canon, "源实例", prog)?;

        // 复用 G09 的会话锁：旧世界正在被游戏占用时拒绝升级（检查后立即释放）。
        for world_path in old_world_paths(&old_scan, &source_path)? {
            let lock = SessionLockGuard::acquire(&world_path, "旧存档")
                .map_err(map_save)?;
            drop(lock);
        }

        let (old_manifest, old_manifest_warning) = read_old_manifest(&source_path)?;
        let old_pack = old_manifest
            .as_ref()
            .map(|m| m.pack_name.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "未知".into());
        let old_version = old_manifest
            .as_ref()
            .map(|m| m.pack_version.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "未知".into());

        prog.set_label("匹配现有同版本底座");
        let (base_id, base_plan, actual_loader) = find_matching_base(
            &game_root,
            &versions_path,
            &info,
            target,
            prog,
        )?;
        let manifest_bytes =
            build_target_manifest(&base_plan, target, &info, &actual_loader)?;

        let (base_outputs, base_dirs, base_bytes) =
            build_base_outputs(target, &base_plan, manifest_bytes)?;
        ensure_space(&game_root, base_bytes, "创建升级暂存实例", &faults)?;
        let base_refs: Vec<&OutFile> = base_outputs.iter().collect();
        let mut base_faults = Faults {
            write_fail_at: faults.base_write_fail_at.take(),
            ..Default::default()
        };
        super::copy_outputs_to_stage(
            &mut guard,
            &base_refs,
            &base_dirs,
            base_bytes,
            prog,
            &mut base_faults,
        )
        .map_err(map_clone)?;
        cancel_check(prog)?;

        prog.set_label("导入新版整合包内容");
        verify_package_snap(package, &package_snap, prog)?;
        let mut writer = StageWriter::new(&guard, &stage_path, &stage_canon, target)?;
        let import_res = {
            let mut scratch = StageNestedScratch::new(&guard, &stage_path, &stage_canon)?;
            let res = modpack::import_upgrade_pack_into_stage(
                app, cfg, &stage_path, target, &package_file, &mut scratch, prog, &mut writer,
            )
            .await;
            drop(scratch);
            res
        };
        let import_expected = writer.absorb(&mut guard)?;
        let outcome = import_res.map_err(|e| map_pack_err(e, prog))?;
        verify_package_snap(package, &package_snap, prog)?;
        drop(package_file);
        cancel_check(prog)?;

        let target_path = rel_to_path(&stage_path, &format!("versions/{target}"));
        let target_canon = canonical_child(&stage_canon, &format!("versions/{target}"));
        let new_scan = scan_tree(&target_path, &target_canon, "暂存目标实例", prog)?;

        verify_tree(&source_path, &source_canon, &old_scan, "源实例", prog)?;
        let analysis = analyze_trees(&old_scan, &new_scan, source, target)?;

        let (old_outputs, old_dirs, old_bytes) =
            build_old_outputs(&source_path, target, &analysis)?;
        if old_bytes > 0 {
            ensure_space(&game_root, old_bytes, "复制旧存档与旧配置", &faults)?;
        }
        let old_refs: Vec<&OutFile> = old_outputs.iter().collect();
        let mut old_faults = Faults {
            write_fail_at: faults.old_write_fail_at.take(),
            ..Default::default()
        };
        super::copy_outputs_to_stage(
            &mut guard,
            &old_refs,
            &old_dirs,
            old_bytes,
            prog,
            &mut old_faults,
        )
        .map_err(map_clone)?;
        cancel_check(prog)?;
        verify_tree(&source_path, &source_canon, &old_scan, "源实例", prog)?;

        let mut expected_target: BTreeMap<String, ExpectedEntry> = BTreeMap::new();
        add_outputs_expected(&mut expected_target, target, &base_outputs, "底座输出")?;
        add_dirs_expected(&mut expected_target, target, &base_dirs, "底座目录")?;
        merge_expected(&mut expected_target, import_expected, "导入输出")?;
        add_outputs_expected(&mut expected_target, target, &old_outputs, "旧数据输出")?;
        add_dirs_expected(&mut expected_target, target, &old_dirs, "旧数据目录")?;
        validate_expected_paths(&expected_target)?;
        let required_bytes = expected_bytes(&expected_target)?;

        let target_scan = scan_tree(&target_path, &target_canon, "暂存目标实例", prog)?;
        if !content_matches(&target_scan, &expected_target) {
            return Err(failed(
                "暂存内容校验失败：实际文件集合、类型或摘要与期望不一致",
            ));
        }
        verify_ownership(&guard, &target_scan, target)?;
        stage_layout(&guard, &stage_path, &stage_canon, target, prog)?;

        let empty: HashSet<String> = HashSet::new();
        verify_source_snapshot(&base_plan, &empty, prog).map_err(map_clone)?;
        verify_target_free(&base_plan, prog).map_err(map_clone)?;

        let mut warnings = Vec::new();
        warnings.push(
            "未保存旧整合包文件基线：以下差异只能视为两份实例差异，不能据此认定哪些文件是用户修改。"
                .to_string(),
        );
        warnings.push(
            "旧实例的 Mod、禁用项、资源包与光影差异仅在预览列出，不会混入新版；旧缺件记录、事务与备份也不会继承。"
                .to_string(),
        );
        if let Some(w) = old_manifest_warning {
            warnings.push(w);
        } else if old_manifest.is_none() {
            warnings.push("旧实例没有安装清单，旧包名称与版本未知。".to_string());
        }
        warnings.push(format!(
            "复用同 MC/加载器底座：{base_id}（Minecraft {}，加载器 {}）。",
            info.mc,
            format_loader(&actual_loader)
        ));
        warnings.extend(analysis.warnings);

        let preview = UpgradePreview {
            source: source.to_string(),
            target: target.to_string(),
            old_pack,
            old_version,
            new_pack: info.pack_name.clone(),
            new_version: if info.pack_version.trim().is_empty() {
                "未知".into()
            } else {
                info.pack_version.clone()
            },
            origin: info.origin.clone(),
            mc: info.mc.clone(),
            loader: format_loader(&actual_loader),
            worlds: analysis.worlds,
            config_conflicts: analysis.config_conflicts,
            old_only_configs: analysis.old_only_configs,
            changes: analysis.changes,
            missing: outcome.missing_lines,
            warnings,
            required_bytes,
        };
        Ok(PreparedPlan {
            preview,
            target: target.to_string(),
            game_root: game_root.clone(),
            root_ref,
            versions_ref,
            versions_path: versions_path.clone(),
            source_ref,
            source_path: source_path.clone(),
            source_canon,
            base_plan,
            old_scan,
            stage_path: stage_path.clone(),
            stage_canon: stage_canon.clone(),
            target_canon,
            target_scan,
            expected_target,
            conflict_old: analysis.conflict_old,
        })
    }
    .await;

    match prepared {
        Ok(p) => Ok(UpgradePlan {
            preview: p.preview,
            target: p.target,
            game_root: p.game_root,
            root_ref: p.root_ref,
            versions_ref: p.versions_ref,
            versions_path: p.versions_path,
            source_ref: p.source_ref,
            source_path: p.source_path,
            source_canon: p.source_canon,
            base_plan: p.base_plan,
            old_scan: p.old_scan,
            stage_path: p.stage_path,
            stage_canon: p.stage_canon,
            guard: Some(guard),
            target_canon: p.target_canon,
            target_scan: p.target_scan,
            expected_target: p.expected_target,
            conflict_old: p.conflict_old,
        }),
        Err(e) => {
            let residual = cleanup_guard(&mut guard);
            Err(attach_residual(e, residual))
        }
    }
}

struct PreparedPlan {
    preview: UpgradePreview,
    target: String,
    game_root: PathBuf,
    root_ref: DirRef,
    versions_ref: DirRef,
    versions_path: PathBuf,
    source_ref: DirRef,
    source_path: PathBuf,
    source_canon: PathBuf,
    base_plan: ClonePlan,
    old_scan: TreeScan,
    stage_path: PathBuf,
    stage_canon: PathBuf,
    target_canon: PathBuf,
    target_scan: TreeScan,
    expected_target: BTreeMap<String, ExpectedEntry>,
    conflict_old: BTreeMap<String, ConflictOld>,
}

fn read_old_manifest(
    source_path: &Path,
) -> Result<(Option<manifest::InstallManifest>, Option<String>), UpgradeError> {
    let path = source_path.join("glaze").join("install.json");
    match read_plain_file_with_snap(&path, "旧安装清单") {
        Ok((bytes, _)) => match serde_json::from_slice::<manifest::InstallManifest>(&bytes) {
            Ok(m) => Ok((Some(m), None)),
            Err(e) => Ok((
                None,
                Some(format!("旧实例安装清单无法解析，旧包来源按未知处理：{e}")),
            )),
        },
        Err(FsErr::Missing(_)) => Ok((None, None)),
        Err(FsErr::Cancelled) => Err(UpgradeError::Cancelled),
        Err(FsErr::Link(m)) | Err(FsErr::Other(m)) => Err(failed(m)),
    }
}

// ---------------------------------------------------------------------------
// apply_upgrade
// ---------------------------------------------------------------------------

pub(crate) fn apply_upgrade(
    plan: UpgradePlan,
    keep_old_configs: &[String],
    prog: &Progress,
) -> Result<(), UpgradeError> {
    apply_inner(plan, keep_old_configs, prog, UpgradeFaults::default())
}

fn apply_inner(
    mut plan: UpgradePlan,
    keep_old_configs: &[String],
    prog: &Progress,
    mut faults: UpgradeFaults,
) -> Result<(), UpgradeError> {
    let mut guard = match plan.guard.take() {
        Some(g) => g,
        None => return Err(failed("内部错误：升级计划已释放")),
    };
    let target = plan.target.clone();
    let body = (|| -> Result<(), UpgradeError> {
        cancel_check(prog)?;
        platform_publish_supported().map_err(map_clone)?;

        // 严格校验保留项：仅允许预览列出的冲突路径；相同路径去重。
        let mut keep: BTreeSet<String> = BTreeSet::new();
        for rel in keep_old_configs {
            if !plan.preview.config_conflicts.iter().any(|c| c == rel) {
                return Err(failed(format!(
                    "保留旧配置路径不在预览的冲突列表中：{rel}"
                )));
            }
            keep.insert(rel.clone());
        }
        if !plan.preview.missing.is_empty() {
            return Err(failed(
                "新版整合包存在缺失文件，不能确认升级；请先补齐或重新选择完整包",
            ));
        }

        let _lock = clone_mutex()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cancel_check(prog)?;
        prog.set_label("核对升级计划");
        verify_sources(&plan, prog)?;
        verify_prepared_stage(&plan, &guard, prog)?;

        if !keep.is_empty() {
            apply_keep_configs(&plan, &mut guard, &keep, prog, &mut faults)?;
            for rel in &keep {
                let Some((_, old_snap)) = plan.conflict_old.get(rel) else {
                    return Err(failed(format!("内部错误：冲突记录缺失：{rel}")));
                };
                plan.expected_target.insert(
                    rel.clone(),
                    ExpectedEntry::File {
                        size: old_snap.size,
                        sha: old_snap.sha,
                    },
                );
            }
            verify_tree(
                &plan.source_path,
                &plan.source_canon,
                &plan.old_scan,
                "源实例",
                prog,
            )?;
            verify_sources(&plan, prog)?;
        }

        prog.set_label("最终校验升级内容");
        verify_final_stage(&plan, &guard, prog)?;
        verify_sources(&plan, prog)?;

        if let Some(hook) = faults.before_publish.take() {
            hook(&plan.stage_path);
        }
        // 提交前再核对：外部抢占、源/暂存变化都必须中止。
        verify_final_stage(&plan, &guard, prog)?;
        verify_sources(&plan, prog)?;
        cancel_check(prog)?;
        // 提交阶段持有旧世界会话锁，且之后不再扫描旧世界文件；旧实例全程只读。
        let mut publish_world_locks = Vec::new();
        for world_path in old_world_paths(&plan.old_scan, &plan.source_path)? {
            publish_world_locks.push(
                SessionLockGuard::acquire(&world_path, "旧存档").map_err(map_save)?,
            );
        }
        prog.set_label("发布升级实例");

        let stage_versions = plan.stage_path.join("versions");
        let stage_target = stage_versions.join(&target);
        let final_target = plan.versions_path.join(&target);
        let target_rel = format!("versions/{target}");
        let locked =
            lock_stage_parents(&guard, &plan.stage_path, &plan.stage_canon, &target_rel)?;
        super::verify_locked_parent(
            &plan.stage_path,
            &plan.stage_canon,
            &guard.owned,
            &locked,
            &target_rel,
        ).map_err(map_clone)?;
        let (target_handle, target_id, target_canonical) =
            match open_plain_dir(&stage_target, "暂存目标实例") {
                Ok(v) => v,
                Err(DirErr::Link(m)) | Err(DirErr::Other(m)) => return Err(failed(m)),
                Err(DirErr::Gone(_)) => return Err(failed("暂存目标实例缺失")),
            };
        if guard.owned.dirs.get(&target_rel) != Some(&target_id)
            || target_canonical != plan.target_canon
        {
            return Err(failed("暂存目标实例已被替换，已停止发布"));
        }
        let final_locked = lock_final_parents(&plan)?;
        // Windows may briefly deny a directory rename while a scanner holds it.
        // Keep both parent chains and old-world locks throughout; retry only
        // transient sharing/access errors, rechecking plan and ownership each time.
        let mut attempt = 0;
        let result = loop {
            let result = rename_dir_no_replace(&stage_target, &final_target);
            let transient = result.as_ref().err().is_some_and(|err| {
                matches!(err.raw_os_error(), Some(5 | 32 | 33))
            });
            if !transient || attempt >= 3 || fs::symlink_metadata(&final_target).is_ok() {
                break result;
            }
            attempt += 1;
            std::thread::sleep(std::time::Duration::from_millis(40 * attempt));
            cancel_check(prog)?;
            verify_final_stage(&plan, &guard, prog)?;
            verify_sources(&plan, prog)?;
        };
        drop(target_handle);
        drop(final_locked);
        drop(locked);
        match result {
            Ok(()) => {
                drop(publish_world_locks);
            }
            Err(e) => {
                if fs::symlink_metadata(&final_target).is_ok() || is_already_exists_error(&e) {
                    return Err(changed(format!(
                        "{RECONFIRM}（目标版本已存在或被外部抢占：{}）",
                        final_target.display()
                    )));
                }
                return Err(failed(format!(
                    "发布升级实例失败（{}）：{e}",
                    final_target.display()
                )));
            }
        }
        // 已成功发布；仅清理本事务暂存的空父目录，绝不回滚已发布的新实例。
        guard
            .owned
            .dirs
            .retain(|k, _| k != &target_rel && !k.starts_with(&format!("{target_rel}/")));
        guard
            .owned
            .files
            .retain(|k, _| !k.starts_with(&format!("{target_rel}/")));
        if let Some(residual) = cleanup_guard(&mut guard) {
            crate::log_warn!(
                "升级实例已发布，但暂存目录清理失败，残留路径：{}",
                residual.display()
            );
        }
        Ok(())
    })();

    match body {
        Ok(()) => Ok(()),
        Err(e) => {
            let residual = cleanup_guard(&mut guard);
            Err(attach_residual(e, residual))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::modpack::{UpgradeFileSink as _, UpgradeNestedScratch as _};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    fn fixture(tag: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("仓库根目录")
            .join("Temp");
        fs::create_dir_all(&base).unwrap();
        let root = base.join(format!("g10-upgrade-{tag}-{}", uuid::Uuid::new_v4()));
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
        write(path, serde_json::to_string_pretty(value).unwrap().as_bytes());
    }

    fn sha1_hex(data: &[u8]) -> String {
        use sha1::Digest as _;
        format!("{:x}", sha1::Sha1::digest(data))
    }

    fn cfg() -> Settings {
        Settings {
            version_isolation: true,
            download_engine: "v2".into(),
            download_threads: 2,
            ..Default::default()
        }
    }

    fn prog() -> Progress {
        Progress::new("升级")
    }

    fn emitter() -> Emitter {
        Emitter::new(|_, _| {})
    }

    fn version_json(id: &str, mc: &str, loader_kind: Option<(&str, &str)>) -> Value {
        let (main_class, libs) = match loader_kind {
            Some(("fabric", ver)) => (
                "net.fabricmc.loader.impl.launch.knot.KnotClient",
                vec![json!({"name": format!("net.fabricmc:fabric-loader:{ver}")})],
            ),
            Some(("forge", ver)) => (
                "cpw.mods.bootstraplauncher.BootstrapLauncher",
                vec![json!({"name": format!("net.minecraftforge:forge:{mc}-{ver}")})],
            ),
            Some(("neoforge", ver)) => (
                "cpw.mods.bootstraplauncher.BootstrapLauncher",
                vec![json!({"name": format!("net.neoforged:neoforge:{ver}")})],
            ),
            _ => ("net.minecraft.client.main.Main", vec![json!({"name": "com.example:lib:1.0"})]),
        };
        json!({
            "id": id,
            "type": "release",
            "mainClass": main_class,
            "clientVersion": mc,
            "assets": "5",
            "assetIndex": {"id": "5", "url": "https://example.invalid/5.json"},
            "downloads": {"client": {"url": "https://example.invalid/client.jar"}},
            "libraries": libs,
            "releaseTime": "2024-01-01T00:00:00+00:00",
            "time": "2024-01-01T00:00:00+00:00"
        })
    }

    fn make_instance(
        root: &Path,
        id: &str,
        mc: &str,
        loader_kind: Option<(&str, &str)>,
        jar: &[u8],
    ) -> PathBuf {
        let dir = root.join("versions").join(id);
        write_json(
            &dir.join(format!("{id}.json")),
            &version_json(id, mc, loader_kind),
        );
        write(&dir.join(format!("{id}.jar")), jar);
        dir
    }

    fn make_old_manifest(instance: &Path, pack: &str, version: &str, mc: &str) {
        write_json(
            &instance.join("glaze").join("install.json"),
            &json!({
                "schema": 1,
                "source": "modpack",
                "loader": {"kind": "fabric", "version": "0.15.11"},
                "base_id": mc,
                "mc_version": mc,
                "installed_at": "2026-01-01T00:00:00Z",
                "asset_index": "5",
                "asset_count": 1,
                "pack_name": pack,
                "pack_version": version,
                "files": []
            }),
        );
    }

    fn zip_bytes(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            w.start_file(name.as_str(), opts).unwrap();
            w.write_all(data).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn mrpack_bytes(
        name: &str,
        version: &str,
        mc: &str,
        loader_ver: &str,
        files: Vec<(String, Vec<u8>, String)>,
        overrides: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let index_files: Vec<Value> = files
            .iter()
            .map(|(path, data, url)| {
                json!({
                    "path": path,
                    "hashes": {"sha1": sha1_hex(data)},
                    "downloads": [url],
                    "fileSize": data.len()
                })
            })
            .collect();
        let index = json!({
            "formatVersion": 1,
            "game": "minecraft",
            "versionId": version,
            "name": name,
            "files": index_files,
            "dependencies": {"minecraft": mc, "fabric-loader": loader_ver}
        });
        let mut entries = vec![(
            "modrinth.index.json".to_string(),
            serde_json::to_vec_pretty(&index).unwrap(),
        )];
        for &(rel, data) in overrides {
            entries.push((format!("overrides/{rel}"), data.to_vec()));
        }
        zip_bytes(&entries)
    }

    fn mrpack_cf_bytes(
        name: &str,
        version: &str,
        mc: &str,
        loader_id: &str,
        overrides: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let manifest = json!({
            "manifestType": "minecraftModpack",
            "minecraft": {
                "version": mc,
                "modLoaders": [{"id": loader_id, "primary": true}]
            },
            "name": name,
            "version": version,
            "files": [],
            "overrides": "overrides"
        });
        let mut entries = vec![(
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )];
        for &(rel, data) in overrides {
            entries.push((format!("overrides/{rel}"), data.to_vec()));
        }
        zip_bytes(&entries)
    }

    fn mrpack_deps_bytes(deps: Value, overrides: &[(&str, &[u8])]) -> Vec<u8> {
        let index = json!({
            "formatVersion": 1,
            "game": "minecraft",
            "versionId": "1.0",
            "name": "Deps",
            "files": [],
            "dependencies": deps
        });
        let mut entries = vec![(
            "modrinth.index.json".to_string(),
            serde_json::to_vec_pretty(&index).unwrap(),
        )];
        for &(rel, data) in overrides {
            entries.push((format!("overrides/{rel}"), data.to_vec()));
        }
        zip_bytes(&entries)
    }

    fn cfpack_loaders_bytes(
        name: &str,
        version: &str,
        mc: &str,
        loaders: &[(&str, bool)],
        overrides: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let mod_loaders: Vec<Value> = loaders
            .iter()
            .map(|&(id, primary)| json!({"id": id, "primary": primary}))
            .collect();
        let manifest = json!({
            "manifestType": "minecraftModpack",
            "minecraft": {"version": mc, "modLoaders": mod_loaders},
            "name": name,
            "version": version,
            "files": [],
            "overrides": "overrides"
        });
        let mut entries = vec![(
            "manifest.json".to_string(),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )];
        for &(rel, data) in overrides {
            entries.push((format!("overrides/{rel}"), data.to_vec()));
        }
        zip_bytes(&entries)
    }

    fn make_mrpack_file(path: &Path, bytes: &[u8]) {
        write(path, bytes);
    }

    type Routes = Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>;

    async fn spawn_server(routes: Routes) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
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
        format!("http://{addr}")
    }

    fn tree_snapshot(base: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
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

    fn hidden_upgrade_dirs(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".glaze-upgrade-"))
            .collect()
    }

    fn preview_snapshot(plan: &UpgradePlan) -> UpgradePreview {
        plan.preview().clone()
    }

    #[tokio::test]
    async fn upgrade_converts_pack_to_new_instance_and_keeps_old() {
        let root = fixture("flow");
        let base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        make_old_manifest(&old, "OldPack", "1.0", "1.20.1");
        write(&old.join("config/shared.toml"), b"old config");
        write(&old.join("config/old_only.toml"), b"old only");
        write(&old.join("options.txt"), b"old options");
        write(&old.join("saves/World/level.dat"), b"old level");
        write(&old.join("mods/old.jar"), b"old mod");
        write(&old.join("mods/disabled.jar.disabled"), b"old disabled");

        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        let new_mod = b"new shared mod".to_vec();
        let new_only_mod = b"new only mod".to_vec();
        routes.lock().unwrap().insert("/mods/old.jar".into(), (200, new_mod.clone()));
        routes
            .lock()
            .unwrap()
            .insert("/mods/new.jar".into(), (200, new_only_mod.clone()));
        let base_url = spawn_server(routes).await;

        let pack_path = root.join("flow.mrpack");
        let pack = mrpack_bytes(
            "NewPack",
            "2.0",
            "1.20.1",
            "0.15.11",
            vec![
                ("mods/old.jar".into(), new_mod.clone(), format!("{base_url}/mods/old.jar")),
                ("mods/new.jar".into(), new_only_mod.clone(), format!("{base_url}/mods/new.jar")),
            ],
            &[
                ("config/shared.toml", b"new config"),
                ("config/new_only.toml", b"new only"),
                ("saves/World/level.dat", b"new level"),
                ("kubejs/script.js", b"console.log('new')"),
            ],
        );
        make_mrpack_file(&pack_path, &pack);
        let old_before = tree_snapshot(&old);
        let base_before = tree_snapshot(&base);

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "NewTarget", &pack_path, &prog())
            .await
            .unwrap();
        let p = preview_snapshot(&plan);
        assert_eq!(p.source, "OldPack");
        assert_eq!(p.target, "NewTarget");
        assert_eq!(p.old_pack, "OldPack");
        assert_eq!(p.old_version, "1.0");
        assert_eq!(p.new_pack, "NewPack");
        assert_eq!(p.new_version, "2.0");
        assert!(p.origin.contains("Modrinth") && p.origin.contains("flow.mrpack"));
        assert_eq!(p.mc, "1.20.1");
        assert_eq!(p.loader, "Fabric 0.15.11");
        assert_eq!(
            p.config_conflicts,
            vec!["config/shared.toml".to_string()]
        );
        assert!(p.old_only_configs.contains(&"config/old_only.toml".to_string()));
        assert!(p.old_only_configs.contains(&"options.txt".to_string()));
        assert!(p.worlds.iter().any(|w| w.contains("World → World (旧实例)")));
        assert!(p.worlds.iter().any(|w| w.as_str() == "World（新版自带）"));
        assert!(p.changes.iter().any(|c| c.contains("mods/old.jar") && c.contains("同名不同内容")));
        assert!(p.changes.iter().any(|c| c.contains("mods/disabled.jar.disabled") && c.contains("旧独有")));
        assert!(p.changes.iter().any(|c| c.contains("mods/new.jar") && c.contains("新独有")));
        assert!(p.changes.iter().any(|c| c.contains("kubejs/script.js") && c.contains("新独有")));
        assert!(p.missing.is_empty());
        assert!(p.warnings.iter().any(|w| w.contains("两份实例差异")));
        assert!(p.required_bytes > 0);

        apply_upgrade(
            plan,
            &[
                "config/shared.toml".to_string(),
                "config/shared.toml".to_string(),
            ],
            &prog(),
        )
        .unwrap();
        assert_eq!(tree_snapshot(&old), old_before, "旧实例必须完全不变");
        assert_eq!(tree_snapshot(&base), base_before);
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let target = root.join("versions/NewTarget");
        let vjson: Value = serde_json::from_slice(&fs::read(target.join("NewTarget.json")).unwrap()).unwrap();
        assert_eq!(vjson["id"], "NewTarget");
        assert_eq!(vjson["clientVersion"], "1.20.1");
        assert!(vjson["libraries"].as_array().unwrap().iter().any(|l| {
            l["name"].as_str() == Some("net.fabricmc:fabric-loader:0.15.11")
        }));
        assert_eq!(fs::read(target.join("NewTarget.jar")).unwrap(), b"base-jar");
        let mf: manifest::InstallManifest =
            serde_json::from_slice(&fs::read(target.join("glaze/install.json")).unwrap()).unwrap();
        assert_eq!(mf.schema, 1);
        assert_eq!(mf.source, "modpack");
        assert_eq!(mf.pack_name, "NewPack");
        assert_eq!(mf.pack_version, "2.0");
        assert_eq!(mf.mc_version, "1.20.1");
        assert_eq!(mf.loader.as_ref().unwrap().kind, "fabric");
        assert_eq!(mf.loader.as_ref().unwrap().version, "0.15.11");

        assert_eq!(fs::read(target.join("mods/old.jar")).unwrap(), new_mod);
        assert_eq!(fs::read(target.join("mods/new.jar")).unwrap(), new_only_mod);
        assert!(!target.join("mods/disabled.jar.disabled").exists());
        assert_eq!(fs::read(target.join("config/shared.toml")).unwrap(), b"old config");
        assert_eq!(fs::read(target.join("config/new_only.toml")).unwrap(), b"new only");
        assert_eq!(fs::read(target.join("config/old_only.toml")).unwrap(), b"old only");
        assert_eq!(fs::read(target.join("options.txt")).unwrap(), b"old options");
        assert_eq!(fs::read(target.join("saves/World/level.dat")).unwrap(), b"new level");
        assert_eq!(fs::read(target.join("saves/World (旧实例)/level.dat")).unwrap(), b"old level");
        assert_eq!(fs::read(target.join("kubejs/script.js")).unwrap(), b"console.log('new')");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn nested_mrpack_and_curseforge_work_without_old_manifest() {
        let root = fixture("nested-cf");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldNoManifest", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("config/old.toml"), b"old");
        let old_before = tree_snapshot(&old);

        let inner = mrpack_bytes(
            "InnerPack",
            "2.1",
            "1.20.1",
            "0.15.11",
            vec![],
            &[("config/inner.toml", b"inner")],
        );
        let nested_path = root.join("nested.zip");
        write(
            &nested_path,
            &zip_bytes(&[
                ("inner.mrpack".to_string(), inner),
                ("readme.txt".to_string(), b"wrapper".to_vec()),
            ]),
        );
        let plan = prepare_upgrade(
            &emitter(),
            &cfg(),
            &root,
            "OldNoManifest",
            "NestedTarget",
            &nested_path,
            &prog(),
        )
        .await
        .unwrap();
        let p = preview_snapshot(&plan);
        assert_eq!(p.old_pack, "未知");
        assert_eq!(p.old_version, "未知");
        assert_eq!(p.new_pack, "InnerPack");
        assert!(p.origin.contains("嵌套 Modrinth") && p.origin.contains("nested.zip"));
        assert!(p.warnings.iter().any(|w| w.contains("没有安装清单")));
        assert!(p.changes.iter().any(|c| c.contains("config/inner.toml") && c.contains("新独有")));
        assert!(p.old_only_configs.contains(&"config/old.toml".to_string()));
        apply_upgrade(plan, &[], &prog()).unwrap();
        assert_eq!(
            fs::read(root.join("versions/NestedTarget/config/inner.toml")).unwrap(),
            b"inner"
        );
        assert_eq!(
            fs::read(root.join("versions/NestedTarget/config/old.toml")).unwrap(),
            b"old"
        );
        assert_eq!(tree_snapshot(&old), old_before);

        let cf_path = root.join("cf.zip");
        write(
            &cf_path,
            &mrpack_cf_bytes(
                "CFPack",
                "3.0",
                "1.20.1",
                "fabric-0.15.11",
                &[("config/cf.toml", b"cf")],
            ),
        );
        let plan = prepare_upgrade(
            &emitter(),
            &cfg(),
            &root,
            "OldNoManifest",
            "CFTarget",
            &cf_path,
            &prog(),
        )
        .await
        .unwrap();
        let p = preview_snapshot(&plan);
        assert_eq!(p.new_pack, "CFPack");
        assert_eq!(p.new_version, "3.0");
        assert!(p.origin.contains("CurseForge") && p.origin.contains("cf.zip"));
        assert!(p.missing.is_empty());
        apply_upgrade(plan, &[], &prog()).unwrap();
        assert_eq!(
            fs::read(root.join("versions/CFTarget/config/cf.toml")).unwrap(),
            b"cf"
        );
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn missing_files_are_visible_and_block_apply() {
        let root = fixture("missing");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        let old_before = tree_snapshot(&old);
        let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
        routes.lock().unwrap().insert("/missing.jar".into(), (404, Vec::new()));
        let base_url = spawn_server(routes).await;
        let pack_path = root.join("missing.mrpack");
        let pack = mrpack_bytes(
            "MissingPack",
            "1.0",
            "1.20.1",
            "0.15.11",
            vec![("mods/missing.jar".into(), b"data".to_vec(), format!("{base_url}/missing.jar"))],
            &[],
        );
        make_mrpack_file(&pack_path, &pack);
        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "MissingTarget", &pack_path, &prog())
            .await
            .unwrap();
        assert!(!plan.preview().missing.is_empty());
        let err = apply_upgrade(plan, &[], &prog()).unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("缺失")));
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(!root.join("versions/MissingTarget").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let corrupt = root.join("corrupt.mrpack");
        write(&corrupt, b"not a zip");
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "CorruptTarget", &corrupt, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(_)));
        assert!(!root.join("versions/CorruptTarget").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn shared_mode_and_base_mismatch_are_rejected_without_writes() {
        let root = fixture("guards");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.10")), b"old-jar");
        // manifest 冒充新版本，实际 JSON 仍是 0.15.10，绝不能被当成 0.15.11 底座。
        write_json(
            &old.join("glaze/install.json"),
            &json!({
                "schema": 1, "source": "modpack",
                "loader": {"kind": "fabric", "version": "0.15.11"},
                "base_id": "1.20.1", "mc_version": "1.20.1",
                "installed_at": "2026-01-01T00:00:00Z",
                "asset_index": "5", "asset_count": 1,
                "pack_name": "Old", "pack_version": "1", "files": []
            }),
        );
        let pack_path = root.join("needs-new.mrpack");
        write(
            &pack_path,
            &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[]),
        );
        let before = tree_snapshot(&root);
        let mut shared = cfg();
        shared.version_isolation = false;
        let err = prepare_upgrade(&emitter(), &shared, &root, "OldPack", "SharedTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("共享目录模式")));
        assert_eq!(tree_snapshot(&root), before);
        assert!(hidden_upgrade_dirs(&root).is_empty());

        // 移除不匹配的底座后，只剩 0.15.10 旧实例；必须安全拒绝而不是冒充新版。
        fs::remove_dir_all(root.join("versions/BaseFabric")).unwrap();
        let before = tree_snapshot(&root);
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "MismatchTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("未找到") && m.contains("0.15.11")));
        assert_eq!(tree_snapshot(&root), before);
        assert!(hidden_upgrade_dirs(&root).is_empty());
        assert!(!root.join("versions/MismatchTarget").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn unfinished_transaction_occupied_world_and_existing_target_block() {
        let root = fixture("busy");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("saves/World/session.lock"), b"lock");
        let pack_path = root.join("pack.mrpack");
        write(&pack_path, &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[]));
        let old_before = tree_snapshot(&old);

        let lock = SessionLockGuard::acquire(&old.join("saves/World"), "旧存档").unwrap();
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "LockedTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("占用") || m.contains("运行")));
        drop(lock);
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let tx = old.join("glaze/mod-batches").join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(tx.join("stage")).unwrap();
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "TxTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("未完成")));
        fs::remove_dir_all(old.join("glaze")).unwrap();
        assert!(hidden_upgrade_dirs(&root).is_empty());

        fs::create_dir_all(root.join("versions/ExistingTarget")).unwrap();
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "ExistingTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(_)));
        assert!(hidden_upgrade_dirs(&root).is_empty());
        assert_eq!(tree_snapshot(&old), old_before);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn tamper_after_preview_is_rejected_and_cleaned() {
        let root = fixture("tamper");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("saves/World/level.dat"), b"old1");
        let pack_path = root.join("pack.mrpack");
        write(
            &pack_path,
            &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[("config/a.toml", b"new1")]),
        );

        // 旧实例预览后变化。
        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "TamperOld", &pack_path, &prog())
            .await
            .unwrap();
        write(&old.join("saves/World/level.dat"), b"old2");
        let old_after_tamper = tree_snapshot(&old);
        let err = apply_upgrade(plan, &[], &prog()).unwrap_err();
        assert!(matches!(err, UpgradeError::Changed(_)));
        assert_eq!(tree_snapshot(&old), old_after_tamper);
        assert!(!root.join("versions/TamperOld").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());

        // 暂存目标等长篡改。
        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "TamperStage", &pack_path, &prog())
            .await
            .unwrap();
        let stage_file = plan
            .stage_path
            .join(format!("versions/{}/config/a.toml", plan.target));
        write(&stage_file, b"new2");
        let err = apply_upgrade(plan, &[], &prog()).unwrap_err();
        assert!(matches!(err, UpgradeError::Changed(_)));
        assert!(!root.join("versions/TamperStage").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());

        // 同摘要同大小但换了文件身份：仍须拒绝。
        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "TamperId", &pack_path, &prog())
            .await
            .unwrap();
        let stage_file = plan
            .stage_path
            .join(format!("versions/{}/config/a.toml", plan.target));
        fs::remove_file(&stage_file).unwrap();
        write(&stage_file, b"new1");
        let err = apply_upgrade(plan, &[], &prog()).unwrap_err();
        assert!(matches!(err, UpgradeError::Changed(_) | UpgradeError::Failed(_)));
        assert!(!root.join("versions/TamperId").exists());
        // Replaced file identity is not ours. Failure must preserve it and report residual.
        assert_eq!(fs::read(&stage_file).unwrap(), b"new1");
        assert_eq!(hidden_upgrade_dirs(&root).len(), 1);
        assert!(matches!(&err, UpgradeError::Failed(msg) | UpgradeError::Changed(msg) if msg.contains("残留")));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn dangerous_paths_and_faults_do_not_publish_or_touch_old() {
        let root = fixture("faults");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("config/shared.toml"), b"old");
        let old_before = tree_snapshot(&old);

        for (idx, bad) in [
            ("glaze/missing-files.json", b"bad".as_slice()),
            ("natives/evil.dll", b"bad".as_slice()),
            ("../escape.txt", b"bad".as_slice()),
            ("OldPack.json", b"bad".as_slice()),
        ]
        .into_iter()
        .enumerate()
        {
            let path = root.join(format!("bad-{idx}.mrpack"));
            write(
                &path,
                &mrpack_bytes("Bad", "1", "1.20.1", "0.15.11", vec![], &[(bad.0, bad.1)]),
            );
            let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "BadTarget", &path, &prog())
                .await
                .unwrap_err();
            assert!(matches!(err, UpgradeError::Failed(_)));
        }
        let case_pack = root.join("case.mrpack");
        write(
            &case_pack,
            &mrpack_bytes(
                "Case",
                "1",
                "1.20.1",
                "0.15.11",
                vec![],
                &[("config/A.toml", b"a"), ("config/a.toml", b"b")],
            ),
        );
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "CaseTarget", &case_pack, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("碰撞")));
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let pack_path = root.join("good.mrpack");
        write(
            &pack_path,
            &mrpack_bytes(
                "Good",
                "2",
                "1.20.1",
                "0.15.11",
                vec![],
                &[("config/shared.toml", b"new")],
            ),
        );
        let faults = UpgradeFaults {
            base_write_fail_at: Some(0),
            ..Default::default()
        };
        let err = prepare_inner(&emitter(), &cfg(), &root, "OldPack", "FailBase", &pack_path, &prog(), faults)
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("写入")));
        assert!(!root.join("versions/FailBase").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let faults = UpgradeFaults {
            free_bytes: Some(1),
            ..Default::default()
        };
        let err = prepare_inner(&emitter(), &cfg(), &root, "OldPack", "NoSpace", &pack_path, &prog(), faults)
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("空间不足")));
        assert!(!root.join("versions/NoSpace").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "WriteFail", &pack_path, &prog())
            .await
            .unwrap();
        let faults = UpgradeFaults {
            apply_write_fail_at: Some(0),
            ..Default::default()
        };
        let err = apply_inner(plan, &["config/shared.toml".to_string()], &prog(), faults).unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(_)));
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(!root.join("versions/WriteFail").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "CancelTarget", &pack_path, &prog())
            .await
            .unwrap();
        let bad_keep = apply_upgrade(plan, &["../escape.txt".to_string()], &prog()).unwrap_err();
        assert!(matches!(bad_keep, UpgradeError::Failed(_)));
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "CancelTarget", &pack_path, &prog())
            .await
            .unwrap();
        let cancel_prog = prog();
        cancel_prog.cancel.store(true, Ordering::Relaxed);
        let err = apply_upgrade(plan, &[], &cancel_prog).unwrap_err();
        assert_eq!(err, UpgradeError::Cancelled);
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(!root.join("versions/CancelTarget").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn external_preemption_and_unowned_stage_entry_are_preserved() {
        let root = fixture("preempt");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        let old_before = tree_snapshot(&old);
        let pack_path = root.join("pack.mrpack");
        write(&pack_path, &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[]));

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "Preempt", &pack_path, &prog())
            .await
            .unwrap();
        let preempt_target = root.join("versions/Preempt");
        let faults = UpgradeFaults {
            before_publish: Some(Box::new(move |_stage| {
                fs::create_dir_all(&preempt_target).unwrap();
            })),
            ..Default::default()
        };
        let err = apply_inner(plan, &[], &prog(), faults).unwrap_err();
        assert!(matches!(err, UpgradeError::Changed(_)));
        assert!(root.join("versions/Preempt").is_dir(), "外部抢占目录必须保留");
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(hidden_upgrade_dirs(&root).is_empty());
        fs::remove_dir_all(root.join("versions/Preempt")).unwrap();

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "ExternalStage", &pack_path, &prog())
            .await
            .unwrap();
        let stage_path = plan.stage_path.clone();
        let external = stage_path.join("external.txt");
        let ext = external.clone();
        let faults = UpgradeFaults {
            before_publish: Some(Box::new(move |_stage| {
                fs::write(&ext, b"keep me").unwrap();
            })),
            ..Default::default()
        };
        let err = apply_inner(plan, &[], &prog(), faults).unwrap_err();
        let msg = match err {
            UpgradeError::Failed(m) | UpgradeError::Changed(m) => m,
            UpgradeError::Cancelled => panic!("不应取消"),
        };
        assert!(msg.contains("残留路径"), "必须报告残留路径：{msg}");
        assert_eq!(fs::read(&external).unwrap(), b"keep me");
        assert!(!root.join("versions/ExternalStage").exists());
        assert_eq!(tree_snapshot(&old), old_before);
        let _ = fs::remove_dir_all(&stage_path);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn dropped_preview_cleans_staging_and_keeps_target_free() {
        let root = fixture("drop");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        let pack_path = root.join("pack.mrpack");
        write(&pack_path, &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[]));
        let old_before = tree_snapshot(&old);
        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "Dropped", &pack_path, &prog())
            .await
            .unwrap();
        let stage = plan.stage_path.clone();
        assert!(stage.is_dir());
        drop(plan);
        assert!(!stage.exists());
        assert!(!root.join("versions/Dropped").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());
        assert_eq!(tree_snapshot(&old), old_before);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn hardlink_in_old_instance_is_rejected_safely() {
        let root = fixture("hardlink");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("config/a.toml"), b"same");
        fs::hard_link(
            old.join("config/a.toml"),
            old.join("config/b.toml"),
        )
        .unwrap();
        let pack_path = root.join("pack.mrpack");
        write(&pack_path, &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[]));
        let before = tree_snapshot(&old);
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "HardlinkTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("链接")));
        assert_eq!(tree_snapshot(&old), before);
        assert!(!root.join("versions/HardlinkTarget").exists());
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn strict_loader_parsing_rejects_empty_unknown_and_multiple() {
        let root = fixture("loader-strict");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        let old_before = tree_snapshot(&old);

        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            (
                "empty",
                mrpack_deps_bytes(json!({"minecraft": "1.20.1", "fabric-loader": " "}), &[]),
                "为空",
            ),
            (
                "multi",
                mrpack_deps_bytes(
                    json!({"minecraft": "1.20.1", "fabric-loader": "0.15.11", "forge": "47.2.0"}),
                    &[],
                ),
                "多个加载器",
            ),
            (
                "unknown",
                mrpack_deps_bytes(
                    json!({"minecraft": "1.20.1", "weird-loader": "1.0"}),
                    &[],
                ),
                "无法识别",
            ),
            (
                "nonstandard",
                mrpack_deps_bytes(
                    json!({"minecraft": "1.20.1", "fabric_loader": "0.15.11"}),
                    &[],
                ),
                "无法识别",
            ),
            (
                "duplicate-case",
                mrpack_deps_bytes(
                    json!({
                        "minecraft": "1.20.1",
                        "fabric-loader": "0.15.11",
                        "Fabric-Loader": "0.15.11"
                    }),
                    &[],
                ),
                "重复",
            ),
            (
                "cf-unknown",
                cfpack_loaders_bytes(
                    "CfUnknown",
                    "1",
                    "1.20.1",
                    &[("optifine-1.20.1", true)],
                    &[],
                ),
                "无法识别",
            ),
            (
                "cf-multi",
                cfpack_loaders_bytes(
                    "CfMulti",
                    "1",
                    "1.20.1",
                    &[("fabric-0.15.11", true), ("forge-47.2.0", false)],
                    &[],
                ),
                "多个加载器",
            ),
        ];
        for (tag, bytes, needle) in cases {
            let path = root.join(format!("{tag}.zip"));
            write(&path, &bytes);
            let err = prepare_upgrade(
                &emitter(),
                &cfg(),
                &root,
                "OldPack",
                "StrictTarget",
                &path,
                &prog(),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(&err, UpgradeError::Failed(m) if m.contains(needle)),
                "case {tag}: unexpected error {err:?}"
            );
        }
        assert_eq!(tree_snapshot(&old), old_before);
        assert!(hidden_upgrade_dirs(&root).is_empty());
        assert!(!root.join("versions/StrictTarget").exists());

        // 单个别名大小写键必须按同一规范化键取值，不能静默降级为 vanilla。
        let case_path = root.join("case-loader.zip");
        write(
            &case_path,
            &mrpack_deps_bytes(
                json!({"minecraft": "1.20.1", "Fabric-Loader": "0.15.11"}),
                &[],
            ),
        );
        let plan = prepare_upgrade(
            &emitter(),
            &cfg(),
            &root,
            "OldPack",
            "CaseLoaderTarget",
            &case_path,
            &prog(),
        )
        .await
        .unwrap();
        assert_eq!(plan.preview().loader, "Fabric 0.15.11");
        drop(plan);
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn empty_dirs_and_zero_byte_configs_are_preserved() {
        let root = fixture("empty");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("config/zero_old.toml"), b"");
        write(&old.join("config/conflict_zero.toml"), b"");
        fs::create_dir_all(old.join("config/empty_dir")).unwrap();
        fs::create_dir_all(old.join("defaultconfigs/empty_dc")).unwrap();
        fs::create_dir_all(old.join("saves/EmptyWorld")).unwrap();
        let old_before = tree_snapshot(&old);
        let pack_path = root.join("empty.mrpack");
        write(
            &pack_path,
            &mrpack_bytes(
                "EmptyPack",
                "1",
                "1.20.1",
                "0.15.11",
                vec![],
                &[
                    ("config/conflict_zero.toml", b"new"),
                    ("config/new_zero.bin", b""),
                ],
            ),
        );
        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "EmptyTarget", &pack_path, &prog())
            .await
            .unwrap();
        let p = preview_snapshot(&plan);
        assert!(p.old_only_configs.contains(&"config/zero_old.toml".to_string()));
        assert!(p.config_conflicts.contains(&"config/conflict_zero.toml".to_string()));
        assert!(p.worlds.iter().any(|w| w.as_str() == "EmptyWorld"));
        apply_upgrade(plan, &["config/conflict_zero.toml".to_string()], &prog()).unwrap();
        assert_eq!(tree_snapshot(&old), old_before);
        let target = root.join("versions/EmptyTarget");
        assert!(target.join("config/empty_dir").is_dir());
        assert!(target.join("defaultconfigs/empty_dc").is_dir());
        assert!(target.join("saves/EmptyWorld").is_dir());
        assert_eq!(fs::read(target.join("config/zero_old.toml")).unwrap(), b"");
        assert_eq!(fs::read(target.join("config/conflict_zero.toml")).unwrap(), b"");
        assert_eq!(fs::read(target.join("config/new_zero.bin")).unwrap(), b"");
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn upgrade_cleanup_retries_briefly_locked_root() {
        let root = fixture("locked-root");
        let stage = root.join(".glaze-upgrade-locked");
        fs::create_dir(&stage).unwrap();
        let (lock, id, canonical) = open_plain_dir_locked(&stage, "暂存目录").unwrap();
        let mut guard = StagingGuard::new(stage.clone(), canonical, id);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(lock);
        });
        let residual = cleanup_guard(&mut guard);
        release.join().unwrap();
        assert!(residual.is_none());
        assert!(!stage.exists());
        fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn cleanup_never_claims_external_file_or_replaced_identity_in_subdir() {
        let root = fixture("cleanup-own");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        let old_before = tree_snapshot(&old);
        let pack_path = root.join("pack.mrpack");
        write(
            &pack_path,
            &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[("config/a.toml", b"new")]),
        );

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "ExtSub", &pack_path, &prog())
            .await
            .unwrap();
        let stage_path = plan.stage_path.clone();
        let external = stage_path.join("versions/ExtSub/config/external.txt");
        fs::write(&external, b"external keep").unwrap();
        let err = apply_upgrade(plan, &[], &prog()).unwrap_err();
        let msg = match err {
            UpgradeError::Failed(m) | UpgradeError::Changed(m) => m,
            UpgradeError::Cancelled => panic!("不应取消"),
        };
        assert!(msg.contains("残留路径"), "外部条目存在时必须报告残留：{msg}");
        assert_eq!(fs::read(&external).unwrap(), b"external keep");
        assert!(!root.join("versions/ExtSub").exists());
        assert_eq!(tree_snapshot(&old), old_before);
        let _ = fs::remove_dir_all(&stage_path);

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "SwapId", &pack_path, &prog())
            .await
            .unwrap();
        let stage_path = plan.stage_path.clone();
        let replaced = stage_path.join("versions/SwapId/config/a.toml");
        fs::remove_file(&replaced).unwrap();
        fs::write(&replaced, b"new").unwrap();
        let err = apply_upgrade(plan, &[], &prog()).unwrap_err();
        let msg = match err {
            UpgradeError::Failed(m) | UpgradeError::Changed(m) => m,
            UpgradeError::Cancelled => panic!("不应取消"),
        };
        assert!(msg.contains("残留路径"), "同路径换身份时必须保留并报告：{msg}");
        assert_eq!(fs::read(&replaced).unwrap(), b"new");
        assert!(!root.join("versions/SwapId").exists());
        assert_eq!(tree_snapshot(&old), old_before);
        let _ = fs::remove_dir_all(&stage_path);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_special_paths_are_case_insensitive_with_actual_spelling() {
        let root = fixture("case-paths");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        write(&old.join("Config/shared.toml"), b"old shared");
        write(&old.join("Config/Old.toml"), b"old only");
        write(&old.join("DefaultConfigs/d.toml"), b"old dc");
        write(&old.join("Options.txt"), b"old options");
        write(&old.join("Saves/World/level.dat"), b"old level");
        write(&old.join("Saves/World/session.lock"), b"lock");
        let old_before = tree_snapshot(&old);
        let pack_path = root.join("case.mrpack");
        write(
            &pack_path,
            &mrpack_bytes(
                "CasePack",
                "2",
                "1.20.1",
                "0.15.11",
                vec![],
                &[
                    ("config/shared.toml", b"new shared"),
                    ("defaultconfigs/d.toml", b"new dc"),
                    ("options.txt", b"new options"),
                    ("saves/World/level.dat", b"new level"),
                ],
            ),
        );

        // 最终世界占用锁必须覆盖实际拼写 Saves/World。
        let lock = SessionLockGuard::acquire(&old.join("Saves/World"), "旧存档").unwrap();
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "LockCase", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("占用") || m.contains("运行")));
        drop(lock);
        assert!(hidden_upgrade_dirs(&root).is_empty());

        let plan = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "CaseTarget", &pack_path, &prog())
            .await
            .unwrap();
        let p = preview_snapshot(&plan);
        assert!(p.config_conflicts.contains(&"config/shared.toml".to_string()));
        assert!(p.config_conflicts.contains(&"defaultconfigs/d.toml".to_string()));
        assert!(p.config_conflicts.contains(&"options.txt".to_string()));
        assert!(p.old_only_configs.contains(&"config/Old.toml".to_string()));
        assert!(p.worlds.iter().any(|w| w.contains("World → World (旧实例)")));
        apply_upgrade(
            plan,
            &[
                "config/shared.toml".to_string(),
                "defaultconfigs/d.toml".to_string(),
                "options.txt".to_string(),
            ],
            &prog(),
        )
        .unwrap();
        assert_eq!(tree_snapshot(&old), old_before);
        let target = root.join("versions/CaseTarget");
        assert_eq!(fs::read(target.join("config/shared.toml")).unwrap(), b"old shared");
        assert_eq!(fs::read(target.join("config/Old.toml")).unwrap(), b"old only");
        assert_eq!(fs::read(target.join("defaultconfigs/d.toml")).unwrap(), b"old dc");
        assert_eq!(fs::read(target.join("options.txt")).unwrap(), b"old options");
        assert_eq!(fs::read(target.join("saves/World/level.dat")).unwrap(), b"new level");
        assert_eq!(
            fs::read(target.join("saves/World (旧实例)/level.dat")).unwrap(),
            b"old level"
        );
        assert!(hidden_upgrade_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stage_writer_temp_dir_preserves_unknown_and_replaced_file() {
        let root = fixture("temp-stage");
        fs::create_dir_all(root.join("versions")).unwrap();
        let root_canon = fs::canonicalize(&root).unwrap();
        let versions_canon = fs::canonicalize(root.join("versions")).unwrap();
        let (stage, stage_canon, stage_id) = create_staging_dir_with_prefix(
            &root,
            &root_canon,
            &versions_canon,
            UPGRADE_STAGE_PREFIX,
            &prog(),
        )
        .unwrap();
        let mut guard = StagingGuard::new(stage.clone(), stage_canon.clone(), stage_id);
        let versions_dir = stage.join("versions");
        fs::create_dir(&versions_dir).unwrap();
        let (handle, versions_id, _) =
            open_plain_dir_locked(&versions_dir, "版本目录").unwrap();
        drop(handle);
        guard
            .owned
            .dirs
            .insert("versions".to_string(), versions_id);
        let target_dir = versions_dir.join("T");
        fs::create_dir(&target_dir).unwrap();
        let (handle, target_id, _) =
            open_plain_dir_locked(&target_dir, "目标目录").unwrap();
        drop(handle);
        guard
            .owned
            .dirs
            .insert("versions/T".to_string(), target_id);

        let mut writer = StageWriter::new(&guard, &stage, &stage_canon, "T").unwrap();
        let temp = writer
            .create_temp_stage(".glaze-missing-test", &prog())
            .unwrap();
        fs::write(temp.join("unknown.bin"), b"keep").unwrap();
        let err = writer
            .cleanup_temp_stage(&temp.join("file.jar"), None, &prog())
            .unwrap_err();
        assert!(err.contains("保留"));
        assert_eq!(fs::read(temp.join("unknown.bin")).unwrap(), b"keep");

        let temp2 = writer
            .create_temp_stage(".glaze-missing-test2", &prog())
            .unwrap();
        let staged = temp2.join("file.jar");
        fs::write(&staged, b"good").unwrap();
        let mut handle = open_plain_file(&staged, "暂存文件").unwrap().0;
        fs::remove_file(&staged).unwrap();
        fs::write(&staged, b"good").unwrap();
        let err = writer
            .cleanup_temp_stage(&staged, Some(&mut handle), &prog())
            .unwrap_err();
        assert!(err.contains("保留"));
        assert_eq!(fs::read(&staged).unwrap(), b"good");
        drop(handle);
        drop(writer);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn local_package_lock_rejects_concurrent_writer() {
        let root = fixture("package-lock");
        let path = root.join("pack.mrpack");
        write(&path, b"original");
        let snapshot = read_package_snap(&path, &prog()).unwrap();
        let handle = lock_local_package(&path, &snapshot).unwrap();
        assert!(fs::write(&path, b"tampered").is_err());
        assert!(fs::remove_file(&path).is_err());
        drop(handle);
        fs::write(&path, b"changed").unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn nested_temp_guard_deletes_only_created_identity() {
        let root = fixture("nested-temp");
        fs::create_dir_all(root.join("versions")).unwrap();
        let root_canon = fs::canonicalize(&root).unwrap();
        let versions_canon = fs::canonicalize(root.join("versions")).unwrap();
        let (stage, stage_canon, stage_id) = create_staging_dir_with_prefix(
            &root,
            &root_canon,
            &versions_canon,
            UPGRADE_STAGE_PREFIX,
            &prog(),
        )
        .unwrap();
        let guard = StagingGuard::new(stage.clone(), stage_canon.clone(), stage_id);
        let mut scratch = StageNestedScratch::new(&guard, &stage, &stage_canon).unwrap();
        let mut src = &b"inner-mrpack-bytes"[..];
        let pkg = scratch.create_nested_package(&mut src, &prog()).unwrap();
        let temp_path = fs::read_dir(&stage)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".glaze-nested-"))
            })
            .unwrap();
        assert!(temp_path.is_file());
        #[cfg(windows)]
        assert!(fs::write(&temp_path, b"tampered").is_err(), "嵌套包打开时必须拒绝并发写入");
        drop(pkg);
        assert!(!temp_path.exists());

        let mut src2 = &b"second-bytes"[..];
        let pkg2 = scratch.create_nested_package(&mut src2, &prog()).unwrap();
        let temp_path2 = fs::read_dir(&stage)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".glaze-nested-"))
            })
            .unwrap();
        let modpack::NestedPackage { file, guard: temp_guard } = pkg2;
        drop(file);
        fs::remove_file(&temp_path2).unwrap();
        fs::write(&temp_path2, b"external").unwrap();
        drop(temp_guard);
        assert_eq!(fs::read(&temp_path2).unwrap(), b"external");
        drop(scratch);
        drop(guard);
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
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_junction_in_old_instance_is_rejected_without_staging_leak() {
        let root = fixture("junction");
        let _base = make_instance(&root, "BaseFabric", "1.20.1", Some(("fabric", "0.15.11")), b"base-jar");
        let old = make_instance(&root, "OldPack", "1.20.1", Some(("fabric", "0.15.11")), b"old-jar");
        let outside = root.join("outside");
        write(&outside.join("x.txt"), b"outside");
        fs::create_dir_all(old.join("config")).unwrap();
        make_junction(&old.join("config/link"), &outside);
        let pack_path = root.join("pack.mrpack");
        write(&pack_path, &mrpack_bytes("New", "2", "1.20.1", "0.15.11", vec![], &[]));
        let err = prepare_upgrade(&emitter(), &cfg(), &root, "OldPack", "JunctionTarget", &pack_path, &prog())
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::Failed(ref m) if m.contains("链接") || m.contains("联接")));
        assert!(hidden_upgrade_dirs(&root).is_empty());
        assert!(!root.join("versions/JunctionTarget").exists());
        let _ = fs::remove_dir(old.join("config/link"));
        let _ = fs::remove_dir_all(root);
    }
}
