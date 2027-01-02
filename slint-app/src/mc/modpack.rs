//! 整合包导入：`.mrpack` / CurseForge `.zip` / 带游戏本体的 `.zip`
//!
//! 认包顺序（`sniff`）：
//! 1. 根目录有 `modrinth.index.json` → Modrinth 包；
//! 2. 里面套了一个 `.mrpack`（PCL 之类打的二次压缩包）→ 先摊出来再当 mrpack；
//! 3. 根目录有 `manifest.json` 且 `manifestType = minecraftModpack` → CurseForge 包；
//! 4. 找到了「同名 json + jar」的版本目录 → 带游戏本体，直接解压成新版本；
//! 5. 都不像 → 明确报错，不猜。
//!
//! 前两种走「装原版 + 加载器 → 下文件」；第三种走 CF 接口逐文件取直链；
//! 最后一种完全离线，只是解压 + 改名 + 补 `install.json`。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zip::ZipArchive;

use crate::report::Emitter;

use super::{install, loader, manifest, mods};
use crate::net::Progress;
use crate::paths;
use crate::settings::Settings;

pub(crate) mod files;
mod nested;

const COPY_BUFFER_SIZE: usize = 256 * 1024;
const MAX_NESTING: u8 = 4;

fn copy_with_buffer<R: Read, W: Write>(src: &mut R, dest: &mut W, buf: &mut [u8]) -> std::io::Result<u64> {
    let mut copied = 0u64;
    loop {
        let n = src.read(buf)?;
        if n == 0 {
            return Ok(copied);
        }
        dest.write_all(&buf[..n])?;
        copied += n as u64;
    }
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default)]
pub struct PackFile {
    pub path: String,
    pub hashes: HashMap<String, String>,
    pub downloads: Vec<String>,
    #[serde(rename = "fileSize")]
    pub file_size: u64,
    pub env: Option<PackEnv>,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default)]
pub struct PackEnv {
    pub client: Option<String>,
    pub server: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
pub struct PackIndex {
    #[serde(rename = "formatVersion")]
    pub format_version: u32,
    pub game: String,
    #[serde(rename = "versionId")]
    pub version_id: String,
    pub name: String,
    pub summary: String,
    pub files: Vec<PackFile>,
    pub dependencies: HashMap<String, String>,
    #[serde(rename = "glazeResourcesOnly")]
    pub resources_only: bool,
}

/// CurseForge 的 `manifest.json`
#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct CfManifest {
    #[serde(rename = "manifestType")]
    manifest_type: String,
    minecraft: CfMinecraft,
    name: String,
    version: String,
    author: String,
    files: Vec<CfEntry>,
    overrides: String,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct CfMinecraft {
    version: String,
    #[serde(rename = "modLoaders")]
    mod_loaders: Vec<CfLoader>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(default)]
struct CfLoader {
    id: String,
    primary: bool,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default)]
struct CfEntry {
    #[serde(rename = "projectID")]
    project_id: u64,
    #[serde(rename = "fileID")]
    file_id: u64,
}

#[derive(Serialize, Debug)]
pub struct PackReport {
    pub name: String,
    pub pack: String,
    pub pack_version: String,
    pub mc: String,
    pub loader: String,
    pub loader_version: String,
    pub files_total: usize,
    pub files_ok: usize,
    pub files_missing: Vec<String>,
    pub overrides: usize,
}

/// G10 升级用：本地包解析结果（不写任何文件）
#[derive(Clone, Debug)]
pub(crate) struct UpgradePackInfo {
    pub pack_name: String,
    pub pack_version: String,
    pub mc: String,
    pub loader: Option<(loader::Kind, String)>,
    pub origin: String,
}

/// G10 升级用：把包内容导入显式暂存根的返回结果
#[derive(Debug)]
pub(crate) struct UpgradeStageOutcome {
    pub missing_lines: Vec<String>,
}

/// G10 升级导入：所有文件/目录必须在真正创建时由实现方记录身份，拒绝已有路径。
pub(crate) trait UpgradeFileSink: Send + 'static {
    fn create_file_from_reader(
        &mut self,
        rel: &str,
        reader: &mut dyn Read,
        prog: &Progress,
    ) -> Result<u64, String>;
    /// G10 下载专用：在锁定的暂存根下创建受保护临时目录。
    fn create_temp_stage(&mut self, dir_name: &str, prog: &Progress) -> Result<PathBuf, String>;
    /// G10 下载专用：仅清理已登记临时目录中可确认身份的条目；未知条目保留并报错。
    fn cleanup_temp_stage(
        &mut self,
        staged: &Path,
        staged_handle: Option<&mut std::fs::File>,
        prog: &Progress,
    ) -> Result<(), String>;
}

/// G10 嵌套 mrpack 临时文件：读取句柄与仅删除本次创建身份的守卫。
pub(crate) struct NestedPackage {
    pub file: std::fs::File,
    pub guard: Box<dyn Send + 'static>,
}

/// G10 嵌套包临时文件创建接口：锁根、创建即绑定身份。
pub(crate) trait UpgradeNestedScratch: Send + 'static {
    fn create_nested_package(
        &mut self,
        src: &mut dyn Read,
        prog: &Progress,
    ) -> Result<NestedPackage, String>;
}

/// 认出来的包类型
#[derive(Debug, PartialEq)]
pub enum PackKind {
    Mrpack,
    /// 套了一层的 mrpack，值是 zip 内的条目名
    NestedMrpack(String),
    CurseForge,
    /// 带游戏本体（同名 json + jar）
    GameBody,
}

/// 一个「版本目录」的位置：`prefix` 是目录在包内的相对路径（可能为空），`base` 是文件名主干
#[derive(Debug, Clone, PartialEq)]
pub struct GameBody {
    pub prefix: String,
    pub base: String,
}

/// 依赖表 → (加载器种类, 版本)；没有加载器就是纯原版
pub fn detect_loader(deps: &HashMap<String, String>) -> Option<(loader::Kind, String)> {
    // neoforge 与 forge 是两个键，先判 neoforge 免得被 forge 抢走
    let table = [
        ("neoforge", loader::Kind::NeoForge),
        ("forge", loader::Kind::Forge),
        ("fabric-loader", loader::Kind::Fabric),
        ("quilt-loader", loader::Kind::Quilt),
    ];
    for (key, kind) in table {
        if let Some(v) = deps.get(key) {
            if !v.trim().is_empty() {
                return Some((kind, v.trim().to_string()));
            }
        }
    }
    None
}

/// CurseForge 的 `forge-47.2.0` / `neoforge-21.1.80` / `fabric-0.15.11` → (种类, 版本)
fn parse_cf_loader(id: &str) -> Option<(loader::Kind, String)> {
    let lower = id.trim().to_ascii_lowercase();
    let table = [
        ("neoforge-", loader::Kind::NeoForge),
        ("forge-", loader::Kind::Forge),
        ("fabric-", loader::Kind::Fabric),
        ("quilt-", loader::Kind::Quilt),
    ];
    for (prefix, kind) in table {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if !rest.trim().is_empty() {
                return Some((kind, rest.trim().to_string()));
            }
        }
    }
    None
}

/// 包名 → 合法的版本目录名（去非法字符、限量、重名加序号）
pub fn pick_name(hint: &str, pack_name: &str) -> String {
    let base = if !hint.trim().is_empty() {
        hint.trim()
    } else if !pack_name.trim().is_empty() {
        pack_name.trim()
    } else {
        "整合包"
    };
    let mut clean: String = base
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20 { '_' } else { c })
        .collect();
    clean = clean.trim().trim_end_matches('.').trim_end().to_string();
    if clean.chars().count() > 48 {
        clean = clean.chars().take(48).collect();
    }
    if clean.is_empty() {
        clean = "整合包".into();
    }
    let mut name = clean.clone();
    let mut i = 2;
    while paths::versions_dir().join(&name).exists() {
        name = format!("{clean} ({i})");
        i += 1;
        if i > 99 {
            break;
        }
    }
    name
}

// ---------------------------------------------------------------- 认包

