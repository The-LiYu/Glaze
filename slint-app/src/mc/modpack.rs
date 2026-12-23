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

use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zip::ZipArchive;

use crate::curseforge;
use crate::report::Emitter;

use super::{install, loader, manifest};
use crate::net::{self, DlTask, Mirror, Progress};
use crate::paths;
use crate::settings::Settings;

const COPY_BUFFER_SIZE: usize = 256 * 1024;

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

/// 相对路径 → 实例内绝对路径，顺手挡掉 `..` 之类的穿越
fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.replace('\\', "/");
    if rel.is_empty() || rel.starts_with('/') {
        return None;
    }
    let mut out = root.to_path_buf();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        // 盘符之类
        if seg.contains(':') {
            return None;
        }
        out.push(seg);
    }
    Some(out)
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

fn read_entry_text<R: Read + Seek>(zip: &mut ZipArchive<R>, name: &str, cap: u64) -> Option<String> {
    let mut e = zip.by_name(name).ok()?;
    if e.size() > cap {
        return None;
    }
    let mut text = String::new();
    e.read_to_string(&mut text).ok()?;
    Some(text)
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
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("不是有效的 zip：{e}"))?;

    let kind = sniff(&mut zip)?;
    // 取消/失败时把本次新冒出来的版本目录与安装清单一并回滚：装加载器会顺带装一份
    // 原版底座（versions/<原版>），中途取消如果不清理，界面上就会多出一个「底层版本」。
    // 快照在装之前拍，用户已有的版本不会被动到。
    let versions_dir = paths::versions_dir();
    let before_dirs = loader::dir_names(&versions_dir);
    let before_manifests = loader::manifest_snapshot(&versions_dir);
    let res = match kind {
        PackKind::Mrpack => import_mrpack(app, settings, &mut zip, name_hint, prog).await,
        PackKind::NestedMrpack(entry) => {
            prog.set_label("解开外层压缩包");
            let tmp = unwrap_mrpack(&mut zip, &entry, pack_path)?;
            let res = Box::pin(import(app, settings, &tmp, name_hint, prog)).await;
            let _ = std::fs::remove_file(&tmp);
            res
        }
        PackKind::CurseForge => import_curseforge(app, settings, &mut zip, name_hint, prog).await,
        PackKind::GameBody => import_game_body(settings, &mut zip, pack_path, name_hint, prog),
    };
    if let Err(e) = &res {
        crate::log_error!("整合包导入失败：{}：{e}", pack_path.display());
        if e.contains("取消") {
            loader::rollback_install(&versions_dir, &before_dirs, &before_manifests);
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

/// 把套在 zip 里的 .mrpack 摊到缓存目录，返回临时文件路径
fn unwrap_mrpack<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    entry: &str,
    pack_path: &Path,
) -> Result<PathBuf, String> {
    let dir = paths::cache_dir().join("pack");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建缓存目录失败：{e}"))?;
    let stem = pack_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "pack".into());
    let clean: String = stem
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20 { '_' } else { c })
        .collect();
    let out = dir.join(format!("{}-{}.mrpack", clean, std::process::id()));
    let mut src = zip.by_name(entry).map_err(|e| format!("读 {entry} 失败：{e}"))?;
    let mut dst = std::fs::File::create(&out).map_err(|e| format!("写临时文件失败：{e}"))?;
    let mut buf = vec![0; COPY_BUFFER_SIZE];
    copy_with_buffer(&mut src, &mut dst, &mut buf).map_err(|e| format!("解出 {entry} 失败：{e}"))?;
    Ok(out)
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
) -> Result<PackReport, String> {
    let t_start = Instant::now();
    prog.set_label("读取整合包");
    let text = read_entry_text(zip, "modrinth.index.json", 16 * 1024 * 1024)
        .ok_or_else(|| "读 modrinth.index.json 失败".to_string())?;
    let index: PackIndex =
        serde_json::from_str(&text).map_err(|e| format!("解析 modrinth.index.json 失败：{e}"))?;

    let mc = index
        .dependencies
        .get("minecraft")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "整合包没写 minecraft 依赖，不知道该装哪个原版".to_string())?;

    let name = pick_name(name_hint, &index.name);
    install::validate_name(&name)?;

    // 安装加载器前先按包内文件总大小预检磁盘空间，空间不够就别把底座装一半
    let pack_bytes: u64 = index
        .files
        .iter()
        .filter(|f| f.env.as_ref().and_then(|e| e.client.as_deref()) != Some("unsupported"))
        .filter(|f| f.downloads.iter().any(|u| !u.trim().is_empty()))
        .map(|f| f.file_size)
        .sum();
    crate::util::ensure_disk_space(&paths::game_dir(), pack_bytes, "导入整合包")?;

    // 1. 原版 + 加载器
    let t_loader = Instant::now();
    let (loader_label, loader_ver);
    match detect_loader(&index.dependencies) {
        Some((kind, ver)) => {
            prog.set_label(&format!("安装 {} {}", kind.label(), mc));
            loader::install(Some(app), settings, kind, &mc, &ver, &name, prog).await?;
            loader_label = kind.label().to_string();
            loader_ver = ver;
        }
        None => {
            prog.set_label(&format!("安装原版 {mc}"));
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

    // 3. 资源文件
    let mirror = Mirror::from_settings(settings);
    let mut tasks: Vec<DlTask> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut total = 0usize;
    for f in &index.files {
        if let Some(env) = &f.env {
            if env.client.as_deref() == Some("unsupported") {
                continue;
            }
        }
        total += 1;
        let rel = f.path.replace('\\', "/");
        let Some(dest) = safe_join(&inst_dir, &rel) else {
            missing.push(rel);
            continue;
        };
        let Some(url) = f.downloads.iter().find(|u| !u.trim().is_empty()) else {
            // 作者未授权分发
            missing.push(rel);
            continue;
        };
        let sha1 = f.hashes.get("sha1").cloned().filter(|s| !s.is_empty());
        let mut task = DlTask::new(&mirror, url, dest, sha1, f.file_size);
        if task.sha1.is_none() {
            task.sha512 = f.hashes.get("sha512").cloned().filter(|s| !s.is_empty());
        }
        task.extra_urls = f.downloads.iter().filter(|u| !u.trim().is_empty() && *u != url)
            .cloned().collect();
        tasks.push(task);
    }

    prog.set_label("下载整合包文件");
    let tasks_len = tasks.len();
    let t_dl = Instant::now();
    if tasks_len > 0 {
        net::download_all(Some(app.clone()), tasks, prog, settings.download_threads as usize).await?;
    }
    log_timing(format!(
        "[import] 下载 {} 个文件：{:.1}s",
        tasks_len,
        t_dl.elapsed().as_secs_f64()
    ));
    log_timing(format!("[import] 导入总耗时：{:.1}s", t_start.elapsed().as_secs_f64()));

    finish_pack(
        &name,
        &PackMeta {
            pack: index.name.clone(),
            pack_version: index.version_id.clone(),
            mc: mc.clone(),
            loader: loader_label,
            loader_version: loader_ver,
        },
        total,
        tasks_len,
        missing,
        overrides,
    )
}

// ---------------------------------------------------------------- CurseForge 包

async fn import_curseforge<R: Read + Seek>(
    app: &Emitter,
    settings: &Settings,
    zip: &mut ZipArchive<R>,
    name_hint: &str,
    prog: &Progress,
) -> Result<PackReport, String> {
    prog.set_label("读取 manifest.json");
    let text = read_entry_text(zip, "manifest.json", 8 * 1024 * 1024)
        .ok_or_else(|| "读 manifest.json 失败".to_string())?;
    let m: CfManifest =
        serde_json::from_str(&text).map_err(|e| format!("解析 manifest.json 失败：{e}"))?;
    let mc = m.minecraft.version.trim().to_string();
    if mc.is_empty() {
        return Err("manifest.json 里没写 minecraft.version，不知道该装哪个原版".into());
    }

    // 加载器：primary 优先，没有 primary 就取第一个能认出来的
    let picked = m
        .minecraft
        .mod_loaders
        .iter()
        .find(|l| l.primary)
        .or_else(|| m.minecraft.mod_loaders.first());
    let loader_parsed = picked.and_then(|l| parse_cf_loader(&l.id));

    let name = pick_name(name_hint, &m.name);
    install::validate_name(&name)?;

    let (loader_label, loader_ver);
    match loader_parsed {
        Some((kind, ver)) => {
            prog.set_label(&format!("安装 {} {}", kind.label(), mc));
            loader::install(Some(app), settings, kind, &mc, &ver, &name, prog).await?;
            loader_label = kind.label().to_string();
            loader_ver = ver;
        }
        None => {
            prog.set_label(&format!("安装原版 {mc}"));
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

    // 逐文件问 CF 要直链
    prog.set_label(&format!("查询整合包文件（0/{}）", m.files.len()));
    prog.clear_percent();
    let mirror = Mirror::from_settings(settings);
    let mut classes = HashMap::new();
    let mut seen = HashSet::new();
    let files: Vec<_> = m.files.iter().filter(|f| seen.insert((f.project_id, f.file_id))).cloned().collect();
    for f in &files {
        classes.entry(f.project_id).or_insert_with(tokio::sync::OnceCell::new);
    }
    let file_count = files.len();
    let total = file_count;
    // 内置代理当前只开放 GET；个人 Key 对应官方支持的批量 POST。
    let batch_supported = std::sync::atomic::AtomicBool::new(!curseforge::use_builtin());
    let results = stream::iter(files)
        .chunks(20)
        .then(|chunk| {
            let supported = &batch_supported;
            async move {
                let ids: Vec<_> = chunk.iter().map(|f| (f.project_id, f.file_id)).collect();
                let mut metadata = HashMap::new();
                if supported.load(std::sync::atomic::Ordering::Relaxed) {
                    match curseforge::batch_file_meta(&ids).await {
                        Ok(items) => metadata.extend(items),
                        Err(e) => {
                            crate::log_warn!("CurseForge 批量查询不可用，回退单文件查询：{e}");
                            supported.store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                chunk.into_iter().map(|f| {
                    let meta = metadata.remove(&(f.project_id, f.file_id));
                    (f, meta)
                }).collect::<Vec<_>>()
            }
        })
        .flat_map(stream::iter)
        .map(|(f, meta)| {
            let class = &classes[&f.project_id];
            async move {
                let meta = match meta {
                    Some(meta) => Ok(meta),
                    None => curseforge::file_meta(f.project_id, f.file_id, class).await,
                };
                (meta, f)
            }
        })
        .buffer_unordered((settings.download_threads as usize).clamp(1, 4))
        .enumerate()
        .map(|(i, (meta, f))| {
            let res = match meta {
                Ok(meta) => {
                    let sub = cf_subdir(meta.class_id);
                    let file = sanitize_file_name(&meta.file_name);
                    if file.is_empty() {
                        Ok(None)
                    } else {
                        match &meta.url {
                            Some(url) if !url.trim().is_empty() => {
                                let dest = inst_dir.join(sub).join(&file);
                                let sha1 = (!meta.sha1.is_empty()).then(|| meta.sha1.clone());
                                Ok(Some(DlTask::new(&mirror, url, dest, sha1, meta.size)))
                            }
                            _ => Ok(None),
                        }
                    }
                }
                Err(e) => Err(format!("项目 {}/文件 {}：{e}", f.project_id, f.file_id)),
            };
            (i, res)
        });

    let mut missing = Vec::new();
    let mut ok: usize = 0;
    if settings.download_engine == "v2" {
        let mut destinations = HashMap::<PathBuf, (u64, Option<String>, String)>::new();
        let source = results.map(|(_i, res)| {
            match res {
                Ok(Some(t)) => {
                    if let Some(previous) = destinations.get(&t.path) {
                        if previous.0 != t.size || previous.1 != t.sha1
                            || (t.sha1.is_none() && previous.2 != t.url)
                        {
                            return Err(format!("整合包下载目标冲突：{}", t.path.display()));
                        }
                        ok += 1;
                        return Ok(None);
                    }
                    crate::util::ensure_disk_space(&paths::game_dir(), t.size, "导入整合包")?;
                    destinations.insert(t.path.clone(), (t.size, t.sha1.clone(), t.url.clone()));
                    ok += 1;
                    Ok(Some(t))
                }
                Ok(None) => {
                    missing.push("（作者未授权分发，需要手动下载）".to_string());
                    Ok(None)
                }
                Err(e) => {
                    missing.push(e);
                    Ok(None)
                }
            }
        });
        prog.set_label("查询并下载整合包文件");
        let failures = net::download_stream(source, file_count, prog, settings.download_threads as usize).await?;
        for (path, error) in failures {
            ok = ok.saturating_sub(1);
            missing.push(format!("{}：{error}", path.display()));
        }
    } else {
        let mut tasks = Vec::new();
        futures_util::pin_mut!(results);
        while let Some((_i, res)) = results.next().await {
            match res {
                Ok(Some(t)) => tasks.push(t),
                Ok(None) => missing.push("（作者未授权分发，需要手动下载）".to_string()),
                Err(e) => missing.push(e),
            }
        }
        prog.set_label("下载整合包文件");
        prog.ensure_not_cancelled()?;
        let pack_bytes: u64 = tasks.iter().map(|t| t.size).sum();
        crate::util::ensure_disk_space(&paths::game_dir(), pack_bytes, "导入整合包")?;
        ok = tasks.len();
        if ok > 0 {
            net::download_all(Some(app.clone()), tasks, prog, settings.download_threads as usize).await?;
        }
    }

    finish_pack(
        &name,
        &PackMeta {
            pack: m.name.clone(),
            pack_version: m.version.clone(),
            mc,
            loader: loader_label,
            loader_version: loader_ver,
        },
        total,
        ok,
        missing,
        overrides,
    )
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

    let inst_root = paths::versions_dir().join(&name);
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
            let _ = std::fs::remove_dir_all(&inst_root);
            return Err("已取消".into());
        }
        let mut entry = match zip.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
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
        let Some(dest) = safe_join(&inst_root, &rel) else { continue };
        if let Some(dir) = dest.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut out) = std::fs::File::create(&dest) {
            if copy_with_buffer(&mut entry, &mut out, &mut copy_buf).is_ok() {
                written += 1;
            }
        }
        body_done += 1;
        if body_done.is_multiple_of(16) || body_done == body_total {
            prog.set_label(&format!("解压游戏本体 {body_done}/{body_total}"));
            prog.raise_percent(body_done as f64 / body_total as f64 * 100.0);
        }
    }

    // 包根上如果还带了 mods/ config/ 之类，一并摊进实例目录
    let inst_dir = paths::instance_dir(&name, settings.version_isolation);
    let extras = ["mods/", "config/", "resourcepacks/", "shaderpacks/", "scripts/", "defaultconfigs/", "kubejs/"];
    if !body.prefix.is_empty() && inst_dir != inst_root {
        let _ = extract_dirs(zip, &inst_dir, &extras, prog);
    }

    // 改名：launch 只认 versions/<name>/<name>.jar + <name>.json
    if body.base != name {
        let from_json = inst_root.join(format!("{}.json", body.base));
        let to_json = inst_root.join(format!("{}.json", name));
        if from_json.exists() {
            let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&from_json).unwrap_or_default())
                .unwrap_or_else(|_| serde_json::json!({}));
            v["id"] = Value::String(name.clone());
            let text = serde_json::to_string_pretty(&v).unwrap_or_default();
            let _ = std::fs::write(&to_json, text);
            if from_json != to_json {
                let _ = std::fs::remove_file(&from_json);
            }
        }
        let from_jar = inst_root.join(format!("{}.jar", body.base));
        let to_jar = inst_root.join(format!("{}.jar", name));
        if from_jar.exists() && from_jar != to_jar {
            let _ = std::fs::rename(&from_jar, &to_jar);
        }
    } else {
        // 名字没变也把 id 对齐目录名，免得列表里显示成别的
        let p = inst_root.join(format!("{name}.json"));
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
                if v.get("id").and_then(|x| x.as_str()) != Some(name.as_str()) {
                    v["id"] = Value::String(name.clone());
                    let _ = std::fs::write(&p, serde_json::to_string_pretty(&v).unwrap_or_default());
                }
            }
        }
    }

    // 补 install.json + 备注
    let mut mf = manifest::load(&name).unwrap_or_default();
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
    total: usize,
    ok: usize,
    missing: Vec<String>,
    overrides: usize,
) -> Result<PackReport, String> {
    // 缺文件清单落盘，让人照着放
    if !missing.is_empty() {
        let list = paths::versions_dir()
            .join(name)
            .join("glaze")
            .join("missing-files.txt");
        if let Some(dir) = list.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = format!(
            "以下文件没能自动下载，需要自己下载后放到对应位置：\n\n{}\n",
            missing.join("\n")
        );
        let _ = std::fs::write(&list, body);
    }

    // 回写 install.json：source 记成 modpack，包名与版本一并留下
    let mut m = manifest::load(name).unwrap_or_default();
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
        files_total: total,
        files_ok: ok,
        files_missing: missing,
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
        let mut entry = match zip.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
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
        let Some(dest) = safe_join(root, &rel) else { continue };
        if let Some(dir) = dest.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // 流式写，别把每个条目整个读进内存再落盘
        if let Ok(mut out) = std::fs::File::create(&dest) {
            if let Ok(n) = copy_with_buffer(&mut entry, &mut out, &mut copy_buf) {
                count += 1;
                written_bytes += n;
            }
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
}
