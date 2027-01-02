use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use crate::report::Emitter;

use super::manifest;
use super::model::*;
use crate::net::{self, DlTask, Mirror, Progress};
use crate::paths;

mod delete;
pub(crate) use delete::{delete_version, delete_version_without_backup, plan_delete_version, DeletePlan};
pub(crate) mod cloning;
pub(crate) mod resource_target;
pub(crate) use cloning::upgrade;
pub(crate) mod safe_fs;
pub(crate) mod bisect;
pub(crate) mod saves;
pub(crate) mod playtime;
pub(crate) mod servers;
pub(crate) mod shortcut;

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";


/// 写实例备注，格式与 PCL 一致（CustomInfo + Info 同步）
pub fn set_note(id: &str, note: &str) -> Result<(), String> {
    validate_name(id)?;
    let dir = paths::versions_dir().join(id);
    if !dir.is_dir() {
        return Err(format!("找不到版本目录：{id}"));
    }
    let pcl = dir.join("PCL");
    match std::fs::symlink_metadata(&pcl) {
        Ok(meta) if resource_target::is_reparse(&meta) || !meta.is_dir() => {
            return Err("PCL 目录不是普通目录，已拒绝写入".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&pcl).map_err(|e| e.to_string())?;
        }
        Err(e) => return Err(e.to_string()),
    }
    update_note(&pcl.join("Setup.ini"), note)
}

fn update_note(ini: &Path, note: &str) -> Result<(), String> {
    if std::fs::symlink_metadata(ini)
        .is_ok_and(|m| resource_target::is_reparse(&m) || !m.is_file())
    {
        return Err("PCL 配置不是普通文件，已拒绝读写".into());
    }
    let text = match std::fs::read_to_string(ini) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("读取 PCL 配置失败，已保留原文件：{e}")),
    };
    let (bom, text) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text.as_str()),
    };
    // 备注只能占一行，避免换行/控制字符向 PCL 配置注入额外字段。
    let mut cleaned = String::with_capacity(note.len());
    let mut prev_space = false;
    for c in note.chars() {
        if c == '\r' || c == '\n' || c.is_control() {
            if !prev_space {
                cleaned.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = c == ' ';
            cleaned.push(c);
        }
    }
    let note = cleaned.trim();
    let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    let mut has_custom = false;
    for line in lines.iter_mut() {
        if line.starts_with("CustomInfo:") {
            *line = format!("CustomInfo:{note}");
            has_custom = true;
        }
    }
    if !has_custom {
        lines.push(format!("CustomInfo:{note}"));
    }
    let crlf = text.contains("\r\n");
    let eol = if crlf { "\r\n" } else { "\n" };
    let updated = format!("{bom}{}{eol}", lines.join(eol));
    safe_fs::write_atomic(ini, updated.as_bytes()).map_err(|e| format!("写入 PCL 配置失败：{e}"))
}

pub fn manifest_cache_path() -> PathBuf {
    paths::cache_dir().join("version_manifest_v2.json")
}

pub async fn fetch_manifest(mirror: &Mirror, force: bool) -> Result<VersionManifest, String> {
    let cache = manifest_cache_path();
    if !force {
        if let Ok(meta) = std::fs::metadata(&cache) {
            if let Ok(modified) = meta.modified() {
                if let Ok(age) = modified.elapsed() {
                    if age.as_secs() < 1800 {
                        if let Ok(text) = net::read_metadata_text(&cache) {
                            if let Ok(m) = serde_json::from_str::<VersionManifest>(&text) {
                                return Ok(m);
                            }
                        }
                    }
                }
            }
        }
    }
    let manifest: VersionManifest = net::get_json(mirror, MANIFEST_URL).await?;
    if let Ok(text) = serde_json::to_string(&manifest) {
        let _ = safe_fs::write_atomic(&cache, text.as_bytes());
    }
    Ok(manifest)
}

pub fn version_json_path(id: &str) -> PathBuf {
    paths::versions_dir().join(id).join(format!("{id}.json"))
}

pub fn read_local_version(id: &str) -> Result<VersionJson, String> {
    safe_fs::validate_segment(id)?;
    read_version_json(&version_json_path(id))
}