fn entry_names<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Vec<String> {
    let mut out = Vec::with_capacity(zip.len());
    for i in 0..zip.len() {
        if let Ok(e) = zip.by_index_raw(i) {
            out.push(e.name().replace('\\', "/"));
        }
    }
    out
}

fn find_entry<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str) -> Option<String> {
    entry_names(zip)
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(name) && !n.ends_with('/'))
}

const INITIAL_TEXT_READ_CAP: usize = 64 * 1024;

fn read_limited_text<R: Read>(reader: R, cap: u64, hint: u64) -> Option<String> {
    let limit = usize::try_from(cap).ok()?;
    let max_read = cap.checked_add(1)?;
    let initial = usize::try_from(hint)
        .unwrap_or(INITIAL_TEXT_READ_CAP)
        .min(limit)
        .min(INITIAL_TEXT_READ_CAP);
    let mut buf = Vec::with_capacity(initial);
    reader.take(max_read).read_to_end(&mut buf).ok()?;
    if buf.len() > limit {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn read_entry_text<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str, cap: u64) -> Option<String> {
    let e = zip.by_name(name).ok()?;
    if e.size() > cap {
        return None;
    }
    let size = e.size();
    read_limited_text(e, cap, size)
}

/// 版本 json 长什么样：有 id，且有 mainClass / libraries / inheritsFrom 之一
fn looks_like_version_json(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return false };
    let obj = match v.as_object() {
        Some(o) => o,
        None => return false,
    };
    if !obj.get("id").map(|x| x.is_string()).unwrap_or(false) {
        return false;
    }
    obj.contains_key("mainClass") || obj.contains_key("libraries") || obj.contains_key("inheritsFrom")
}

/// 在包里找「同名 json + jar」的版本目录；优先挑最像完整客户端的那份
pub fn find_game_body<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Option<GameBody> {
    let names = entry_names(zip);
    let lower: HashSet<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut best: Option<(i32, GameBody)> = None;

    for raw in &names {
        if raw.ends_with('/') {
            continue;
        }
        let low = raw.to_ascii_lowercase();
        if !low.ends_with(".json") {
            continue;
        }
        let (dir, file) = match raw.rfind('/') {
            Some(i) => (&raw[..i], &raw[i + 1..]),
            None => ("", raw.as_str()),
        };
        let base = &file[..file.len() - 5];
        if base.is_empty() {
            continue;
        }
        let jar = if dir.is_empty() {
            format!("{base}.jar")
        } else {
            format!("{dir}/{base}.jar")
        };
        if !lower.contains(&jar.to_ascii_lowercase()) {
            continue;
        }
        // 太大/太小的都不要（版本 json 通常几 KB 到几 MB）
        let Some(text) = read_entry_text(zip, raw, 8 * 1024 * 1024) else { continue };
        if !looks_like_version_json(&text) {
            continue;
        }
        let mut score = 0;
        if text.contains("\"mainClass\"") {
            score += 2;
        }
        if text.contains("\"libraries\"") {
            score += 1;
        }
        if dir.starts_with("versions/") {
            score += 2;
        }
        if dir.is_empty() {
            score += 1;
        }
        let body = GameBody { prefix: dir.to_string(), base: base.to_string() };
        match &best {
            Some((s, _)) if *s >= score => {}
            _ => best = Some((score, body)),
        }
    }
    best.map(|(_, b)| b)
}

/// 认包：返回类型，认不出就给出能看懂的说明
pub fn sniff<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<PackKind, String> {
    if find_entry(zip, "modrinth.index.json").is_some() {
        return Ok(PackKind::Mrpack);
    }
    // 套了一层的 mrpack（里面只有 xxx.mrpack，可能还带个 exe）
    let nested = entry_names(zip)
        .into_iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".mrpack") && !n.ends_with('/'));
    if let Some(name) = nested {
        return Ok(PackKind::NestedMrpack(name));
    }
    if let Some(text) = read_entry_text(zip, "manifest.json", 4 * 1024 * 1024) {
        if let Ok(m) = serde_json::from_str::<CfManifest>(&text) {
            if !m.files.is_empty() || m.manifest_type.eq_ignore_ascii_case("minecraftModpack") {
                return Ok(PackKind::CurseForge);
            }
        }
    }
    if find_game_body(zip).is_some() {
        return Ok(PackKind::GameBody);
    }
    Err("认不出这个压缩包：不是 mrpack / CurseForge 包，也没找到游戏本体（版本 json + jar）".into())
}

#[cfg(test)]
pub(super) fn exported_minecraft_version(path: &Path, cache: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let (mut package, kind) = nested::open(file, cache, &Progress::default(), MAX_NESTED_BYTES)?;
    assert_eq!(kind, PackKind::Mrpack);
    parse_mrpack_index(&mut package.zip).map(|(_, mc)| mc)
}

fn parse_mrpack_index<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<(PackIndex, String), String> {
    let text = read_entry_text(zip, "modrinth.index.json", 16 * 1024 * 1024)
        .ok_or_else(|| "读 modrinth.index.json 失败".to_string())?;
    let index: PackIndex =
        serde_json::from_str(&text).map_err(|e| format!("解析 modrinth.index.json 失败：{e}"))?;
    if index.resources_only {
        return Err("纯资源包仅供手动解压。请用压缩软件打开 .mrpack，将 overrides 内的文件复制到匹配的游戏实例目录".into());
    }
    let mc = index
        .dependencies
        .get("minecraft")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "缺少 Minecraft 版本依赖，无法自动安装。若为纯资源包，请手动解压 .mrpack 中的 overrides 目录".to_string())?;
    Ok((index, mc))
}

type CfManifestParsed = (CfManifest, String, Option<(loader::Kind, String)>);

fn read_cf_manifest<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<CfManifest, String> {
    let text = read_entry_text(zip, "manifest.json", 8 * 1024 * 1024)
        .ok_or_else(|| "读 manifest.json 失败".to_string())?;
    serde_json::from_str(&text).map_err(|e| format!("解析 manifest.json 失败：{e}"))
}

fn cf_manifest_mc(m: &CfManifest) -> Result<String, String> {
    let mc = m.minecraft.version.trim().to_string();
    if mc.is_empty() {
        return Err("manifest.json 里没写 minecraft.version，不知道该装哪个原版".into());
    }
    Ok(mc)
}

fn parse_cf_manifest<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<CfManifestParsed, String> {
    let m = read_cf_manifest(zip)?;
    let mc = cf_manifest_mc(&m)?;
    // 普通导入保持原行为：primary 优先，否则第一个能认出来的。
    let picked = m
        .minecraft
        .mod_loaders
        .iter()
        .find(|l| l.primary)
        .or_else(|| m.minecraft.mod_loaders.first());
    let loader_parsed = picked.and_then(|l| parse_cf_loader(&l.id));
    Ok((m, mc, loader_parsed))
}

fn mr_loader_strict(
    deps: &HashMap<String, String>,
) -> Result<Option<(loader::Kind, String)>, String> {
    let mut found: Option<(loader::Kind, String)> = None;
    let mut seen: HashSet<String> = HashSet::new();
    for (key, raw) in deps {
        let lower = key.to_ascii_lowercase();
        if !seen.insert(lower.clone()) {
            return Err(format!("整合包依赖存在规范化后重复声明：{key}"));
        }
        let kind = match lower.as_str() {
            "minecraft" => continue,
            "neoforge" => loader::Kind::NeoForge,
            "forge" => loader::Kind::Forge,
            "fabric-loader" => loader::Kind::Fabric,
            "quilt-loader" => loader::Kind::Quilt,
            _ => {
                if lower.contains("loader")
                    || lower.contains("forge")
                    || lower.contains("quilt")
                    || lower.contains("optifine")
                {
                    return Err(format!("无法识别的加载器依赖：{key}"));
                }
                continue;
            }
        };
        if found.is_some() {
            return Err("整合包声明了多个加载器或规范化后重复的加载器，存在歧义，已拒绝".into());
        }
        let ver = raw.trim();
        if ver.is_empty() {
            return Err(format!("整合包加载器 {key} 版本为空"));
        }
        found = Some((kind, ver.to_string()));
    }
    Ok(found)
}

fn cf_loader_strict(m: &CfManifest) -> Result<Option<(loader::Kind, String)>, String> {
    let list = &m.minecraft.mod_loaders;
    if list.is_empty() {
        return Ok(None);
    }
    if list.len() > 1 {
        return Err("manifest.json 声明了多个加载器，存在歧义，已拒绝".into());
    }
    let id = list[0].id.trim();
    if id.is_empty() {
        return Err("manifest.json 的加载器 id 为空".into());
    }
    let Some((kind, ver)) = parse_cf_loader(id) else {
        return Err(format!("无法识别的 CurseForge 加载器：{id}"));
    };
    if ver.trim().is_empty() {
        return Err(format!("加载器 {id} 版本为空"));
    }
    Ok(Some((kind, ver)))
}

fn parse_cf_manifest_upgrade<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
) -> Result<CfManifestParsed, String> {
    let m = read_cf_manifest(zip)?;
    let mc = cf_manifest_mc(&m)?;
    let loader = cf_loader_strict(&m)?;
    Ok((m, mc, loader))
}

fn mrpack_entries(index: &PackIndex) -> Vec<files::ImportEntry> {
    let mut entries = Vec::new();
    for f in &index.files {
        if let Some(env) = &f.env {
            if env.client.as_deref() == Some("unsupported") {
                continue;
            }
        }
        entries.push(files::ImportEntry::Modrinth {
            path: f.path.clone(),
            downloads: f.downloads.clone(),
            size: f.file_size,
            sha1: f.hashes.get("sha1").cloned(),
            sha512: f.hashes.get("sha512").cloned(),
        });
    }
    entries
}

async fn cfpack_entries(
    m: &CfManifest,
    settings: &Settings,
    prog: &Progress,
) -> Result<Vec<files::ImportEntry>, String> {
    prog.set_label(&format!("查询整合包文件（0/{}）", m.files.len()));
    prog.clear_percent();
    let mut seen = HashSet::new();
    let files: Vec<_> = m
        .files
        .iter()
        .filter(|f| seen.insert((f.project_id, f.file_id)))
        .cloned()
        .collect();
    let ids: Vec<_> = files.iter().map(|f| (f.project_id, f.file_id)).collect();
    let results = files::cancellable(
        prog,
        files::lookup_cf_meta(ids, settings.download_threads as usize),
    )
    .await?;
    let mut result_map: HashMap<(u64, u64), Result<crate::curseforge::FileMeta, String>> =
        results.into_iter().collect();
    Ok(files
        .into_iter()
        .map(|f| {
            let key = (f.project_id, f.file_id);
            let meta = result_map
                .remove(&key)
                .unwrap_or_else(|| Err("CurseForge 查询无结果".into()));
            files::ImportEntry::CurseForge { meta }
        })
        .collect())
}

// ---------------------------------------------------------------- 入口

pub async fn import(
    app: &Emitter,
    settings: &Settings,
    pack_path: &Path,
    name_hint: &str,
    prog: &Progress,
) -> Result<PackReport, String> {
    prog.set_label("读取整合包");
    crate::log_info!("导入整合包：{}", pack_path.display());
    // 整个导入期间常驻上报：解压、下载、归位这些阶段各自不一定有上报任务，
    // 没有它界面会一直停在上一个阶段的文字和百分比上，看着像卡死。
    let _report = prog.keep_reporting(Some(app.clone()), "install-progress");
    let file = std::fs::File::open(pack_path).map_err(|e| format!("打不开文件：{e}"))?;
    let (mut package, kind) = nested::open(file, &paths::cache_dir().join("pack"), prog, MAX_NESTED_BYTES)?;
    let zip = &mut package.zip;
    let game_body = kind == PackKind::GameBody;
    let mut created = None;
    let res = match kind {
        PackKind::Mrpack => import_mrpack(app, settings, zip, name_hint, prog, &mut created).await,
        PackKind::NestedMrpack(_) => return Err("嵌套整合包未解开".into()),
        PackKind::CurseForge => import_curseforge(app, settings, zip, name_hint, prog, &mut created).await,
        PackKind::GameBody => import_game_body(settings, zip, pack_path, name_hint, prog, &mut created),
    };
    if let Err(e) = &res {
        crate::log_error!("整合包导入失败：{}：{e}", pack_path.display());
        if game_body || e.contains("取消") {
            if let Some(dir) = created {
                dir.rollback();
            }
        }
    } else if let Ok(r) = &res {
        crate::log_info!(
            "整合包导入完成：{} -> {}（{} 个文件，缺失 {} 个）",
            pack_path.display(),
            r.name,
            r.files_ok,
            r.files_missing.len()
        );
    }
    res
}

// 只累计普通导入所解出的各层内包，不计外层文件及最终安装内容。
const MAX_NESTED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

// ---------------------------------------------------------------- G10 显式根导入辅助

fn is_plain_dir(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return false;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return false;
                }
            }
            true
        }
        Err(_) => false,
    }
}

/// 升级包路径只能落在目标实例的普通游戏内容里，不能注入启动器管理文件。
pub(crate) fn validate_upgrade_pack_rel(_target: &str, rel: &str) -> Result<String, String> {
    let norm = crate::mc::install::safe_fs::validate_relative(rel)?;
    let lower = norm.to_ascii_lowercase();
    let first = lower.split('/').next().unwrap_or("");
    if matches!(
        first,
        "glaze" | "versions" | "natives" | "pcl" | "mod-batches"
    ) || first.starts_with("versio~")
    {
        return Err(format!("整合包不能写入启动器管理路径：{norm}"));
    }
    for seg in norm.split('/') {
        let seg_lower = seg.to_ascii_lowercase();
        if seg_lower.starts_with(".glaze-") {
            return Err(format!("整合包包含启动器暂存/事务保留路径：{norm}"));
        }
    }
    if !norm.contains('/') && (lower.ends_with(".json") || lower.ends_with(".jar")) {
        return Err(format!("整合包不能写入实例版本 JSON/JAR：{norm}"));
    }
    Ok(norm)
}

fn validate_upgrade_overrides<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    prefixes: &[&str],
    target: &str,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    let mut lower = HashSet::new();
    for i in 0..zip.len() {
        let entry = zip
            .by_index_raw(i)
            .map_err(|e| format!("读取整合包条目失败：{e}"))?;
        let raw = entry.name().replace('\\', "/");
        if raw.ends_with('/') {
            continue;
        }
        let rel = prefixes
            .iter()
            .find_map(|p| raw.strip_prefix(*p).map(|s| s.to_string()));
        if let Some(rel) = rel.filter(|r| !r.is_empty()) {
            let norm = validate_upgrade_pack_rel(target, &rel)?;
            if !lower.insert(norm.to_lowercase()) {
                return Err(format!("整合包包含大小写碰撞路径：{norm}"));
            }
            paths.push(norm);
        }
    }
    Ok(paths)
}

fn validate_upgrade_mr_files(index: &PackIndex, target: &str) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for f in &index.files {
        if f.env.as_ref().and_then(|e| e.client.as_deref()) == Some("unsupported") {
            continue;
        }
        paths.push(validate_upgrade_pack_rel(target, &f.path)?);
    }
    Ok(paths)
}

fn validate_upgrade_cf_files(
    entries: &[files::ImportEntry],
    target: &str,
) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    for entry in entries {
        if let files::ImportEntry::CurseForge { meta: Ok(m) } = entry {
            let name = sanitize_file_name(&m.file_name);
            if !name.is_empty() {
                let rel = format!("{}/{}", cf_subdir(m.class_id), name);
                paths.push(validate_upgrade_pack_rel(target, &rel)?);
            }
        }
    }
    Ok(paths)
}

fn validate_no_case_collisions(groups: &[Vec<String>]) -> Result<(), String> {
    let mut lower = HashSet::new();
    for group in groups {
        for path in group {
            if !lower.insert(path.to_lowercase()) {
                return Err(format!("整合包包含大小写碰撞或重复路径：{path}"));
            }
        }
    }
    Ok(())
}