fn read_version_json(path: &Path) -> Result<VersionJson, String> {
    let text = net::read_metadata_text(path)
        .map_err(|e| format!("读取版本 JSON 失败 {}：{e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("解析版本 JSON 失败 {}：{e}", path.display()))
}

const MAX_VERSION_DEPTH: usize = 128;

#[derive(Default)]
struct VersionChain(std::collections::HashSet<String>);

impl VersionChain {
    fn enter(&mut self, id: &str) -> Result<(), String> {
        safe_fs::validate_segment(id)?;
        if !self.0.insert(id.to_owned()) {
            return Err(format!("版本继承存在循环：{id}"));
        }
        if self.0.len() > MAX_VERSION_DEPTH {
            return Err("版本继承层数过多".into());
        }
        Ok(())
    }
}

/// 沿 inheritsFrom 链向上合并
pub fn load_merged(id: &str) -> Result<VersionJson, String> {
    load_merged_with(id, read_local_version)
}

fn load_merged_with(id: &str, read: impl FnMut(&str) -> Result<VersionJson, String>) -> Result<VersionJson, String> {
    Ok(merge_chain(read_chain(id, read)?))
}

// 自定义实例的目录名可能与 JSON 内的 id 不同，查找本地 JAR 必须保留目录名。
type VersionLayers = Vec<(String, VersionJson)>;

fn read_chain(id: &str, mut read: impl FnMut(&str) -> Result<VersionJson, String>) -> Result<VersionLayers, String> {
    let mut visited = VersionChain::default();
    let mut chain = Vec::new();
    let mut current = id.to_string();
    loop {
        visited.enter(&current)?;
        let child = read(&current)?;
        let parent = child.inherits_from.clone().filter(|id| !id.is_empty());
        chain.push((current, child));
        match parent {
            Some(id) => current = id,
            None => break,
        }
    }
    Ok(chain)
}

fn merge_chain(mut chain: VersionLayers) -> VersionJson {
    let (_, mut merged) = chain.pop().expect("至少读取了一个版本");
    while let Some((_, child)) = chain.pop() {
        merged = VersionJson::merge(child, merged);
    }
    merged
}

fn local_chain(versions: &Path, id: &str) -> Result<VersionLayers, String> {
    read_chain(id, |name| {
        validate_name(name).map_err(|e| format!("版本 {name}：{e}"))?;
        read_version_json(&versions.join(name).join(format!("{name}.json")))
    })
}

fn resolve_client_jar(versions: &Path, chain: &[(String, VersionJson)]) -> Result<PathBuf, String> {
    for (name, version) in chain {
        let jar = versions.join(name).join(format!("{name}.jar"));
        let client = version.downloads.as_ref().and_then(|d| d.client.as_ref());
        match std::fs::metadata(&jar) {
            Ok(meta) => {
                let size = client.and_then(|c| c.size).filter(|&n| n > 0);
                if !meta.is_file() || meta.len() == 0 || size.is_some_and(|n| n != meta.len()) {
                    return Err(format!("客户端 JAR 无效或大小不符：{}", jar.display()));
                }
                return Ok(jar);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 本层声明了独立下载时，不能用父版本 JAR 掩盖文件缺失。
                if client.is_some_and(|c| !c.url.is_empty()) {
                    return Err(format!("缺少客户端 JAR：{}", jar.display()));
                }
            }
            Err(e) => return Err(format!("检查客户端 JAR 失败 {}：{e}", jar.display())),
        }
    }
    Err("继承链中找不到客户端 JAR，请修复游戏文件".into())
}

pub(super) fn client_jar(versions: &Path, id: &str) -> Result<PathBuf, String> {
    resolve_client_jar(versions, &local_chain(versions, id)?)
}

/// 已装版本在共享目录里缺多少文件（依赖库 / 客户端 jar / 资源索引与资源对象 / log4j 配置）。
///
/// 只看「在不在」，不校验哈希：调用方拿它判断要不要补一遍 `install`（`install` 会对
/// 已存在的文件做 sha1 比对并跳过，所以重跑是幂等的）。返回 0 表示齐全。
pub fn missing_files(id: &str) -> usize {
    missing_files_in(&paths::versions_dir(), id)
}

pub(super) fn missing_files_in(versions: &Path, id: &str) -> usize {
    let Ok(chain) = local_chain(versions, id) else {
        return 1;
    };
    let mut missing = usize::from(resolve_client_jar(versions, &chain).is_err());
    let merged = merge_chain(chain);
    let features: HashMap<String, bool> = HashMap::new();

    for lib in &merged.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        let Some(art) = lib.artifact() else { continue };
        let Ok(rel) = validate_library_rel_path(lib, &art) else {
            missing += 1;
            continue;
        };
        if !std::fs::metadata(paths::libraries_dir().join(&rel))
            .is_ok_and(|m| art.size.filter(|&n| n > 0).is_none_or(|n| m.len() == n))
        {
            missing += 1;
        }
    }

    if !merged.assets.is_empty() {
        if validate_asset_index_id(&merged.assets).is_err() {
            missing += 1;
        } else {
            let index = paths::assets_dir().join("indexes").join(format!("{}.json", merged.assets));
            match net::read_metadata_text(&index) {
                Ok(text) if merged.asset_index.as_ref().filter(|reference| reference.id == merged.assets)
                    .and_then(|reference| reference.size).filter(|&n| n > 0)
                    .is_none_or(|n| text.len() as u64 == n) => match serde_json::from_str::<AssetIndexFile>(&text) {
                    Ok(data) => {
                        for obj in data.objects.values() {
                            if validate_asset_hash(&obj.hash).is_err() {
                                missing += 1;
                                continue;
                            }
                            let Ok(prefix) = obj.prefix() else {
                                missing += 1;
                                continue;
                            };
                            let p = paths::assets_dir()
                                .join("objects")
                                .join(prefix)
                                .join(&obj.hash);
                            if !std::fs::metadata(&p).is_ok_and(|m| m.len() == obj.size) {
                                missing += 1;
                            }
                        }
                    }
                    Err(_) => missing += 1,
                },
                _ => missing += 1,
            }
        }
    }

    if let Some(client) = merged.logging.as_ref().and_then(|l| l.client.as_ref()) {
        if !client.file.url.is_empty() {
            match validate_log_config_path(client, id) {
                Ok(name) => {
                    if !std::fs::metadata(paths::assets_dir().join("log_configs").join(name))
                        .is_ok_and(|m| client.file.size.filter(|&n| n > 0).is_none_or(|n| m.len() == n))
                    {
                        missing += 1;
                    }
                }
                Err(_) => missing += 1,
            }
        }
    }

    missing
}

fn detect_loader(id: &str, json: &VersionJson) -> String {
    let lower = id.to_lowercase();
    if lower.contains("neoforge") {
        return "NeoForge".into();
    }
    if lower.contains("fabric") {
        return "Fabric".into();
    }
    if lower.contains("quilt") {
        return "Quilt".into();
    }
    if lower.contains("forge") {
        return "Forge".into();
    }
    if lower.contains("optifine") {
        return "OptiFine".into();
    }
    // 实例名可能是中文（PCL 整合包），靠 mainClass 判断加载器
    let mc = json.main_class.to_lowercase();
    if mc.contains("knot") || mc.contains("fabricmc") {
        return "Fabric".into();
    }
    if mc.contains("quiltmc") {
        return "Quilt".into();
    }
    if mc.contains("bootstraplauncher") || mc.contains("modlauncher") || mc.contains("launchwrapper") {
        return "Forge".into();
    }
    if json.inherits_from.is_some() {
        "Modded".into()
    } else {
        "原版".into()
    }
}

/// 校验依赖库相对路径（art.path 或 Maven 坐标推导路径），防止路径穿越写入 libraries 目录之外。
pub(super) fn validate_library_rel_path(lib: &Library, art: &Artifact) -> Result<String, String> {
    let raw = art.path.clone().unwrap_or_else(|| Library::maven_path(&lib.name));
    safe_fs::validate_relative(&raw)
        .map_err(|e| format!("依赖库路径无效（{}）：{e}", lib.name))
}

/// 校验 log4j 配置文件相对路径（logging.client.file.path），防止路径穿越。
pub(super) fn validate_log_config_path(client: &LoggingClient, fallback_id: &str) -> Result<String, String> {
    let raw = client
        .file
        .path
        .clone()
        .unwrap_or_else(|| format!("{fallback_id}.xml"));
    safe_fs::validate_relative(&raw).map_err(|e| format!("日志配置路径无效：{e}"))
}

/// 校验资源索引 ID（index.id / merged.assets），必须为单个安全路径片段。
pub(super) fn validate_asset_index_id(id: &str) -> Result<(), String> {
    safe_fs::validate_segment(id).map_err(|e| format!("资源索引 ID 无效（{id}）：{e}"))
}

/// 校验 natives 缓存文件名，必须为单个安全路径片段。
pub(super) fn validate_native_cache_name(lib_name: &str) -> Result<String, String> {
    let name = format!("{}.jar", lib_name.replace(':', "_"));
    safe_fs::validate_segment(&name)
        .map_err(|e| format!("natives 缓存文件名无效（{lib_name}）：{e}"))?;
    Ok(name)
}

/// 校验资源对象 SHA-1 哈希必须为 40 位十六进制字符串。
pub(super) fn validate_asset_hash(hash: &str) -> Result<(), String> {
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("资源对象哈希无效（必须为 40 位十六进制）：{hash}"));
    }
    Ok(())
}

fn natives_dir(id: &str) -> PathBuf {
    paths::versions_dir().join(id).join("natives")
}