fn upgrade_exact_loader(
    loaded: Option<(loader::Kind, String)>,
) -> Result<Option<(loader::Kind, String)>, String> {
    match loaded {
        Some((kind, ver)) => {
            let ver = ver.trim();
            if ver.is_empty() || ver.eq_ignore_ascii_case("latest") {
                return Err(format!(
                    "整合包没有指定确切的 {} 版本，无法安全匹配现有底座",
                    kind.label()
                ));
            }
            Ok(Some((kind, ver.to_string())))
        }
        None => Ok(None),
    }
}

fn upgrade_pack_name(raw: &str, package_name: &str) -> String {
    let name = raw.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    let stem = package_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(package_name)
        .trim();
    if stem.is_empty() {
        "整合包".into()
    } else {
        stem.to_string()
    }
}

fn inspect_upgrade_zip<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    package_name: &str,
    nested: bool,
    scratch: &mut dyn UpgradeNestedScratch,
    prog: &Progress,
    depth: u8,
) -> Result<UpgradePackInfo, String> {
    if depth > MAX_NESTING {
        return Err("整合包嵌套层数过多，已拒绝".into());
    }
    let kind = sniff(zip)?;
    match kind {
        PackKind::Mrpack => {
            let (index, mc) = parse_mrpack_index(zip)?;
            let loader = upgrade_exact_loader(mr_loader_strict(&index.dependencies)?)?;
            let format = if nested {
                "嵌套 Modrinth 整合包 (.mrpack)"
            } else {
                "Modrinth 整合包 (.mrpack)"
            };
            Ok(UpgradePackInfo {
                pack_name: upgrade_pack_name(&index.name, package_name),
                pack_version: index.version_id.trim().to_string(),
                mc,
                loader,
                origin: format!("{format} · {package_name}"),
            })
        }
        PackKind::NestedMrpack(entry) => {
            let mut src = zip
                .by_name(&entry)
                .map_err(|e| format!("读 {entry} 失败：{e}"))?;
            let NestedPackage { file, guard } = scratch.create_nested_package(&mut src, prog)?;
            let res = (|| {
                let mut inner = ZipArchive::new(file)
                    .map_err(|e| format!("嵌套整合包不是有效的 zip：{e}"))?;
                inspect_upgrade_zip(&mut inner, package_name, true, scratch, prog, depth + 1)
            })();
            drop(guard);
            res
        }
        PackKind::CurseForge => {
            let (m, mc, loader) = parse_cf_manifest_upgrade(zip)?;
            let loader = upgrade_exact_loader(loader)?;
            let format = if nested {
                "嵌套 CurseForge 整合包 (.zip)"
            } else {
                "CurseForge 整合包 (.zip)"
            };
            Ok(UpgradePackInfo {
                pack_name: upgrade_pack_name(&m.name, package_name),
                pack_version: m.version.trim().to_string(),
                mc,
                loader,
                origin: format!("{format} · {package_name}"),
            })
        }
        PackKind::GameBody => Err(
            "暂不支持带游戏本体的整合包升级：请使用 .mrpack 或 CurseForge 包，以便复用已校验底座并避免包内版本文件覆盖实例元数据"
                .into(),
        ),
    }
}

/// 只读解析本地升级包（不写游戏根、不改全局游戏目录状态）。
pub(crate) fn inspect_upgrade_pack(
    package: &Path,
    package_file: &std::fs::File,
    scratch: &mut dyn UpgradeNestedScratch,
    prog: &Progress,
) -> Result<UpgradePackInfo, String> {
    let package_name = package
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pack")
        .to_string();
    let file = package_file.try_clone().map_err(|e| format!("无法读取已锁定整合包：{e}"))?;
    let mut zip = ZipArchive::new(file).map_err(|e| format!("不是有效的 zip：{e}"))?;
    inspect_upgrade_zip(&mut zip, &package_name, false, scratch, prog, 0)
}

#[allow(clippy::too_many_arguments)]
async fn import_upgrade_zip<R: Read + Seek>(
    app: &Emitter,
    settings: &Settings,
    stage_root: &Path,
    target: &str,
    zip: &mut ZipArchive<R>,
    scratch: &mut dyn UpgradeNestedScratch,
    prog: &Progress,
    depth: u8,
    sink: &mut (dyn UpgradeFileSink + 'static),
) -> Result<UpgradeStageOutcome, String> {
    if depth > MAX_NESTING {
        return Err("整合包嵌套层数过多，已拒绝".into());
    }
    prog.ensure_not_cancelled()?;
    let kind = sniff(zip)?;
    match kind {
        PackKind::Mrpack => {
            let (index, mc) = parse_mrpack_index(zip)?;
            let loader = upgrade_exact_loader(mr_loader_strict(&index.dependencies)?)?;
            let index_paths = validate_upgrade_mr_files(&index, target)?;
            let override_paths =
                validate_upgrade_overrides(zip, &["client-overrides/", "overrides/"], target)?;
            validate_no_case_collisions(&[override_paths, index_paths])?;
            let target_dir = stage_root.join("versions").join(target);
            if !is_plain_dir(&target_dir) {
                return Err("暂存目标实例目录不存在或包含链接".into());
            }
            let (loader_label, loader_ver) = match &loader {
                Some((k, v)) => (k.label().to_string(), v.clone()),
                None => ("无".to_string(), String::new()),
            };
            prog.begin_batch();
            prog.set_label("解压整合包配置");
            extract_dirs_upgrade(zip, &["client-overrides/", "overrides/"], prog, &mut *sink)?;
            let entries = mrpack_entries(&index);
            let target_spec = files::Target {
                game_root: stage_root.to_path_buf(),
                name: target.to_string(),
                isolated: true,
            };
            let _ = (mc, loader_label, loader_ver);
            prog.set_label("下载整合包文件");
            let outcome = files::process_import_owned(
                &target_spec,
                entries,
                app,
                settings,
                prog,
                &mut *sink,
            )
            .await?;
            Ok(UpgradeStageOutcome {
                missing_lines: outcome.missing_lines,
            })
        }
        PackKind::NestedMrpack(entry) => {
            let mut src = zip
                .by_name(&entry)
                .map_err(|e| format!("读 {entry} 失败：{e}"))?;
            let NestedPackage { file, guard } = scratch.create_nested_package(&mut src, prog)?;
            let mut inner = match ZipArchive::new(file) {
                Ok(z) => z,
                Err(e) => {
                    drop(guard);
                    return Err(format!("嵌套整合包不是有效的 zip：{e}"));
                }
            };
            let res = Box::pin(import_upgrade_zip(
                app,
                settings,
                stage_root,
                target,
                &mut inner,
                &mut *scratch,
                prog,
                depth + 1,
                &mut *sink,
            ))
            .await;
            drop(inner);
            drop(guard);
            res
        }
        PackKind::CurseForge => {
            let (m, mc, loader) = parse_cf_manifest_upgrade(zip)?;
            let loader = upgrade_exact_loader(loader)?;
            let ov = m.overrides.trim().trim_matches('/').to_string();
            let prefix = if ov.is_empty() {
                String::new()
            } else {
                format!("{ov}/")
            };
            let override_paths = if prefix.is_empty() {
                Vec::new()
            } else {
                validate_upgrade_overrides(zip, &[prefix.as_str()], target)?
            };
            let target_dir = stage_root.join("versions").join(target);
            if !is_plain_dir(&target_dir) {
                return Err("暂存目标实例目录不存在或包含链接".into());
            }
            let (loader_label, loader_ver) = match &loader {
                Some((k, v)) => (k.label().to_string(), v.clone()),
                None => ("无".to_string(), String::new()),
            };
            if !prefix.is_empty() {
                prog.begin_batch();
                prog.set_label("解压整合包配置");
                extract_dirs_upgrade(zip, &[prefix.as_str()], prog, &mut *sink)?;
            }
            let entries = cfpack_entries(&m, settings, prog).await?;
            let entry_paths = validate_upgrade_cf_files(&entries, target)?;
            validate_no_case_collisions(&[override_paths, entry_paths])?;
            let target_spec = files::Target {
                game_root: stage_root.to_path_buf(),
                name: target.to_string(),
                isolated: true,
            };
            let _ = (mc, loader_label, loader_ver);
            prog.set_label("查询并下载整合包文件");
            let outcome = files::process_import_owned(
                &target_spec,
                entries,
                app,
                settings,
                prog,
                &mut *sink,
            )
            .await?;
            Ok(UpgradeStageOutcome {
                missing_lines: outcome.missing_lines,
            })
        }
        PackKind::GameBody => Err(
            "暂不支持带游戏本体的整合包升级：不能用包内版本文件覆盖实例元数据".into(),
        ),
    }
}

/// G10：把本地包内容导入显式暂存根 `stage_root/versions/<target>`，绝不触碰全局 game_dir。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn import_upgrade_pack_into_stage(
    app: &Emitter,
    settings: &Settings,
    stage_root: &Path,
    target: &str,
    package_file: &std::fs::File,
    scratch: &mut dyn UpgradeNestedScratch,
    prog: &Progress,
    sink: &mut (dyn UpgradeFileSink + 'static),
) -> Result<UpgradeStageOutcome, String> {
    let file = package_file.try_clone().map_err(|e| format!("无法读取已锁定整合包：{e}"))?;
    let mut zip = ZipArchive::new(file).map_err(|e| format!("不是有效的 zip：{e}"))?;
    import_upgrade_zip(
        app, settings, stage_root, target, &mut zip, scratch, prog, 0, sink,
    )
    .await
}

/// 导入各阶段耗时：既打到 stderr，也追加到 `cache/import-timing.log`，
/// 方便用户直接把数字发回来定位瓶颈。
fn log_timing(line: String) {
    crate::log_info!("{line}");
    let p = paths::cache_dir().join("import-timing.log");
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

// ---------------------------------------------------------------- Modrinth 包

async fn import_mrpack<R: Read + Seek>(
    app: &Emitter,
    settings: &Settings,
    zip: &mut ZipArchive<R>,
    name_hint: &str,
    prog: &Progress,
    created: &mut Option<install::CreatedDir>,
) -> Result<PackReport, String> {
    let t_start = Instant::now();
    prog.set_label("读取整合包");
    let (index, mc) = parse_mrpack_index(zip)?;

    let name = pick_name(name_hint, &index.name);
    install::validate_name(&name)?;
    files::check_new_instance(&paths::game_dir(), &name)?;

    // 安装加载器前先按包内文件总大小预检磁盘空间，空间不够就别把底座装一半
    let pack_bytes: u64 = index
        .files
        .iter()
        .filter(|f| f.env.as_ref().and_then(|e| e.client.as_deref()) != Some("unsupported"))
        .filter(|f| f.downloads.iter().any(|u| !u.trim().is_empty()))
        .try_fold(0u64, |sum, f| sum.checked_add(f.file_size))
        .ok_or_else(|| "整合包声明的文件总大小溢出".to_string())?;
    crate::util::ensure_disk_space(&paths::game_dir(), pack_bytes, "导入整合包")?;

    // 1. 原版 + 加载器
    let t_loader = Instant::now();
    let (loader_label, loader_ver);
    match detect_loader(&index.dependencies) {
        Some((kind, ver)) => {
            prog.set_label(&format!("安装 {} {}", kind.label(), mc));
            *created = Some(loader::install(Some(app), settings, kind, &mc, &ver, &name, prog).await?.created);
            loader_label = kind.label().to_string();
            loader_ver = ver;
        }
        None => {
            prog.set_label(&format!("安装原版 {mc}"));
            *created = Some(install::CreatedDir::create(paths::versions_dir().join(&name))?);
            install::install(Some(app), settings, &mc, &name, prog).await?;
            loader_label = "无".into();
            loader_ver = String::new();
        }
    }
    prog.ensure_not_cancelled()?;
    log_timing(format!(
        "[import] 读索引+加载器 {}：{:.1}s（包内 {} 个文件）",
        loader_label,
        t_loader.elapsed().as_secs_f64(),
        index.files.len()
    ));
    let inst_dir = paths::instance_dir(&name, settings.version_isolation);
    std::fs::create_dir_all(&inst_dir).map_err(|e| format!("创建实例目录失败：{e}"))?;

    // 2. overrides / client-overrides
    prog.set_label("解压整合包配置");
    // 上一阶段（安装加载器）的文件计数停在 100%，不清掉的话派生进度会一直是 100%，
    // 让解压这一段看着像卡死
    prog.begin_batch();
    let t_extract = Instant::now();
    let overrides = extract_dirs(zip, &inst_dir, &["client-overrides/", "overrides/"], prog)?;
    log_timing(format!(
        "[import] 解压配置 {} 个文件：{:.1}s",
        overrides,
        t_extract.elapsed().as_secs_f64()
    ));

    // 3. 资源文件：统一走暂存、校验、二次检查与无覆盖提交
    let entries = mrpack_entries(&index);

    let target = files::Target {
        game_root: paths::game_dir(),
        name: name.clone(),
        isolated: settings.version_isolation,
    };
    let pack_meta = PackMeta {
        pack: index.name.clone(),
        pack_version: index.version_id.clone(),
        mc: mc.clone(),
        loader: loader_label,
        loader_version: loader_ver,
    };
    prog.set_label("下载整合包文件");
    let t_dl = Instant::now();
    let outcome = files::process_import(&target, entries, app, settings, prog).await?;
    log_timing(format!(
        "[import] 下载 {} 个文件（成功 {}，缺失 {}）：{:.1}s",
        outcome.total,
        outcome.ok,
        outcome.missing_lines.len(),
        t_dl.elapsed().as_secs_f64()
    ));
    log_timing(format!("[import] 导入总耗时：{:.1}s", t_start.elapsed().as_secs_f64()));

    prog.ensure_not_cancelled()?;
    finish_pack(&name, &pack_meta, outcome, overrides)
}

// ---------------------------------------------------------------- CurseForge 包

async fn import_curseforge<R: Read + Seek>(
    app: &Emitter,
    settings: &Settings,
    zip: &mut ZipArchive<R>,
    name_hint: &str,
    prog: &Progress,
    created: &mut Option<install::CreatedDir>,
) -> Result<PackReport, String> {
    prog.set_label("读取 manifest.json");
    let (m, mc, loader_parsed) = parse_cf_manifest(zip)?;

    let name = pick_name(name_hint, &m.name);
    install::validate_name(&name)?;
    files::check_new_instance(&paths::game_dir(), &name)?;

    let (loader_label, loader_ver);
    match loader_parsed {
        Some((kind, ver)) => {
            prog.set_label(&format!("安装 {} {}", kind.label(), mc));
            *created = Some(loader::install(Some(app), settings, kind, &mc, &ver, &name, prog).await?.created);
            loader_label = kind.label().to_string();
            loader_ver = ver;
        }
        None => {
            prog.set_label(&format!("安装原版 {mc}"));
            *created = Some(install::CreatedDir::create(paths::versions_dir().join(&name))?);
            install::install(Some(app), settings, &mc, &name, prog).await?;
            loader_label = "无".into();
            loader_ver = String::new();
        }
    }
    prog.ensure_not_cancelled()?;

    let inst_dir = paths::instance_dir(&name, settings.version_isolation);
    std::fs::create_dir_all(&inst_dir).map_err(|e| format!("创建实例目录失败：{e}"))?;

    // overrides（CF 包里一般叫 overrides，也可能是空的）
    let ov = m.overrides.trim().trim_matches('/').to_string();
    let mut overrides = 0usize;
    if !ov.is_empty() {
        prog.set_label("解压整合包配置");
        prog.begin_batch();
        overrides = extract_dirs(zip, &inst_dir, &[&format!("{ov}/")], prog)?;
    }

    // 逐文件问 CF 要元数据（保留批量查询 + 单文件回退），再统一走缺件与暂存管线
    let entries = cfpack_entries(&m, settings, prog).await?;
    let target = files::Target {
        game_root: paths::game_dir(),
        name: name.clone(),
        isolated: settings.version_isolation,
    };
    let pack_meta = PackMeta {
        pack: m.name.clone(),
        pack_version: m.version.clone(),
        mc,
        loader: loader_label,
        loader_version: loader_ver,
    };
    prog.set_label("查询并下载整合包文件");
    let outcome = files::process_import(&target, entries, app, settings, prog).await?;

    prog.ensure_not_cancelled()?;
    finish_pack(&name, &pack_meta, outcome, overrides)
}

fn cf_subdir(class_id: u32) -> &'static str {
    match class_id {
        12 => "resourcepacks",
        6552 => "shaderpacks",
        6945 => "datapacks",
        _ => "mods",
    }
}

/// CF 给的文件名理论上就是文件名，还是挡一下路径分隔符
fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    base.chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20 { '_' } else { c })
        .collect()
}