fn extract_natives(jar: &Path, dest: &Path, excludes: &[String]) -> Result<(), String> {
    let file = std::fs::File::open(jar).map_err(|e| format!("打开 natives 失败：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("解析 natives 失败：{e}"))?;
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let dest_meta = std::fs::symlink_metadata(dest)
        .map_err(|e| format!("检查 natives 目录失败：{e}"))?;
    if resource_target::is_reparse(&dest_meta) || !dest_meta.is_dir() {
        return Err("natives 目录不是普通目录，已拒绝解压".into());
    }
    let mut remaining = 512 * 1024 * 1024;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("读取 natives 失败：{e}"))?;
        if entry.is_dir() {
            continue;
        }
        let raw = entry.name().to_string();
        if excludes.iter().any(|ex| raw.starts_with(ex.as_str())) {
            continue;
        }
        // 只取文件名，平铺到 natives 目录
        let Some(fname) = Path::new(&raw).file_name().and_then(|n| n.to_str()) else { continue };
        if safe_fs::validate_segment(fname).is_err() {
            continue;
        }
        let target = safe_fs::install_path(dest, fname)?;
        let size = entry.size();
        if size > remaining {
            return Err("natives 解压总量超过 512 MiB".into());
        }
        safe_fs::publish_file(&target, true, |out| copy_exact(&mut entry, out, size))
            .map_err(|e| format!("解压 natives 失败：{e}"))?;
        remaining -= size;
    }
    Ok(())
}

fn copy_exact(reader: impl std::io::Read, out: &mut std::fs::File, size: u64) -> std::io::Result<()> {
    if std::io::copy(&mut std::io::Read::take(reader, size.saturating_add(1)), out)? != size {
        return Err(std::io::Error::other("文件实际长度与声明不符"));
    }
    Ok(())
}

async fn ensure_asset_index(mirror: &Mirror, index: &AssetIndexRef, prog: &Progress) -> Result<AssetIndexFile, String> {
    use std::io::Read;
    validate_asset_index_id(&index.id)?;
    let path = safe_fs::install_path(&paths::assets_dir(), &format!("indexes/{}.json", index.id))?;
    let size = index.size.filter(|&n| n > 0);
    let sha1 = index.sha1.as_deref().filter(|h| !h.is_empty());
    if let Ok(file) = std::fs::File::open(&path) {
        let mut bytes = Vec::new();
        if file.take(net::MAX_METADATA_BYTES as u64 + 1).read_to_end(&mut bytes).is_ok()
            && net::check_metadata(&bytes, size, sha1).is_ok()
        {
            if let Ok(data) = serde_json::from_slice(&bytes) {
                return Ok(data);
            }
        }
    }
    // 解析和校验同一份字节，保存时不重新序列化。
    let (data, bytes) = net::get_checked_json(mirror, &index.url, size, sha1).await?;
    prog.ensure_not_cancelled()?;
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    safe_fs::write_atomic(&path, &bytes).map_err(|e| format!("提交资源索引失败：{e}"))?;
    Ok(data)
}

fn copy_legacy_assets(data: &AssetIndexFile, root: &Path, prog: &Progress) -> Result<(), String> {
    let assets = paths::assets_dir();
    for (name, obj) in &data.objects {
        prog.ensure_not_cancelled()?;
        validate_asset_hash(&obj.hash)?;
        let dst = safe_fs::install_path(root, name)?;
        if dst.try_exists().map_err(|e| e.to_string())? {
            continue;
        }
        let src = assets.join("objects").join(obj.prefix()?).join(&obj.hash);
        let file = std::fs::File::open(src).map_err(|e| format!("读取资源失败：{e}"))?;
        std::fs::create_dir_all(dst.parent().unwrap()).map_err(|e| e.to_string())?;
        safe_fs::publish_file(&dst, false, |out| copy_exact(file, out, obj.size))
            .map_err(|e| format!("复制资源失败：{e}"))?;
    }
    Ok(())
}

/// 只有独占创建成功的目录才能回滚。保留句柄，避免同名目录被替换后误删。
#[derive(Debug)]
pub(crate) struct CreatedDir {
    path: PathBuf,
    handle: std::fs::File,
}

impl CreatedDir {
    pub(crate) fn reserve(path: PathBuf) -> Result<Option<Self>, String> {
        match std::fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
            Err(e) => return Err(format!("创建版本目录失败 {}：{e}", path.display())),
        }
        let (handle, _, _) = cloning::open_plain_dir(&path, "新建版本目录")
            .map_err(|e| format!("无法确认新建目录身份：{e:?}"))?;
        Ok(Some(Self { path, handle }))
    }

    pub(crate) fn create(path: PathBuf) -> Result<Self, String> {
        Self::reserve(path)?.ok_or_else(|| "版本目录已存在，请换个名字".into())
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        let id = cloning::directory_id(&self.handle).map_err(|e| e.to_string())?;
        let (_, current, _) = cloning::open_plain_dir(&self.path, "安装目录")
            .map_err(|e| format!("无法确认安装目录身份：{e:?}"))?;
        if id != current {
            return Err(format!("安装目录已被替换：{}", self.path.display()));
        }
        Ok(())
    }

    pub(crate) fn relocate(&mut self, target: PathBuf) -> Result<(), String> {
        self.verify()?;
        if !safe_fs::same_path(&self.path, &target) {
            if target.try_exists().map_err(|e| e.to_string())? {
                return Err("目标版本目录已存在".into());
            }
            std::fs::rename(&self.path, &target).map_err(|e| format!("搬目录失败：{e}"))?;
            self.path = target;
        }
        self.verify()
    }

    pub(crate) fn retire(&self) -> Result<(), String> {
        self.verify()?;
        let path = &self.path;
        #[cfg(windows)]
        let id = cloning::directory_id(&self.handle).map_err(|e| e.to_string())?;
        if std::fs::read_dir(path).map_err(|e| e.to_string())?.next().is_none() {
            #[cfg(windows)]
            return cloning::delete_dir_checked(path, id);
            #[cfg(not(windows))]
            return std::fs::remove_dir(path).map_err(|e| e.to_string());
        }

        // 目录内可能已有其他程序写入的文件。以创建时的游戏根为准，整目录保留。
        let root = path.parent().and_then(Path::parent).ok_or("无法定位游戏根目录")?;
        let recovery = root.join("Glaze-Recovery");
        match std::fs::create_dir(&recovery) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("创建恢复目录失败：{e}")),
        }
        let (_pin, _, _) = cloning::open_plain_dir_locked(&recovery, "恢复目录")
            .map_err(|e| format!("无法确认恢复目录：{e:?}"))?;
        let target = std::path::absolute(recovery.join(uuid::Uuid::new_v4().to_string()))
            .map_err(|e| e.to_string())?;
        #[cfg(windows)]
        safe_fs::rename_handle_noreplace(&cloning::open_dir_for_removal(path, id)?, &target)
            .map_err(|e| format!("隔离安装目录失败：{e}"))?;
        #[cfg(not(windows))]
        {
            self.verify()?;
            std::fs::rename(path, &target).map_err(|e| format!("隔离安装目录失败：{e}"))?;
        }
        crate::log_warn!("已保留非空安装目录 {}，恢复路径：{}", path.display(), target.display());
        Ok(())
    }

    pub(crate) fn rollback(self) {
        if let Err(e) = self.retire() {
            crate::log_warn!("跳过安装回滚 {}：{e}", self.path.display());
        }
    }
}

/// 安装（或补全）一个版本；target 为本地目录名，可与官方版本号不同
pub async fn install(
    app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    id: &str,
    target: &str,
    prog: &Progress,
) -> Result<(), String> {
    let name = if target.trim().is_empty() { id } else { target.trim() };
    validate_name(name).map_err(|e| format!("版本 {name}：{e}"))?;
    prog.ensure_not_cancelled()?;
    let versions = paths::versions_dir();
    std::fs::create_dir_all(&versions).map_err(|e| e.to_string())?;
    let created = CreatedDir::reserve(safe_fs::install_dir(&versions, name)?)?;
    prog.enable_verify_cache();
    let result = install_inner(app, settings, id, target, prog, false, true).await;
    if result.as_ref().is_err_and(|e| e.contains("取消")) {
        if let Some(dir) = created {
            dir.rollback();
        }
    }
    result
}

/// 借用用户已有的原版时只补文件，不能把原本没有清单的目录变成托管实例。
pub(crate) async fn install_base(
    app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    mc: &str,
    prog: &Progress,
    owned: bool,
) -> Result<(), String> {
    prog.enable_verify_cache();
    install_inner(app, settings, mc, mc, prog, false, owned).await
}

pub async fn repair(
    app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    id: &str,
    prog: &Progress,
) -> Result<(), String> {
    prog.disable_verify_cache();
    install_inner(app, settings, id, id, prog, true, true).await
}

async fn install_inner(
    app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    id: &str,
    target: &str,
    prog: &Progress,
    deep: bool,
    allow_new_manifest: bool,
) -> Result<(), String> {
    // 整段安装常驻上报：中途有不开下载的阶段（Java、安装器），没有它界面就收不到进度
    let _keep = prog.keep_reporting(app.cloned(), "install-progress");
    prog.ensure_not_cancelled()?;
    let target = if target.trim().is_empty() { id } else { target.trim() };
    validate_name(target).map_err(|e| format!("版本 {target}：{e}"))?;
    let mirror = Mirror::from_settings(settings);
    let mut visited = VersionChain::default();
    let mut chain = Vec::new();
    let (mut source, mut name) = (id.to_owned(), target.to_owned());
    loop {
        prog.ensure_not_cancelled()?;
        validate_name(&name).map_err(|e| format!("版本 {name}：{e}"))?;
        visited.enter(&name)?;
        crate::log_info!("安装版本：{source} -> {name}");
        // 1. 版本 JSON（自定义命名时文件名跟目录一致，内容保留原 id）
        let path = safe_fs::install_path(&paths::versions_dir(), &format!("{name}/{name}.json"))?;
        let version = if path.try_exists().map_err(|e| format!("检查版本 JSON 失败：{e}"))? {
            read_version_json(&path)?
        } else {
            prog.set_label("获取版本信息");
            let manifest = fetch_manifest(&mirror, false).await?;
            let summary = manifest.versions.iter().find(|v| v.id == source)
                .ok_or_else(|| format!("版本列表中找不到 {source}"))?;
            let (json, _) = net::get_checked_json::<VersionJson>(
                &mirror, &summary.url, None, summary.sha1.as_deref(),
            ).await?;
            if json.id != source {
                return Err("下载的版本 ID 与清单不一致".into());
            }
            prog.ensure_not_cancelled()?;
            validate_install_json(&json, false).map_err(|e| format!("版本 {source}：{e}"))?;
            std::fs::create_dir_all(paths::versions_dir().join(&name)).map_err(|e| e.to_string())?;
            write_version_json(&path, &json)?;
            json
        };
        validate_local_install(&version, &name)?;
        let parent = version.inherits_from.filter(|p| !p.is_empty());
        chain.push((source, name));
        let Some(parent) = parent else { break };
        source = parent.clone();
        name = parent;
    }
    // 继承版本先装父版本
    for (source, name) in chain.into_iter().rev() {
        prog.ensure_not_cancelled()?;
        install_one(app, settings, &source, &name, prog, deep, allow_new_manifest).await?;
    }
    Ok(())
}

fn validate_install_json(json: &VersionJson, local_jar: bool) -> Result<(), String> {
    if json.id.trim().is_empty() {
        return Err("版本 JSON 缺少有效的 id".into());
    }
    if let Some(parent) = json.inherits_from.as_deref().filter(|s| !s.is_empty()) {
        return safe_fs::validate_segment(parent).map_err(|e| format!("父版本名无效：{e}"));
    }
    let client = json.downloads.as_ref().and_then(|d| d.client.as_ref());
    if !local_jar && client.is_none_or(|c| c.url.trim().is_empty()) {
        return Err("缺少本地客户端 JAR 和客户端下载地址".into());
    }
    Ok(())
}