// ---------------------------------------------------------------- 带游戏本体

fn import_game_body<R: Read + Seek>(
    settings: &Settings,
    zip: &mut ZipArchive<R>,
    pack_path: &Path,
    name_hint: &str,
    prog: &Progress,
    created: &mut Option<install::CreatedDir>,
) -> Result<PackReport, String> {
    prog.set_label("读取游戏本体");
    let body = find_game_body(zip)
        .ok_or_else(|| "这个包里没有找到游戏本体（同名版本 json + jar）".to_string())?;

    let vtext = read_entry_text(
        zip,
        &if body.prefix.is_empty() {
            format!("{}.json", body.base)
        } else {
            format!("{}/{}.json", body.prefix, body.base)
        },
        8 * 1024 * 1024,
    )
    .ok_or_else(|| "读版本 json 失败".to_string())?;
    let vjson: Value = serde_json::from_str(&vtext).map_err(|e| format!("解析版本 json 失败：{e}"))?;
    let orig_id = vjson.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mc = vjson
        .get("inheritsFrom")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            vjson
                .get("clientVersion")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| orig_id.clone());
    let loader_label = if vjson.get("inheritsFrom").is_some() {
        orig_id.clone()
    } else {
        "无".to_string()
    };

    let stem = pack_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = pick_name(name_hint, if orig_id.is_empty() { &stem } else { &orig_id });
    install::validate_name(&name)?;
    files::check_new_instance(&paths::game_dir(), &name)?;

    let inst_root = paths::versions_dir().join(&name);
    *created = Some(install::CreatedDir::create(inst_root.clone())?);
    let written = extract_game_body(zip, &body, &inst_root, &name, vjson, prog)?;

    // 包根上如果还带了 mods/ config/ 之类，一并摊进实例目录
    let inst_dir = paths::instance_dir(&name, settings.version_isolation);
    let extras = ["mods/", "config/", "resourcepacks/", "shaderpacks/", "scripts/", "defaultconfigs/", "kubejs/"];
    if !body.prefix.is_empty() && inst_dir != inst_root {
        extract_dirs(zip, &inst_dir, &extras, prog)?;
    }

    // 补 install.json + 备注
    let mut mf = manifest::load_checked(&name)?.unwrap_or_default();
    mf.schema = 1;
    mf.source = "modpack".into();
    mf.pack_name = if orig_id.is_empty() { stem.clone() } else { orig_id.clone() };
    mf.pack_version = String::new();
    mf.mc_version = mc.clone();
    mf.base_id = if orig_id.is_empty() { name.clone() } else { orig_id.clone() };
    mf.installed_at = manifest::now_iso();
    manifest::write(&name, &mf)?;
    // 备注清空（包内 PCL\Setup.ini 自带的备注也不要）
    let _ = install::set_note(&name, "");

    Ok(PackReport {
        name,
        pack: mf.pack_name,
        pack_version: String::new(),
        mc,
        loader: loader_label,
        loader_version: String::new(),
        files_total: written,
        files_ok: written,
        files_missing: Vec::new(),
        overrides: 0,
    })
}

fn extract_game_body<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    body: &GameBody,
    inst_root: &Path,
    name: &str,
    mut json: Value,
    prog: &Progress,
) -> Result<usize, String> {
    let source_json = format!("{}.json", body.base);
    let source_jar = format!("{}.jar", body.base);
    let dest_json = format!("{name}.json");
    let dest_jar = format!("{name}.jar");
    json.as_object_mut().ok_or("版本 JSON 不是对象")?
        .insert("id".into(), Value::String(name.to_owned()));
    let bytes = serde_json::to_vec_pretty(&json).map_err(|e| format!("序列化版本 JSON 失败：{e}"))?;
    let mut json_written = false;
    let mut jar_size = None;
    let mut written = 0usize;
    prog.set_label("解压游戏本体");

    // 版本目录里的文件：摊到 versions/<name>/
    let prefix = if body.prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", body.prefix)
    };
    let (body_total, _) = count_entries(zip, &[prefix.as_str()]);
    let body_total = body_total.max(1);
    let mut body_done = 0usize;
    let mut copy_buf = vec![0; COPY_BUFFER_SIZE];
    for i in 0..zip.len() {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let mut entry = zip.by_index(i).map_err(|e| format!("读取游戏条目失败：{e}"))?;
        if entry.is_dir() {
            continue;
        }
        let raw = entry.name().replace('\\', "/");
        let rel = if prefix.is_empty() {
            raw.clone()
        } else if let Some(r) = raw.strip_prefix(&prefix) {
            r.to_string()
        } else {
            continue;
        };
        let copied = if rel.eq_ignore_ascii_case(&source_json) {
            let mut src = bytes.as_slice();
            let n = extract_one_no_overwrite(inst_root, &dest_json, &mut src, &mut copy_buf)?
                .ok_or_else(|| format!("无法写入版本 JSON，目标已存在或路径无效：{dest_json}"))?;
            json_written = true;
            Some(n)
        } else if rel.eq_ignore_ascii_case(&source_jar) {
            let size = entry.size();
            if size == 0 {
                return Err("客户端 JAR 为空".into());
            }
            let n = extract_one_no_overwrite(inst_root, &dest_jar, &mut entry, &mut copy_buf)?
                .ok_or_else(|| format!("无法写入客户端 JAR，目标已存在或路径无效：{dest_jar}"))?;
            if n != size {
                return Err("客户端 JAR 解压不完整".into());
            }
            jar_size = Some(size);
            Some(n)
        } else if rel.eq_ignore_ascii_case(&dest_json) || rel.eq_ignore_ascii_case(&dest_jar) {
            return Err(format!("包内文件与目标版本文件重名：{rel}"));
        } else {
            extract_one_no_overwrite(inst_root, &rel, &mut entry, &mut copy_buf)?
        };
        if copied.is_some() {
            written += 1;
        }
        body_done += 1;
        if body_done.is_multiple_of(16) || body_done == body_total {
            prog.set_label(&format!("解压游戏本体 {body_done}/{body_total}"));
            prog.raise_percent(body_done as f64 / body_total as f64 * 100.0);
        }
    }
    if !json_written || std::fs::read(inst_root.join(dest_json)).map_err(|e| format!("回读版本 JSON 失败：{e}"))? != bytes {
        return Err("版本 JSON 未正确写入".into());
    }
    let jar = std::fs::metadata(inst_root.join(dest_jar)).map_err(|e| format!("检查客户端 JAR 失败：{e}"))?;
    if !jar.is_file() || Some(jar.len()) != jar_size {
        return Err("客户端 JAR 未正确写入".into());
    }
    Ok(written)
}

// ---------------------------------------------------------------- 收尾

struct PackMeta {
    pack: String,
    pack_version: String,
    mc: String,
    loader: String,
    loader_version: String,
}