pub(super) fn validate_local_install(json: &VersionJson, name: &str) -> Result<(), String> {
    let jar = paths::versions_dir().join(name).join(format!("{name}.jar"));
    validate_install_json(json, jar.metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
        .map_err(|e| format!("版本 {name}：{e}"))
}

fn write_version_json(path: &Path, json: &VersionJson) -> Result<(), String> {
    use std::io::Write;
    let data = serde_json::to_vec_pretty(json).map_err(|e| e.to_string())?;
    safe_fs::publish_file(path, false, |file| file.write_all(&data))
        .map_err(|e| format!("写入版本 JSON 失败：{e}"))
}

async fn install_one(
    app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    id: &str,
    target: &str,
    prog: &Progress,
    deep: bool,
    allow_new_manifest: bool,
) -> Result<(), String> {
    let mirror = Mirror::from_settings(settings);
    let vdir = paths::versions_dir().join(target);
    let vjson = read_local_version(target)?;
    validate_local_install(&vjson, target)?;
    let merged = load_merged(target)?;
    let features: HashMap<String, bool> = HashMap::new();

    let mut tasks: Vec<DlTask> = Vec::new();
    let mut native_jobs: Vec<(PathBuf, PathBuf, Vec<String>)> = Vec::new();
    // 安装清单里的文件条目（libraries + 客户端 jar）
    let mut manifest_files: Vec<manifest::ManifestFile> = Vec::new();

    // 2. 客户端 jar（继承版本复用父版本 jar，不重复下载）
    prog.set_label("准备游戏本体");
    {
        let downloads = if vjson.inherits_from.as_deref().unwrap_or("").is_empty() {
            &merged.downloads
        } else {
            &vjson.downloads
        };
        if let Some(dl) = downloads {
            if let Some(client) = &dl.client {
                if !client.url.is_empty() {
                    let jar_abs = safe_fs::install_path(&vdir, &format!("{target}.jar"))?;
                    manifest_files.push(manifest::ManifestFile {
                        path: manifest::rel_path(&jar_abs),
                        sha1: client.sha1.clone().unwrap_or_default(),
                        size: client.size.unwrap_or(0),
                    });
                    tasks.push(DlTask::new(
                        &mirror,
                        &client.url,
                        jar_abs,
                        client.sha1.clone(),
                        client.size.unwrap_or(0),
                    ));
                }
            }
        }
    }

    // 3. 依赖库
    prog.set_label("准备依赖库");
    let mut seen: HashMap<String, ()> = HashMap::new();
    for lib in &merged.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        if let Some(art) = lib.artifact() {
            let rel = validate_library_rel_path(lib, &art)?;
            if seen.contains_key(&rel) {
                continue;
            }
            seen.insert(rel.clone(), ());
            let lib_abs = safe_fs::install_path(&paths::libraries_dir(), &rel)?;
            manifest_files.push(manifest::ManifestFile {
                path: manifest::rel_path(&lib_abs),
                sha1: art.sha1.clone().unwrap_or_default(),
                size: art.size.unwrap_or(0),
            });
            tasks.push(DlTask::new(
                &mirror,
                &art.url,
                lib_abs,
                art.sha1.clone(),
                art.size.unwrap_or(0),
            ));
        }
        // 旧版 natives
        if lib.native_classifier().is_some() {
            if let Some(nat) = lib.native_artifact() {
                let cache_name = validate_native_cache_name(&lib.name)?;
                let jar_target = safe_fs::install_path(&paths::cache_dir(), &format!("natives/{cache_name}"))?;
                let excludes = lib.extract.clone().map(|e| e.exclude).unwrap_or_else(|| vec!["META-INF/".into()]);
                native_jobs.push((jar_target.clone(), natives_dir(target), excludes));
                tasks.push(DlTask::new(&mirror, &nat.url, jar_target, nat.sha1.clone(), nat.size.unwrap_or(0)));
            }
        }
    }

    // 4. 资源索引与资源文件
    prog.set_label("准备资源文件");
    let mut asset_index: Option<AssetIndexFile> = None;
    let mut asset_count = 0usize;
    if let Some(index) = &merged.asset_index {
        let data = ensure_asset_index(&mirror, index, prog).await?;
        let mut objs: Vec<(&String, &AssetObject)> = data.objects.iter().collect();
        objs.sort_by(|a, b| a.1.hash.cmp(&b.1.hash));
        objs.dedup_by(|a, b| a.1.hash == b.1.hash);
        let assets = paths::assets_dir();
        for (_, obj) in objs {
            prog.ensure_not_cancelled()?;
            validate_asset_hash(&obj.hash)?;
            let sub = obj.prefix()?;
            let path = safe_fs::install_path(&assets, &format!("objects/{sub}/{}", obj.hash))?;
            if !deep && std::fs::metadata(&path).is_ok_and(|m| m.len() == obj.size) {
                continue;
            }
            let url = format!("https://resources.download.minecraft.net/{sub}/{}", obj.hash);
            tasks.push(DlTask::new(&mirror, &url, path, Some(obj.hash.clone()), obj.size));
        }
        asset_count = data.objects.len();
        asset_index = Some(data);
    }

    // 5. log4j 配置
    if let Some(logging) = &merged.logging {
        if let Some(client) = &logging.client {
            if !client.file.url.is_empty() {
                let name = validate_log_config_path(client, id)?;
                tasks.push(DlTask::new(
                    &mirror,
                    &client.file.url,
                    safe_fs::install_path(&paths::assets_dir(), &format!("log_configs/{name}"))?,
                    client.file.sha1.clone(),
                    client.file.size.unwrap_or(0),
                ));
            }
        }
    }

    // 6. 下载
    prog.set_label("下载游戏文件");
    let tasks_len = tasks.len();
    crate::log_info!("版本 {target} 需要 {tasks_len} 个文件");
    net::download_all(app.cloned(), tasks, prog, settings.download_threads as usize).await?;
    // 下载是最后一个能感知取消的地方，后面解压/写清单都是本地活，取消就别往下走了
    prog.ensure_not_cancelled()?;

    // 7. 解压 natives
    if !native_jobs.is_empty() {
        prog.set_label("解压本地库");
        for (jar, dest, excludes) in native_jobs {
            prog.ensure_not_cancelled()?;
            extract_natives(&jar, &dest, &excludes)?;
        }
    }

    // 8. 旧版虚拟资源目录
    if let Some(data) = asset_index {
        if data.r#virtual.unwrap_or(false) {
            prog.set_label("生成虚拟资源目录");
            validate_asset_index_id(&merged.assets)?;
            let virt = safe_fs::install_dir(&paths::assets_dir(), &format!("virtual/{}", merged.assets))?;
            copy_legacy_assets(&data, &virt, prog)?;
        }
        if data.map_to_resources.unwrap_or(false) {
            copy_legacy_assets(&data, &paths::game_dir().join("resources"), prog)?;
        }
    }
    prog.ensure_not_cancelled()?;

    let prev = manifest::load_checked(target)?;
    if !allow_new_manifest && prev.is_none() {
        return Ok(());
    }
    let source = prev
        .as_ref()
        .map(|m| m.source.clone())
        .unwrap_or_else(|| if vjson.inherits_from.is_some() { "loader".into() } else { "vanilla".into() });
    // 整合包实例被"重补全"时，别把包名/包版本丢了
    let (pack_name, pack_version) = prev
        .as_ref()
        .map(|m| (m.pack_name.clone(), m.pack_version.clone()))
        .unwrap_or_default();
    let base_id = if vjson.id.trim().is_empty() { id.to_string() } else { vjson.id.clone() };
    let mc_version = manifest_mc_version(&merged.client_version, &source, &base_id, prev.as_ref());
    let manifest = manifest::InstallManifest {
        schema: 1,
        source,
        loader: prev.and_then(|m| m.loader),
        base_id,
        mc_version,
        installed_at: manifest::now_iso(),
        asset_index: merged.assets.clone(),
        asset_count,
        pack_name,
        pack_version,
        files: manifest_files,
    };
    manifest::write(target, &manifest)
        .map_err(|e| format!("写入版本 {target} 的安装清单失败：{e}"))?;
    crate::log_info!("版本 {target} 安装完成");
    Ok(())
}

fn manifest_mc_version(client_version: &str, source: &str, base_id: &str, previous: Option<&manifest::InstallManifest>) -> String {
    let previous_version = previous.map(|m| m.mc_version.trim()).unwrap_or("");
    [client_version.trim(), previous_version, if source == "vanilla" { base_id.trim() } else { "" }]
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or("")
        .to_string()
}

/// 已知的愚人节版本（清单里的 releaseTime 也都在 4 月 1 日，这里是兜底）
/// 注意：UI 侧的版本分类走 `main.rs::version_kind`（按版本号精确判定，不按发布日期），
/// 这一组保留给「有一天需要按清单时间兜底」的场景，配套测试仍在跑。
#[allow(dead_code)]
const APRIL_FOOLS: [&str; 9] = [
    "2.0",
    "15w14a",
    "1.rv-pre1",
    "3d shareware v1.34",
    "20w14infinite",
    "22w13oneblockatatime",
    "23w13a_or_b",
    "24w14potato",
    "25w14craftmine",
];

/// 发布时间是否落在 4 月 1 日；兼容 ISO（2025-04-01T15:50:09+00:00）与 MM/DD/YYYY
#[allow(dead_code)]
fn is_april_first(release_time: &str) -> bool {
    let rt = release_time.trim();
    if rt.starts_with("04/01/") {
        return true;
    }
    // ISO：前 10 位是 YYYY-MM-DD
    rt.len() >= 10 && rt.get(4..10) == Some("-04-01")
}

/// 版本分类：正式版 / 预览版（快照）/ 愚人节版 / 远古版本
#[allow(dead_code)]
pub fn category(id: &str, kind: &str, release_time: &str) -> &'static str {
    if kind == "release" {
        "release"
    } else if is_april_first(release_time) || APRIL_FOOLS.contains(&id.to_lowercase().as_str()) {
        // Mojang 清单里的愚人节版本都是 4 月 1 日发布、类型为 snapshot
        "april_fools"
    } else if kind == "snapshot" {
        "snapshot"
    } else {
        "old"
    }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("版本名不能为空".into());
    }
    if name.trim() != name {
        return Err("版本名不能以空白开头或结尾".into());
    }
    if name.chars().count() > 64 {
        return Err("版本名最长 64 个字符".into());
    }
    if name.chars().any(|c| "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20) {
        return Err("版本名不能包含 \\ / : * ? \" < > | 等字符".into());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("版本名不能以点或空格结尾".into());
    }
    if name.starts_with('.') {
        return Err("版本名不能以点开头".into());
    }
    safe_fs::validate_segment(name).map_err(|e| format!("版本名无效：{e}"))?;
    Ok(())
}

// 旧实例通过目录名解析 inheritsFrom，即使没有 Glaze 安装清单也要检查。
pub(super) fn check_version_dependents(versions: &Path, id: &str, allow_missing: bool) -> Result<(), String> {
    let scan_error = |e| format!("无法检查版本依赖 {}：{e}", versions.display());
    for entry in std::fs::read_dir(versions).map_err(scan_error)? {
        let entry = entry.map_err(scan_error)?;
        let dir = entry.path();
        let meta = std::fs::symlink_metadata(&dir)
            .map_err(|e| format!("无法检查版本目录 {}：{e}", dir.display()))?;
        if resource_target::is_reparse(&meta) {
            return Err(format!("无法确认链接的版本依赖：{}", dir.display()));
        }
        if !meta.is_dir() {
            continue;
        }
        let name = entry.file_name().into_string().map_err(|_| format!("无法识别版本名：{}", dir.display()))?;
        if safe_fs::same_path(Path::new(&name), Path::new(id)) {
            continue;
        }
        let path = dir.join(format!("{name}.json"));
        match std::fs::symlink_metadata(&path) {
            Err(e) if allow_missing && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("无法检查版本依赖 {}：{e}", path.display())),
            Ok(m) if !m.is_file() || resource_target::is_reparse(&m) => {
                return Err(format!("版本 JSON 不是普通文件：{}", path.display()));
            }
            Ok(_) => {}
        }
        let version = read_version_json(&path)?;
        if version.inherits_from.as_deref().is_some_and(|parent| {
            safe_fs::same_path(Path::new(parent.trim()), Path::new(id))
        }) {
            return Err(format!("实例「{name}」仍依赖「{id}」，请先解除继承关系"));
        }
        if version.id.trim().is_empty() {
            return Err(format!("版本 JSON 缺少 id，无法确认依赖：{}", path.display()));
        }
    }
    Ok(())
}

/// 重命名已安装版本（改目录名与同名 json / jar）
pub fn rename_version(old: &str, new: &str) -> Result<(), String> {
    validate_name(old)?;
    let new = new.trim();
    if old == new {
        return Ok(());
    }
    validate_name(new)?;
    rename_version_in(&paths::versions_dir(), old, new, |from, to| std::fs::rename(from, to))
}

fn rename_version_in(
    versions: &Path,
    old: &str,
    new: &str,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let src = versions.join(old);
    let dst = versions.join(new);
    if !src.join(format!("{old}.json")).is_file() {
        return Err(format!("找不到版本 {old}"));
    }
    if dst.exists() {
        return Err(format!("已经有一个叫 {new} 的版本了"));
    }
    let mut files = Vec::new();
    for ext in ["json", "jar"] {
        let from = src.join(format!("{old}.{ext}"));
        let to = src.join(format!("{new}.{ext}"));
        if from.exists() {
            if to.exists() {
                return Err(format!("目标文件已存在：{}", to.display()));
            }
            files.push((from, to));
        }
    }
    // 先处理原目录内的文件，目录最后改名；任何一步失败时恢复已改名的文件。
    check_version_dependents(versions, old, true)?;
    let mut completed = 0;
    let result = (|| -> std::io::Result<()> {
        for (from, to) in &files {
            rename(from, to)?;
            completed += 1;
        }
        rename(&src, &dst)
    })();
    if let Err(e) = result {
        let mut rollback_errors = Vec::new();
        for (from, to) in files[..completed].iter().rev() {
            if let Err(error) = rename(to, from) {
                rollback_errors.push(format!("{}：{error}", from.display()));
            }
        }
        return if rollback_errors.is_empty() {
            Err(format!("重命名失败，已恢复原版本：{e}"))
        } else {
            Err(format!("重命名失败：{e}，恢复失败：{}", rollback_errors.join("；")))
        };
    }
    Ok(())
}

#[derive(Serialize, Clone)]
pub struct VersionDetail {
    pub id: String,
    /// 版本 JSON 里的原始版本号
    pub base_id: String,
    pub kind: String,
    pub main_class: String,
    pub java_major: u32,
    pub java_component: String,
    pub loader: String,
    pub inherits_from: String,
    pub libraries: usize,
    pub has_jar: bool,
    pub path: String,
    pub release_time: String,
    /// 安装清单信息（旧实例没有清单）
    pub source: String,
    pub installed_at: String,
    pub asset_count: usize,
    pub manifest_files: usize,
}

pub fn detail(id: &str) -> Result<VersionDetail, String> {
    let raw = read_local_version(id)?;
    let merged = load_merged(id).unwrap_or_else(|_| raw.clone());
    let man = manifest::load(id);
    Ok(VersionDetail {
        id: id.to_string(),
        base_id: if raw.id.trim().is_empty() { id.to_string() } else { raw.id.clone() },
        kind: raw.kind.clone(),
        main_class: merged.main_class.clone(),
        java_major: merged.required_java(),
        java_component: merged.java_version.as_ref().map(|j| j.component.clone()).unwrap_or_default(),
        loader: detect_loader(id, &raw),
        inherits_from: raw.inherits_from.clone().unwrap_or_default(),
        libraries: merged.libraries.len(),
        has_jar: version_json_path(id).with_file_name(format!("{id}.jar")).exists(),
        path: paths::versions_dir().join(id).to_string_lossy().to_string(),
        release_time: raw.release_time.clone(),
        source: man.as_ref().map(|m| m.source.clone()).unwrap_or_default(),
        installed_at: man.as_ref().map(|m| m.installed_at.clone()).unwrap_or_default(),
        asset_count: man.as_ref().map(|m| m.asset_count).unwrap_or(0),
        manifest_files: man.as_ref().map(|m| m.files.len()).unwrap_or(0),
    })
}
#[cfg(test)]
mod tests {
    #[test]
    fn vanilla_manifest_records_base_version_without_client_version() {
        assert_eq!(super::manifest_mc_version("", "vanilla", "1.21.1", None), "1.21.1");
        let prior = super::manifest::InstallManifest { mc_version: "1.20.1".into(), ..Default::default() };
        assert_eq!(super::manifest_mc_version("", "modpack", "renamed", Some(&prior)), "1.20.1");
        assert_eq!(super::manifest_mc_version("1.21.1", "loader", "fabric-loader", None), "1.21.1");
        assert_eq!(super::manifest_mc_version("", "loader", "fabric-loader", None), "");
    }