fn finish_pack(
    name: &str,
    meta: &PackMeta,
    outcome: files::ImportOutcome,
    overrides: usize,
) -> Result<PackReport, String> {
    // 回写 install.json：source 记成 modpack，包名与版本一并留下
    let mut m = manifest::load_checked(name)?.unwrap_or_default();
    m.schema = 1;
    m.source = "modpack".into();
    m.pack_name = meta.pack.clone();
    m.pack_version = meta.pack_version.clone();
    if m.mc_version.trim().is_empty() {
        m.mc_version = meta.mc.clone();
    }
    if m.base_id.trim().is_empty() {
        m.base_id = meta.mc.clone();
    }
    if m.installed_at.trim().is_empty() {
        m.installed_at = manifest::now_iso();
    }
    manifest::write(name, &m)?;

    // 备注：导入的实例不显示任何备注（包里自带的 PCL\Setup.ini 备注也一并清掉）
    let _ = install::set_note(name, "");

    Ok(PackReport {
        name: name.to_string(),
        pack: meta.pack.clone(),
        pack_version: meta.pack_version.clone(),
        mc: meta.mc.clone(),
        loader: meta.loader.clone(),
        loader_version: meta.loader_version.clone(),
        files_total: outcome.total,
        files_ok: outcome.ok,
        files_missing: outcome.missing_lines,
        overrides,
    })
}

/// 把若干前缀目录摊到 `root` 里，返回写了多少个文件
/// 数一下会被解出来的条目数与解压后总字节数。只读 zip 中央目录，不解压。
fn count_entries<R: Read + Seek>(zip: &mut ZipArchive<R>, prefixes: &[&str]) -> (usize, u64) {
    let mut total = 0usize;
    let mut bytes = 0u64;
    for i in 0..zip.len() {
        let Ok(entry) = zip.by_index(i) else { continue };
        if entry.is_dir() {
            continue;
        }
        let raw = entry.name().replace('\\', "/");
        if prefixes
            .iter()
            .any(|p| raw.strip_prefix(*p).map(|s| !s.is_empty()).unwrap_or(false))
        {
            total += 1;
            bytes += entry.size();
        }
    }
    (total, bytes)
}

fn extract_one_no_overwrite<R: Read>(
    root: &Path,
    rel: &str,
    entry: &mut R,
    copy_buf: &mut [u8],
) -> Result<Option<u64>, String> {
    // 拒绝不安全的包内路径，真实文件系统错误则向上传递。
    if crate::mc::install::safe_fs::validate_relative(rel).is_err() {
        return Ok(None);
    }
    let dest = files::safe_join_checked(root, rel)?;
    match std::fs::symlink_metadata(&dest) {
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("检查整合包目标 {rel} 失败：{e}")),
    }
    let dir = dest.parent().ok_or_else(|| "缺少解压目录".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建解压目录失败：{e}"))?;
    files::safe_join_checked(root, rel)?;
    let tmp = dir.join(format!(".glaze-extract-{}", uuid::Uuid::new_v4()));
    let mut out = std::fs::File::create_new(&tmp).map_err(|e| format!("创建解压临时文件失败：{e}"))?;
    let copied = copy_with_buffer(entry, &mut out, copy_buf)
        .and_then(|n| out.flush().map(|_| n));
    drop(out);
    files::safe_join_checked(root, rel)?;
    let result = match copied {
        Ok(n) => match mods::rename_without_overwrite(&tmp, &dest) {
            Ok(()) => return Ok(Some(n)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(format!("保存整合包文件 {rel} 失败：{e}")),
        },
        Err(e) => Err(format!("解压整合包文件 {rel} 失败：{e}")),
    };
    let _ = std::fs::remove_file(&tmp);
    result
}

fn extract_dirs<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    root: &Path,
    prefixes: &[&str],
    prog: &Progress,
) -> Result<usize, String> {
    let (total, total_bytes) = count_entries(zip, prefixes);
    let total = total.max(1);
    let total_bytes = total_bytes.max(1);
    // 一开始就把总数亮出来，别让条停在「0%」看着像没动
    prog.set_label(&format!("解压整合包配置 0/{total}"));
    let mut done = 0usize;
    let mut count = 0usize;
    let mut written_bytes = 0u64;
    let mut last_pct = 0i32;
    let mut copy_buf = vec![0; COPY_BUFFER_SIZE];
    for i in 0..zip.len() {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let mut entry = zip.by_index(i).map_err(|e| format!("读取整合包条目失败：{e}"))?;
        if entry.is_dir() {
            continue;
        }
        let raw = entry.name().replace('\\', "/");
        let rel = prefixes
            .iter()
            .find_map(|p| raw.strip_prefix(*p).map(|s| s.to_string()));
        let Some(rel) = rel else { continue };
        if rel.is_empty() {
            continue;
        }
        // 已有文件（共享目录或重导）一律保留：先写同目录临时文件，再无覆盖改名。
        if let Some(n) = extract_one_no_overwrite(root, &rel, &mut entry, &mut copy_buf)? {
            count += 1;
            written_bytes += n;
        }
        done += 1;
        // 按字节推进度：小文件多、大文件少时，文件数几乎不动，字节数更接近真实进度
        let pct = (written_bytes as f64 / total_bytes as f64 * 100.0).min(99.0) as i32;
        if pct > last_pct || done == total {
            last_pct = pct;
            prog.set_label(&format!("解压整合包配置 {done}/{total}"));
            prog.raise_percent(if done == total { 100.0 } else { pct as f64 });
        }
    }
    Ok(count)
}

fn extract_dirs_upgrade<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    prefixes: &[&str],
    prog: &Progress,
    sink: &mut (dyn UpgradeFileSink + 'static),
) -> Result<usize, String> {
    let (total, total_bytes) = count_entries(zip, prefixes);
    let total = total.max(1);
    let total_bytes = total_bytes.max(1);
    prog.set_label(&format!("解压整合包配置 0/{total}"));
    let mut done = 0usize;
    let mut count = 0usize;
    let mut written_bytes = 0u64;
    let mut last_pct = 0i32;
    for i in 0..zip.len() {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        let mut entry = zip.by_index(i).map_err(|e| format!("读取整合包条目失败：{e}"))?;
        if entry.is_dir() {
            continue;
        }
        let raw = entry.name().replace('\\', "/");
        let rel = prefixes
            .iter()
            .find_map(|p| raw.strip_prefix(*p).map(|s| s.to_string()));
        let Some(rel) = rel else { continue };
        if rel.is_empty() {
            continue;
        }
        let n = sink.create_file_from_reader(&rel, &mut entry, prog)?;
        count += 1;
        written_bytes += n;
        done += 1;
        let pct = (written_bytes as f64 / total_bytes as f64 * 100.0).min(99.0) as i32;
        if pct > last_pct || done == total {
            last_pct = pct;
            prog.set_label(&format!("解压整合包配置 {done}/{total}"));
            prog.raise_percent(if done == total { 100.0 } else { pct as f64 });
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn make_zip(entries: &[(&str, &[u8])]) -> ZipArchive<Cursor<Vec<u8>>> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            w.start_file(*name, opts).unwrap();
            w.write_all(data).unwrap();
        }
        let cur = w.finish().unwrap();
        ZipArchive::new(Cursor::new(cur.into_inner())).unwrap()
    }

    const VJSON: &[u8] = br#"{"id":"1.20.1-Forge_47.2.0","mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher","libraries":[]}"#;

    #[test]
    fn index_parses_and_detects_loader() {
        let text = r#"{
            "formatVersion": 1,
            "game": "minecraft",
            "versionId": "1.2.3",
            "name": "Fabulously Optimized",
            "files": [
                {"path": "mods/sodium.jar", "hashes": {"sha1": "abc"},
                 "downloads": ["https://cdn.modrinth.com/data/x/versions/y/sodium.jar"], "fileSize": 1024,
                 "env": {"client": "required", "server": "unsupported"}},
                {"path": "mods/paid.jar", "hashes": {"sha1": "def"}, "downloads": [], "fileSize": 2048}
            ],
            "dependencies": {"minecraft": "1.20.1", "fabric-loader": "0.15.11"}
        }"#;
        let idx: PackIndex = serde_json::from_str(text).unwrap();
        assert_eq!(idx.name, "Fabulously Optimized");
        assert_eq!(idx.files.len(), 2);
        assert_eq!(idx.files[1].downloads.len(), 0);
        let (kind, ver) = detect_loader(&idx.dependencies).unwrap();
        assert_eq!(kind, loader::Kind::Fabric);
        assert_eq!(ver, "0.15.11");
    }

    #[test]
    fn neoforge_wins_over_forge() {
        let mut deps = HashMap::new();
        deps.insert("minecraft".to_string(), "1.21.1".to_string());
        deps.insert("neoforge".to_string(), "21.1.80".to_string());
        deps.insert("forge".to_string(), "52.0.1".to_string());
        let (kind, ver) = detect_loader(&deps).unwrap();
        assert_eq!(kind, loader::Kind::NeoForge);
        assert_eq!(ver, "21.1.80");
    }

    #[test]
    fn name_is_sanitized() {
        let n = pick_name("", "My/Pack:*?");
        assert_eq!(n, "My_Pack___");
    }

    #[test]
    fn sniff_mrpack() {
        let mut z = make_zip(&[("modrinth.index.json", b"{}")]);
        assert_eq!(sniff(&mut z).unwrap(), PackKind::Mrpack);
    }

    #[test]
    fn nested_import_enforces_depth_and_cumulative_bytes() {
        let root = crate::util::temp_test_dir("nested-import");
        let cache = root.join("cache");
        let path = root.join("outer.zip");
        let prog = Progress::default();
        let mut bytes = make_zip(&[("modrinth.index.json", b"{}")]).into_inner().into_inner();
        let mut total = 0;
        for depth in 1..=MAX_NESTING + 1 {
            total += bytes.len() as u64;
            bytes = make_zip(&[("inner.mrpack", &bytes)]).into_inner().into_inner();
            std::fs::write(&path, &bytes).unwrap();
            let open = |limit| nested::open(std::fs::File::open(&path).unwrap(), &cache, &prog, limit);
            if depth <= MAX_NESTING {
                let (pack, kind) = open(total).unwrap();
                assert_eq!(kind, PackKind::Mrpack);
                assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
                drop(pack);
                assert!(open(total - 1).err().unwrap().contains("累计"));
            } else {
                assert!(open(total).err().unwrap().contains("层数"));
            }
            assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sniff_nested_mrpack() {
        let mut z = make_zip(&[("modpack.mrpack", b"PK.."), ("PCL.exe", b"MZ")]);
        assert_eq!(
            sniff(&mut z).unwrap(),
            PackKind::NestedMrpack("modpack.mrpack".into())
        );
    }

    #[test]
    fn sniff_curseforge_manifest() {
        let text = br#"{"manifestType":"minecraftModpack","minecraft":{"version":"1.20.1","modLoaders":[{"id":"forge-47.2.0","primary":true}]},"name":"Test","version":"1.0","files":[{"projectID":238222,"fileID":1}]}"#;
        let mut z = make_zip(&[("manifest.json", text)]);
        assert_eq!(sniff(&mut z).unwrap(), PackKind::CurseForge);
    }

    #[test]
    fn extract_dirs_copies_large_file_in_chunks() {
        let data: Vec<u8> = (0..COPY_BUFFER_SIZE * 2 + 37)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut zip = make_zip(&[("overrides/config/test.bin", &data)]);
        let root = crate::util::temp_test_dir("modpack-copy");

        assert_eq!(
            extract_dirs(&mut zip, &root, &["overrides/"], &Progress::default()).unwrap(),
            1
        );
        assert_eq!(std::fs::read(root.join("config/test.bin")).unwrap(), data);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extract_dirs_preserves_existing_files_and_rejects_escape() {
        let mut zip = make_zip(&[
            ("overrides/config/test.bin", b"new"),
            ("overrides/../escape.txt", b"bad"),
            ("overrides/GLAZE/install.json", b"bad"),
            ("overrides/Versions/Other/glaze/install.json", b"bad"),
        ]);
        let root = crate::util::temp_test_dir(&format!(
            "modpack-extract-no-overwrite-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(root.join("config/test.bin"), b"keep").unwrap();
        assert_eq!(
            extract_dirs(&mut zip, &root, &["overrides/"], &Progress::default()).unwrap(),
            0
        );
        assert_eq!(std::fs::read(root.join("config/test.bin")).unwrap(), b"keep");
        assert!(!root.join("escape.txt").exists());
        assert!(!root.join("GLAZE").exists());
        assert!(!root.join("Versions").exists());
        let mut broken = make_zip(&[("overrides/config/test.bin/child", b"bad")]);
        assert!(extract_dirs(&mut broken, &root, &["overrides/"], &Progress::default()).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn game_body_writes_final_names_and_preserves_conflicts() {
        let root = crate::util::temp_test_dir("body-final-names");
        let mut zip = make_zip(&[("old.json", VJSON), ("old.jar", b"jar")]);
        let body = find_game_body(&mut zip).unwrap();
        let mut extract = |name| {
            extract_game_body(&mut zip, &body, &root, name, serde_json::from_slice(VJSON).unwrap(), &Progress::default())
        };
        assert_eq!(extract("new").unwrap(), 2);
        let json: Value = serde_json::from_slice(&std::fs::read(root.join("new.json")).unwrap()).unwrap();
        assert_eq!(json["id"], "new");
        assert_eq!(std::fs::read(root.join("new.jar")).unwrap(), b"jar");
        assert!(!root.join("old.json").exists());
        for file in ["taken.json", "blocked.jar"] {
            std::fs::write(root.join(file), b"keep").unwrap();
            assert!(extract(file.split('.').next().unwrap()).is_err());
            assert_eq!(std::fs::read(root.join(file)).unwrap(), b"keep");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sniff_game_body() {
        let mut z = make_zip(&[
            ("versions/客户端/客户端.json", VJSON),
            ("versions/客户端/客户端.jar", b"PK.."),
            ("versions/客户端/mods/a.jar", b"PK.."),
        ]);
        assert_eq!(sniff(&mut z).unwrap(), PackKind::GameBody);
        let body = find_game_body(&mut z).unwrap();
        assert_eq!(body.prefix, "versions/客户端");
        assert_eq!(body.base, "客户端");
    }

    #[test]
    fn sniff_unknown_rejects_mods_only_zip() {
        let mut z = make_zip(&[("mods/sodium.jar", b"PK.."), ("config/a.toml", b"x")]);
        assert!(sniff(&mut z).is_err());
    }

    #[test]
    fn cf_loader_ids() {
        assert_eq!(parse_cf_loader("forge-47.2.0").unwrap().1, "47.2.0");
        assert_eq!(parse_cf_loader("neoforge-21.1.80").unwrap().0, loader::Kind::NeoForge);
        assert_eq!(parse_cf_loader("fabric-0.15.11").unwrap().0, loader::Kind::Fabric);
        assert!(parse_cf_loader("").is_none());
    }

    #[test]
    fn read_entry_text_enforces_cap_and_utf8() {
        let mut z = make_zip(&[
            ("small.json", br#"{"id":"demo"}"#),
            ("invalid.txt", &[0xff, 0xfe]),
        ]);
        assert_eq!(
            read_entry_text(&mut z, "small.json", 13).as_deref(),
            Some(r#"{"id":"demo"}"#)
        );
        assert_eq!(read_entry_text(&mut z, "small.json", 12), None);
        assert_eq!(read_entry_text(&mut z, "invalid.txt", 16), None);
        assert_eq!(read_entry_text(&mut z, "missing.json", 16), None);
    }

    #[test]
    fn read_limited_text_bounds_actual_stream_read() {
        struct CountingReader<'a> {
            data: &'a [u8],
            pos: usize,
            bytes_read: usize,
        }
        impl Read for CountingReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let remain = &self.data[self.pos..];
                let n = remain.len().min(buf.len());
                buf[..n].copy_from_slice(&remain[..n]);
                self.pos += n;
                self.bytes_read += n;
                Ok(n)
            }
        }

        let mut ok_reader = CountingReader {
            data: b"hello",
            pos: 0,
            bytes_read: 0,
        };
        assert_eq!(
            read_limited_text(&mut ok_reader, 5, 5).as_deref(),
            Some("hello")
        );
        assert_eq!(ok_reader.bytes_read, 5);

        let mut over_reader = CountingReader {
            data: b"0123456789abcdefghij",
            pos: 0,
            bytes_read: 0,
        };
        assert_eq!(read_limited_text(&mut over_reader, 5, 2), None);
        assert!(over_reader.bytes_read <= 6, "read {} bytes", over_reader.bytes_read);
    }
}