    #[test]
    fn install_path_and_copy_boundaries_preserve_original() {
        use super::{copy_exact, safe_fs};
        let dir = crate::util::temp_test_dir("install-path");
        assert!(safe_fs::install_dir(&dir, "Glaze").is_ok());
        assert!(safe_fs::validate_relative("Glaze").is_err());
        let dst = safe_fs::install_path(&dir, "sounds/example.ogg").unwrap();
        assert_eq!(dst, dir.join("sounds").join("example.ogg"));
        for name in ["", "sounds/", "sounds//example.ogg", "sounds/.", "sounds/file."] {
            assert!(safe_fs::install_path(&dir, name).is_err());
        }
        std::fs::create_dir(dst.parent().unwrap()).unwrap();
        std::fs::write(&dst, b"old").unwrap();
        for size in [2, 4] {
            assert!(safe_fs::publish_file(&dst, true, |out| copy_exact(&b"new"[..], out, size)).is_err());
            assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        }
        assert_eq!(std::fs::read_dir(dst.parent().unwrap()).unwrap().count(), 1);
        safe_fs::publish_file(&dst, true, |out| copy_exact(&b"new"[..], out, 3)).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        let src = dir.join("source");
        std::fs::write(&src, b"copy").unwrap();
        assert!(safe_fs::copy_atomic(&src, &dst, false).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        safe_fs::copy_atomic(&src, &dst, true).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"copy");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn note_preserves_unreadable_config_and_existing_fields() {
        let dir = crate::util::temp_test_dir("pcl-note");
        let ini = dir.join("Setup.ini");
        super::update_note(&ini, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&ini).unwrap(), "CustomInfo:first\n");
        std::fs::write(&ini, [0xff, 0xfe, 0x41, 0]).unwrap();
        assert!(super::update_note(&ini, "replace").is_err());
        assert_eq!(std::fs::read(&ini).unwrap(), [0xff, 0xfe, 0x41, 0]);
        std::fs::write(&ini, "\u{feff}CustomInfo:old\r\nOther:keep\r\n").unwrap();
        super::update_note(&ini, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&ini).unwrap(), "\u{feff}CustomInfo:new\r\nOther:keep\r\n");
        super::update_note(&ini, "line1\nOther:injected\r\nline2").unwrap();
        let content = std::fs::read_to_string(&ini).unwrap();
        assert!(content.contains("CustomInfo:line1 Other:injected line2"), "{content}");
        assert_eq!(content.matches("Other:keep").count(), 1, "{content}");
        assert_eq!(content.matches("Other:injected").count(), 1, "{content}");
        assert!(content.lines().all(|l| !l.starts_with("Other:injected")), "{content}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn version_name_validation_rejects_reserved_and_whitespace_edges() {
        for ok in ["1.20.4", "实例 A", "3d shareware v1.34", "25w14craftmine"] {
            assert!(super::validate_name(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            "   ",
            " leading",
            "trailing ",
            "CON",
            "nul.txt",
            "COM1",
            "a\x7f",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
        ] {
            assert!(super::validate_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn install_json_requires_id_and_client_or_parent() {
        let check = |text: &str, local| {
            super::validate_install_json(&serde_json::from_str(text).unwrap(), local)
        };
        assert!(check("{}", true).is_err());
        assert!(check(r#"{"id":"  "}"#, true).is_err());
        assert!(check(r#"{"id":"base"}"#, false).is_err());
        assert!(check(r#"{"id":"base"}"#, true).is_ok());
        assert!(check(r#"{"id":"mod","inheritsFrom":"base"}"#, false).is_ok());
        assert!(check(r#"{"id":"mod","inheritsFrom":".."}"#, true).is_err());
        assert!(check(r#"{"id":"base","downloads":{"client":{"url":"https://example.org/client.jar"}}}"#, false).is_ok());
    }

    #[test]
    fn rename_protects_legacy_children_and_unreadable_versions() {
        let dir = crate::util::temp_test_dir("rename-parent");
        let parent = dir.join("base");
        let child = dir.join("child");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&child).unwrap();
        std::fs::create_dir(dir.join("unrelated")).unwrap();
        std::fs::write(parent.join("base.json"), br#"{"id":"base"}"#).unwrap();
        let json = child.join("child.json");
        let rename = || super::rename_version_in(&dir, "base", "new", |a, b| std::fs::rename(a, b));
        let reference = if cfg!(windows) { "BASE" } else { "base" };
        std::fs::write(&json, format!(r#"{{"id":"legacy","inheritsFrom":"{reference}"}}"#)).unwrap();
        assert!(rename().unwrap_err().contains("child"));
        std::fs::write(&json, b"broken").unwrap();
        assert!(rename().unwrap_err().contains("child"));
        assert!(parent.join("base.json").is_file());
        std::fs::write(&json, br#"{"id":"legacy","inheritsFrom":"other"}"#).unwrap();
        rename().unwrap();
        assert!(dir.join("new/new.json").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn version_rename_rolls_back_after_partial_failure() {
        let dir = std::env::temp_dir().join(format!("glaze-rename-{}", uuid::Uuid::new_v4()));
        let old = dir.join("old");
        let new = dir.join("new");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("old.json"), b"json").unwrap();
        std::fs::write(old.join("old.jar"), b"jar").unwrap();
        let result = super::rename_version_in(&dir, "old", "new", |from, to| {
            if from.ends_with("old.jar") {
                return Err(std::io::Error::other("simulated failure"));
            }
            std::fs::rename(from, to)
        });
        assert!(result.unwrap_err().contains("已恢复"));
        assert_eq!(std::fs::read(old.join("old.json")).unwrap(), b"json");
        assert_eq!(std::fs::read(old.join("old.jar")).unwrap(), b"jar");
        assert!(!new.exists());
        super::rename_version_in(&dir, "old", "new", |from, to| std::fs::rename(from, to)).unwrap();
        assert!(!old.exists());
        assert_eq!(std::fs::read(new.join("new.json")).unwrap(), b"json");
        assert_eq!(std::fs::read(new.join("new.jar")).unwrap(), b"jar");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn version_json_rejects_corruption_and_never_overwrites_existing_files() {
        let path = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
        assert!(super::read_version_json(&path).is_err());
        super::write_version_json(&path, &Default::default()).unwrap();
        super::read_version_json(&path).unwrap();
        std::fs::write(&path, b"{").unwrap();
        assert!(super::read_version_json(&path).unwrap_err().contains("解析"));
        assert!(super::write_version_json(&path, &Default::default()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn client_jar_and_preflight_agree_at_inheritance_boundaries() {
        let root = crate::util::temp_test_dir("client-depth");
        for i in 1..=129 {
            let dir = root.join(i.to_string());
            std::fs::create_dir(&dir).unwrap();
            let json = VersionJson {
                id: format!("original-{i}"),
                inherits_from: (i > 1).then(|| (i - 1).to_string()),
                ..Default::default()
            };
            write_version_json(&dir.join(format!("{i}.json")), &json).unwrap();
        }
        let jar = root.join("1/1.jar");
        std::fs::write(&jar, b"client").unwrap();
        for id in ["8", "9", "128"] {
            assert_eq!(missing_files_in(&root, id), 0);
            assert_eq!(client_jar(&root, id).unwrap(), jar);
        }
        assert_eq!(missing_files_in(&root, "129"), 1);
        assert!(client_jar(&root, "129").unwrap_err().contains("层数"));
        std::fs::write(root.join("1/1.json"), br#"{"id":"one","inheritsFrom":"2"}"#).unwrap();
        assert_eq!(missing_files_in(&root, "2"), 1);
        assert!(client_jar(&root, "2").unwrap_err().contains("循环"));
        std::fs::remove_file(root.join("1/1.json")).unwrap();
        assert_eq!(missing_files_in(&root, "2"), 1);
        assert!(client_jar(&root, "2").unwrap_err().contains("1.json"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn client_jar_never_hides_a_broken_child_behind_its_parent() {
        let root = crate::util::temp_test_dir("client-child");
        let child = root.join("child");
        let base = root.join("base");
        std::fs::create_dir(&child).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("base.json"), br#"{"id":"base"}"#).unwrap();
        std::fs::write(base.join("base.jar"), b"parent").unwrap();
        std::fs::write(child.join("child.json"),
            br#"{"id":"renamed","inheritsFrom":"base","downloads":{"client":{"url":"https://example.invalid/client","size":3}}}"#).unwrap();
        let jar = child.join("child.jar");
        let check_invalid = || {
            assert_eq!(missing_files_in(&root, "child"), 1);
            assert!(client_jar(&root, "child").unwrap_err().contains("child.jar"));
        };
        check_invalid();
        std::fs::create_dir(&jar).unwrap();
        check_invalid();
        std::fs::remove_dir(&jar).unwrap();
        std::fs::write(&jar, b"").unwrap();
        check_invalid();
        std::fs::write(&jar, b"truncated").unwrap();
        check_invalid();
        std::fs::write(&jar, b"jar").unwrap();
        assert_eq!(missing_files_in(&root, "child"), 0);
        assert_eq!(client_jar(&root, "child").unwrap(), jar);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn version_inheritance_rejects_cycles_and_excessive_depth() {
        let mut chain = super::VersionChain::default();
        chain.enter("self").unwrap();
        assert!(chain.enter("self").unwrap_err().contains("循环"));
        let cycle = super::load_merged_with("a", |id| Ok(super::VersionJson {
            inherits_from: Some(if id == "a" { "b" } else { "a" }.into()),
            ..Default::default()
        }));
        assert!(cycle.err().unwrap().contains("循环"));
        let deep = super::load_merged_with("0", |id| Ok(super::VersionJson {
            inherits_from: Some((id.parse::<usize>().unwrap() + 1).to_string()),
            ..Default::default()
        }));
        assert!(deep.err().unwrap().contains("层数"));
        let valid = super::load_merged_with("child", |id| Ok(super::VersionJson {
            id: id.into(),
            inherits_from: (id == "child").then(|| "parent".into()),
            ..Default::default()
        }));
        assert_eq!(valid.unwrap().id, "child");
    }

    use super::*;

    #[test]
    fn iso_release_time_april_fools() {
        assert_eq!(category("25w14craftmine", "snapshot", "2025-04-01T15:50:09+00:00"), "april_fools");
        assert_eq!(category("24w14potato", "snapshot", "2024-04-01T19:07:19+00:00"), "april_fools");
        assert_eq!(category("1.RV-Pre1", "snapshot", "2016-04-01T00:18:53+00:00"), "april_fools");
        assert_eq!(category("15w14a", "snapshot", "2015-04-01T15:08:00+00:00"), "april_fools");
    }

    #[test]
    fn slash_release_time_april_fools() {
        assert_eq!(category("x", "snapshot", "04/01/2025 23:50:09"), "april_fools");
    }

    #[test]
    fn id_fallback_hits_even_without_date() {
        assert_eq!(category("23w13a_or_b", "snapshot", ""), "april_fools");
    }

    #[test]
    fn other_buckets() {
        assert_eq!(category("26.3", "release", "2026-09-15T10:00:00+00:00"), "release");
        assert_eq!(category("26.4-pre-2", "snapshot", "2026-11-27T10:00:38+00:00"), "snapshot");
        assert_eq!(category("a1.2.6", "old_alpha", "2010-12-03T00:00:00+00:00"), "old");
    }

    #[test]
    fn april_first_is_strict() {
        assert!(!is_april_first("2026-04-11T10:00:00+00:00"));
        assert!(!is_april_first("2026-03-01T10:00:00+00:00"));
        assert!(!is_april_first(""));
    }

    #[test]
    fn version_json_path_and_hash_validators_reject_traversal_and_invalid_values() {
        // art.path
        let lib = Library {
            name: "com.example:demo:1.0".into(),
            ..Default::default()
        };
        let good_art = Artifact {
            path: Some("com/example/demo/1.0/demo-1.0.jar".into()),
            ..Default::default()
        };
        assert_eq!(
            validate_library_rel_path(&lib, &good_art).unwrap(),
            "com/example/demo/1.0/demo-1.0.jar"
        );
        for bad in [
            "../evil.jar",
            "a/../../evil.jar",
            "/etc/passwd",
            r"C:\Windows\evil.jar",
            "versions/1.20/evil.jar",
            "CON.jar",
            "",
        ] {
            let bad_art = Artifact {
                path: Some(bad.into()),
                ..Default::default()
            };
            assert!(
                validate_library_rel_path(&lib, &bad_art).is_err(),
                "art.path should reject {bad:?}"
            );
        }

        // logging.client.file.path
        let good_log = LoggingClient {
            file: Artifact {
                path: Some("client-1.12.xml".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(validate_log_config_path(&good_log, "1.20.4").unwrap(), "client-1.12.xml");
        let fallback_log = LoggingClient::default();
        assert_eq!(validate_log_config_path(&fallback_log, "1.20.4").unwrap(), "1.20.4.xml");
        for bad in ["../log4j.xml", "/tmp/log.xml", "glaze/config.xml", ""] {
            let bad_log = LoggingClient {
                file: Artifact {
                    path: Some(bad.into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(
                validate_log_config_path(&bad_log, "1.20.4").is_err(),
                "logging path should reject {bad:?}"
            );
        }

        // index.id
        assert!(validate_asset_index_id("1.20").is_ok());
        assert!(validate_asset_index_id("17").is_ok());
        for bad in ["", ".", "..", "../1.20", "a/b", r"a\b", "CON", "1.20."] {
            assert!(validate_asset_index_id(bad).is_err(), "index.id should reject {bad:?}");
        }

        // natives cache filename
        assert_eq!(
            validate_native_cache_name("org.lwjgl:lwjgl:3.3.1").unwrap(),
            "org.lwjgl_lwjgl_3.3.1.jar"
        );
        for bad in ["../evil", "a/b", r"a\b", "CON", "bad*name"] {
            assert!(
                validate_native_cache_name(bad).is_err(),
                "native cache name should reject {bad:?}"
            );
        }

        // obj.hash (40 hex chars)
        assert!(validate_asset_hash("0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(validate_asset_hash("0123456789ABCDEF0123456789abcdef01234567").is_ok());
        for bad in [
            "",
            "0123456789abcdef",
            "0123456789abcdef0123456789abcdef0123456g",
            "../../etc/passwd000000000000000000000000",
        ] {
            assert!(validate_asset_hash(bad).is_err(), "obj.hash should reject {bad:?}");
        }
    }
}









