//! 版本导出：把实例打成标准 Modrinth `.mrpack`
//!
//! 导出策略（与 PCL 的导出内容清单对齐）：
//! - jar 能通过 sha1 在 Modrinth 查到出处的 → 写进 `files[]`，只存下载地址，包体小；
//! - 查不到出处的（本地手动拖进来的）→ 原样塞进 `overrides/mods/`，保证导回去不缺文件；
//! - 资源包 / 光影包 / 配置 / 存档 / 截图等一律进 `overrides/`（体积可控，也不需要出处）；
//! - `bundle = true` 时不做归因，所有 jar 都进 `overrides/`，得到离线可用的包。
//!
//! 进度与取消复用 `net::Progress`；取消时删掉半成品，不留垃圾文件。

use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Write;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};
#[cfg(test)]
use zip::ZipArchive;

use super::{install::resource_target, manifest};
use crate::net;
use crate::prelude::*;

const RESOURCE_GUIDE: &str = "纯资源包仅供手动解压，不能作为整合包导入。\n请用压缩软件打开 .mrpack，将 overrides 目录内的文件复制到匹配的游戏实例目录。覆盖前请备份原文件。\n";

/// 一个可勾选的文件/目录条目（UI 列表用）
#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub bytes: u64,
}

/// 导出面板打开时的盘点结果
#[derive(Clone, Debug, Default)]
pub struct Survey {
    pub pack_name: String,
    pub pack_version: String,
    pub mc: String,
    pub loader_kind: String,
    pub loader_ver: String,
    pub mods: Vec<Item>,
    pub packs: Vec<Item>,
    pub shaders: Vec<Item>,
    pub shader_cfg: Vec<Item>,
    pub screenshots: Vec<Item>,
    pub schematics: Vec<Item>,
    pub saves: Vec<Item>,
    pub has_options: bool,
    pub has_personal: bool,
    pub has_config: bool,
    pub has_servers: bool,
}

impl Survey {
    pub fn mods_bytes(&self) -> u64 {
        self.mods.iter().map(|i| i.bytes).sum()
    }
}

/// 导出选项：哪些内容进包、要不要打包资源本体
#[derive(Clone, Debug)]
pub struct Options {
    pub name: String,
    pub version: String,
    pub summary: String,
    /// 写进 `dependencies`（游戏本体）
    pub game_body: bool,
    pub game_options: bool,
    pub game_personal: bool,
    pub mods: bool,
    pub mod_cfg: bool,
    pub packs: bool,
    /// `None` = 资源包全选；`Some` = 只导这些文件名
    pub pack_only: Option<Vec<String>>,
    pub pack_cfg: bool,
    pub shaders: bool,
    pub shader_cfg: bool,
    /// `None` = 光影全选
    pub shader_only: Option<Vec<String>>,
    pub screenshots: bool,
    pub schematics: bool,
    pub saves: bool,
    pub servers: bool,
    /// 附带 Glaze.exe（打包成"下了就能用"的整包）
    pub launcher: bool,
    /// 打包资源本体（离线包）：所有 jar / 资源包都进 overrides
    pub bundle: bool,
    pub out: PathBuf,
}

/// 导出结果
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub path: PathBuf,
    pub files: usize,
    /// 原样打包的文件数（overrides）
    pub bundled: usize,
    pub bytes: u64,
}

/// 实例目录：版本隔离时在 versions/<id>，否则就是游戏根
pub fn instance_dir(id: &str) -> PathBuf {
    let cfg = settings::Settings::load();
    let eff = instance::effective(&cfg, id);
    paths::instance_dir(id, eff.version_isolation)
}

/// 游戏版本 + 加载器：清单优先，没清单就照版本 json 猜
/// （PCL 之类装的实例没有 `glaze/install.json`，但 json 的 libraries 里写着加载器）
pub(crate) fn game_meta(dir: &Path, mf: &manifest::InstallManifest) -> (String, String, String) {
    let mut mc = mf.mc_version.trim().to_string();
    // Managed vanilla instances can predate population of mc_version.
    // Their original base ID is independent of a renamed instance directory.
    if mc.is_empty() && mf.source == "vanilla" {
        mc = mf.base_id.trim().to_string();
    }
    let mut kind = mf.loader.as_ref().map(|l| l.kind.clone()).unwrap_or_default();
    let mut ver = mf.loader.as_ref().map(|l| l.version.clone()).unwrap_or_default();
    if !mc.is_empty() && !kind.is_empty() && !ver.is_empty() {
        return (mc, kind, ver);
    }

    let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let json = std::fs::read_to_string(dir.join(format!("{name}.json")))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let Some(json) = json else { return (mc, kind, ver) };

    if mc.is_empty() {
        mc = ["inheritsFrom", "clientVersion", "id"]
            .into_iter()
            .filter_map(|key| json.get(key).and_then(|v| v.as_str()))
            .map(str::trim)
            .find(|value| !value.is_empty())
            .unwrap_or("")
            .to_string();
    }
    if kind.is_empty() || ver.is_empty() {
        if let Some(libs) = json.get("libraries").and_then(|v| v.as_array()) {
            if let Some((k, v)) = loader_from_libraries(libs) {
                kind = k;
                ver = v;
            }
        }
    }
    (mc, kind, ver)
}

/// 从版本 json 的 libraries 里认出加载器及版本。
///
/// 必须精确到加载器自己的坐标：同一个 group 下还有 accesstransformers / mergetool /
/// eventbus 之类的库，用 `contains("minecraftforge")` 会先命中
/// `net.minecraftforge:accesstransformers:8.0.4`，导出的 `dependencies.forge`
/// 就成了 8.0.4，别人导入时按 `1.20.1-8.0.4` 拼地址必然 404。
fn loader_from_libraries(libs: &[serde_json::Value]) -> Option<(String, String)> {
    for l in libs {
        let n = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let parts: Vec<&str> = n.split(':').collect();
        if parts.len() < 3 {
            continue;
        }
        let raw = parts[2];
        let kind = match (parts[0], parts[1]) {
            ("net.fabricmc", "fabric-loader") => "fabric",
            ("org.quiltmc", "quilt-loader") => "quilt",
            ("net.neoforged", "neoforge")
            | ("net.neoforged", "forge")
            | ("net.neoforged", "fmlloader")
            | ("net.neoforged", "bootstraplauncher") => "neoforge",
            // 1.17 之后的 Forge 版本 json 里往往没有 `net.minecraftforge:forge` 这一条，
            // 只有 fmlloader / fmlearlydisplay；只认 forge 会让这类实例被当成原版导出。
            ("net.minecraftforge", "forge")
            | ("net.minecraftforge", "fmlloader")
            | ("net.minecraftforge", "fmlearlydisplay") => "forge",
            _ => continue,
        };
        // Forge 的版本段是 `<mc>-<ver>`（1.20.1-47.3.33），清单里只要后半段；
        // NeoForge 1.20.1 那段也带前缀，之后的版本不带，统一按首个 '-' 切
        let ver = raw.split_once('-').map(|(_, r)| r).unwrap_or(raw);
        return Some((kind.to_string(), ver.to_string()));
    }
    None
}

/// 扫一遍实例，给导出面板填清单
pub fn survey_at(dir: &Path, mf: &manifest::InstallManifest) -> Survey {
    let (mc, kind, ver) = game_meta(dir, mf);
    let mut s = Survey {
        pack_name: mf.pack_name.clone(),
        pack_version: mf.pack_version.clone(),
        mc,
        loader_kind: kind,
        loader_ver: ver,
        ..Default::default()
    };
    s.mods = plain_files(&dir.join("mods"), &["jar"], false);
    s.packs = plain_files(&dir.join("resourcepacks"), &["zip"], false);
    s.shaders = plain_files(&dir.join("shaderpacks"), &["zip"], false);
    s.shader_cfg = plain_files(&dir.join("shaderpacks"), &["txt"], true);
    s.screenshots = plain_files(&dir.join("screenshots"), &["png", "jpg", "jpeg"], true);
    s.schematics = plain_files(&dir.join("schematics"), &["schem", "schematic", "nbt", "litematic"], true);
    s.saves = top_dirs(&dir.join("saves"));
    s.has_options = dir.join("options.txt").is_file();
    s.has_personal = dir.join("command_history.txt").is_file();
    s.has_config = dir.join("config").is_dir();
    s.has_servers = dir.join("servers.dat").is_file();
    s
}

pub fn survey(id: &str) -> Survey {
    let dir = instance_dir(id);
    let mf = manifest::load(id).unwrap_or_default();
    survey_at(&dir, &mf)
}

/// 目录下指定扩展名的文件（`recursive` 时递归）
fn plain_files(dir: &Path, exts: &[&str], recursive: bool) -> Vec<Item> {
    let mut out = Vec::new();
    collect(dir, exts, recursive, &mut out);
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn collect(dir: &Path, exts: &[&str], recursive: bool, out: &mut Vec<Item>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if resource_target::is_reparse(&meta) || meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if recursive {
                collect(&p, exts, true, out);
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let ext = p.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if !exts.contains(&ext.as_str()) {
            continue;
        }
        out.push(Item {
            name: e.file_name().to_string_lossy().to_string(),
            bytes: meta.len(),
        });
    }
}

/// 目录下的一级子目录（存档按世界算，一个世界一条）
fn top_dirs(dir: &Path) -> Vec<Item> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if resource_target::is_reparse(&meta) || !meta.is_dir() {
            continue;
        }
        out.push(Item { name: e.file_name().to_string_lossy().to_string(), bytes: dir_bytes(&p) });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn dir_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if resource_target::is_reparse(&meta) || meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            n += dir_bytes(&p);
        } else if meta.is_file() {
            n += meta.len();
        }
    }
    n
}

type ExportFile = (String, PathBuf, u64);

fn inspect_source(path: &Path, optional: bool) -> Result<Option<std::fs::Metadata>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if resource_target::is_reparse(&meta) => Err(format!("无法导出链接：{}", path.display())),
        Ok(meta) => Ok(Some(meta)),
        Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("检查导出内容失败 {}：{e}", path.display())),
    }
}

// 只允许顶层可选目录缺失。一旦枚举到某个条目，就必须成功读取。
fn collect_sources(dir: &Path, base: &Path, exts: &[&str], optional: bool, out: &mut Vec<ExportFile>) -> Result<(), String> {
    let Some(meta) = inspect_source(dir, optional)? else { return Ok(()) };
    if !meta.is_dir() {
        return Err(format!("导出目录无效：{}", dir.display()));
    }
    let fail = |e| format!("遍历导出目录失败 {}：{e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(fail)? {
        let p = entry.map_err(fail)?.path();
        if !exts.is_empty() && !p.extension().and_then(|x| x.to_str())
            .is_some_and(|ext| exts.iter().any(|x| ext.eq_ignore_ascii_case(x))) {
            continue;
        }
        let meta = inspect_source(&p, false)?.ok_or_else(|| format!("导出文件已消失：{}", p.display()))?;
        if meta.is_dir() {
            if exts.is_empty() {
                collect_sources(&p, base, exts, false, out)?;
            }
            continue;
        }
        if !meta.is_file() {
            return Err(format!("导出来源不是普通文件：{}", p.display()));
        }
        let rel = p.strip_prefix(base).map_err(|e| format!("获取相对路径失败 {}：{e}", p.display()))?;
        out.push((rel.to_string_lossy().replace('\\', "/"), p, meta.len()));
    }
    Ok(())
}

/// 写进 index 的一条文件（下载型）
#[derive(Serialize, Debug, Clone)]
struct OutFile {
    path: String,
    hashes: BTreeMap<String, String>,
    downloads: Vec<String>,
    #[serde(rename = "fileSize")]
    file_size: u64,
}

#[derive(Serialize)]
struct Index {
    #[serde(rename = "formatVersion")]
    format_version: u32,
    game: String,
    #[serde(rename = "versionId")]
    version_id: String,
    name: String,
    summary: String,
    files: Vec<OutFile>,
    dependencies: BTreeMap<String, String>,
    #[serde(rename = "glazeResourcesOnly", skip_serializing_if = "std::ops::Not::not")]
    resources_only: bool,
}

/// 单批（最多 200 个 sha1）向 Modrinth 反查版本信息。
///
/// 返回错误原因供调用方区分网络失败与未命中；导出沿用原行为：单批失败跳过该批。
pub(crate) async fn lookup_batch(
    hashes: &[String],
    ua: &str,
) -> Result<std::collections::HashMap<String, crate::modrinth::Version>, String> {
    if hashes.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let body = serde_json::json!({ "algorithm": "sha1", "hashes": hashes });
    let resp = net::client()
        .post("https://api.modrinth.com/v2/version_files")
        .header("user-agent", ua)
        .json(&body)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("连不上 Modrinth：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 返回 HTTP {}", resp.status().as_u16()));
    }
    let map = resp
        .json::<std::collections::HashMap<String, crate::modrinth::Version>>()
        .await
        .map_err(|e| format!("解析 Modrinth 版本文件查询失败：{e}"))?;
    Ok(map
        .into_iter()
        .map(|(hash, version)| (hash.to_ascii_lowercase(), version))
        .collect())
}

/// 用 sha1 批量去 Modrinth 反查出处。
///
/// 逐个文件 GET `version_file/{sha1}` 时，232 个 Mod 就是 232 次往返，
/// 冷启动要两三分钟且期间进度条一动不动。Modrinth 有批量接口
/// `POST /v2/version_files`，一次可以带几百个哈希，返回 哈希 → 版本 的映射。
async fn lookup_bulk(hashes: &[String], ua: &str) -> std::collections::HashMap<String, OutFile> {
    let mut out = std::collections::HashMap::new();
    for chunk in hashes.chunks(200) {
        let Ok(map) = lookup_batch(chunk, ua).await else {
            continue;
        };
        for (hash, v) in map {
            let Some(f) = v.files.iter().find(|f| f.primary).or_else(|| v.files.first()) else {
                continue;
            };
            if f.url.trim().is_empty() {
                continue;
            }
            let mut hashes = BTreeMap::new();
            if let Some(s) = f.hashes.get("sha1") {
                hashes.insert("sha1".to_string(), s.clone());
            }
            if let Some(s) = f.hashes.get("sha512") {
                hashes.insert("sha512".to_string(), s.clone());
            }
            if hashes.is_empty() {
                continue;
            }
            let _ = &f.filename;
            out.insert(
                hash.to_lowercase(),
                OutFile {
                    path: String::new(),
                    hashes,
                    downloads: vec![f.url.clone()],
                    file_size: f.size,
                },
            );
        }
    }
    out
}

/// 并发算 sha1（读盘是瓶颈，串行算 800MB 要好几十秒）。
/// 按输入索引回填，输出与输入等长同序；读取失败的位置保留空哈希。
pub(crate) async fn sha1_parallel(items: Vec<(String, PathBuf, u64)>) -> Vec<(String, PathBuf, u64, String)> {
    use futures_util::stream::StreamExt;
    let len = items.len();
    let mut slots: Vec<Option<(String, PathBuf, u64, String)>> = vec![None; len];
    let mut futs = futures_util::stream::iter(items.into_iter().enumerate().map(|(i, (name, path, size))| async move {
        let p = path.clone();
        let sha1 = tokio::task::spawn_blocking(move || net::sha1_of(&p).unwrap_or_default())
            .await
            .unwrap_or_default();
        (i, (name, path, size, sha1))
    }))
    .buffer_unordered(8);
    while let Some((i, v)) = futs.next().await {
        if let Some(slot) = slots.get_mut(i) {
            *slot = Some(v);
        }
    }
    slots.into_iter().map(|v| v.unwrap_or_default()).collect()
}

struct ExportTemp {
    path: PathBuf,
    file: Option<std::fs::File>,
    identity: Option<resource_target::Identity>,
}

impl ExportTemp {
    fn create(destination: &Path) -> Result<Self, String> {
        let path = destination.with_file_name(format!(".glaze-export-{}.part", uuid::Uuid::new_v4()));
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true)
            .open(&path).map_err(|e| format!("创建导出临时文件失败：{e}"))?;
        Ok(Self { path, file: Some(file), identity: None })
    }

    fn writer(&mut self) -> &mut std::fs::File {
        self.file.as_mut().expect("导出文件尚未提交")
    }

    fn close(&mut self) -> Result<(), String> {
        if let Some(file) = self.file.take() {
            let (id, _) = resource_target::open_regular_file_identity(&file)
                .map_err(|e| format!("读取导出文件身份失败：{e}"))?;
            self.identity = Some(id);
        }
        Ok(())
    }

    fn publish(mut self, destination: &Path) -> Result<(), String> {
        self.writer().sync_all().map_err(|e| format!("同步导出文件失败：{e}"))?;
        self.close()?;
        let (_pin, id, links) = resource_target::open_regular_file(&self.path, "导出文件", false)?;
        if self.identity != Some(id) || links != 1 {
            return Err("导出临时文件已变化，已停止保存".into());
        }
        std::fs::rename(&self.path, destination).map_err(|e| format!("保存失败：{e}"))?;
        self.identity = None;
        Ok(())
    }
}

impl Drop for ExportTemp {
    fn drop(&mut self) {
        let _ = self.close();
        if let Some(id) = self.identity {
            if let Ok(mut file) = resource_target::StrictFile::open(&self.path, "导出临时文件", Some(id)) {
                let _ = file.remove_at(&self.path);
            }
        }
    }
}

/// 固定缓冲流式写入 override 到 ZIP 的缓冲区大小（64 KiB）。
const OVERRIDE_COPY_BUF: usize = 64 * 1024;

/// 固定缓冲流式拷贝：逐块推进进度、支持中途取消，并严格核对总字节数与预期一致。
fn copy_stream_exact(
    reader: &mut impl std::io::Read,
    expected_size: u64,
    src_display: &Path,
    rel: &str,
    dst: &mut impl Write,
    buf: &mut [u8],
    prog: &net::Progress,
) -> Result<(), String> {
    if buf.is_empty() {
        return Err("导出缓冲区无效".into());
    }
    let mut copied = 0u64;
    loop {
        prog.ensure_not_cancelled()?;
        let n = reader
            .read(buf)
            .map_err(|e| format!("读取导出文件失败 {}：{e}", src_display.display()))?;
        if n == 0 {
            break;
        }
        let next = copied
            .checked_add(n as u64)
            .ok_or_else(|| format!("导出期间文件大小发生变化：{}", src_display.display()))?;
        if next > expected_size {
            return Err(format!("导出期间文件大小发生变化：{}", src_display.display()));
        }
        dst.write_all(&buf[..n])
            .map_err(|e| format!("写 {rel} 失败：{e}"))?;
        copied = next;
        prog.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
    }
    if copied != expected_size {
        return Err(format!("导出期间文件大小发生变化：{}", src_display.display()));
    }
    Ok(())
}

/// 复用普通文件安全打开原语，按固定缓冲流式写入单个 override 文件。
fn copy_override_streaming(
    src: &Path,
    expected_size: u64,
    rel: &str,
    dst: &mut impl Write,
    buf: &mut [u8],
    prog: &net::Progress,
) -> Result<(), String> {
    prog.ensure_not_cancelled()?;
    let (mut file, _id, _links) = resource_target::open_regular_file(src, "导出文件", false)
        .map_err(|e| format!("读取导出文件失败 {}：{e}", src.display()))?;
    let meta_len = file
        .metadata()
        .map_err(|e| format!("读取导出文件信息失败 {}：{e}", src.display()))?
        .len();
    if meta_len != expected_size {
        return Err(format!("导出期间文件大小发生变化：{}", src.display()));
    }
    copy_stream_exact(&mut file, expected_size, src, rel, dst, buf, prog)
}

/// 导出。`dir` 是实例目录（隔离时 versions/<id>），`mf` 是 install.json。
pub async fn run_at(dir: &Path, mf: &manifest::InstallManifest, opts: &Options, prog: &net::Progress) -> Result<Report, String> {
    if !dir.is_dir() {
        return Err("实例目录不存在，先选中一个已安装的版本".to_string());
    }
    if !opts.mods && !opts.packs && !opts.shaders && !opts.game_body && !opts.saves
        && !opts.screenshots && !opts.schematics && !opts.servers && !opts.game_options
        && !opts.mod_cfg && !opts.shader_cfg && !opts.game_personal && !opts.pack_cfg
    {
        return Err("什么都没选，至少勾一项再导出".to_string());
    }

    // 没清单的老实例从本地版本 JSON 识别游戏版本与加载器。
    let (mc, kind, ver) = game_meta(dir, mf);
    if opts.game_body && mc.trim().is_empty() {
        return Err("无法识别 Minecraft 版本，请补全版本信息或取消勾选「游戏本体」后导出纯资源包".into());
    }

    // ---- 1. 收集要写进包里的东西 ----
    let mut files: Vec<OutFile> = Vec::new();
    // (包内相对路径, 源文件, 字节数)
    let mut over: Vec<(String, PathBuf, u64)> = Vec::new();

    if opts.mods {
        let only_jars = plain_paths(&dir.join("mods"), &["jar"])?;
        if opts.bundle || !opts.game_body {
            for (name, path, size) in only_jars {
                over.push((format!("mods/{name}"), path, size));
            }
        } else {
            // 先把 232 个 jar 的 sha1 并发算完，再一次性批量查 Modrinth：
            // 串行 GET 每个文件要两三百毫秒，加起来就是好几分钟「正在准备导出」。
            let n = only_jars.len();
            prog.set_label(&format!("校验 {n} 个 Mod 的哈希"));
            prog.clear_percent();
            let hashed = sha1_parallel(only_jars).await;
            prog.set_label("查询 Modrinth 出处");
            let list: Vec<String> = hashed
                .iter()
                .map(|(_, _, _, s)| s.clone())
                .filter(|s| !s.is_empty())
                .collect();
            let found = lookup_bulk(&list, &ua_of(mf)).await;
            let mut done = 0u64;
            for (name, path, size, sha1) in hashed {
                let hit = found.get(&sha1.to_lowercase()).cloned();
                match hit {
                    Some(mut f) => {
                        f.path = format!("mods/{name}");
                        files.push(f);
                    }
                    None => over.push((format!("mods/{name}"), path, size)),
                }
                done += 1;
                if done.is_multiple_of(8) {
                    prog.set_label(&format!("整理 Mod 清单 {done}/{n}"));
                }
                if prog.cancel.load(Ordering::Relaxed) {
                    return Err("已取消".into());
                }
            }
        }
    }

    if opts.mod_cfg {
        collect_sources(&dir.join("config"), dir, &[], true, &mut over)?;
    }
    for (folder, enabled, config, only) in [
        ("resourcepacks", opts.packs, opts.pack_cfg, opts.pack_only.as_deref()),
        ("shaderpacks", opts.shaders, opts.shader_cfg, opts.shader_only.as_deref()),
    ] {
        if enabled {
            for (name, path, size) in selected_packs(&dir.join(folder), only)? {
                over.push((format!("{folder}/{name}"), path, size));
            }
        }
        if config {
            for (name, path, size) in plain_paths(&dir.join(folder), &["txt"])? {
                let selected = only.is_none_or(|names| names.iter().any(|archive| {
                    name == format!("{archive}.txt") || Path::new(archive).with_extension("txt") == Path::new(&name)
                }));
                if selected {
                    over.push((format!("{folder}/{name}"), path, size));
                }
            }
        }
    }
    for (enabled, name) in [
        (opts.game_options, "options.txt"),
        (opts.game_personal, "command_history.txt"),
        (opts.servers, "servers.dat"),
    ] {
        if enabled {
            let p = dir.join(name);
            let meta = inspect_source(&p, false)?.ok_or_else(|| format!("已选文件不存在：{}", p.display()))?;
            if !meta.is_file() {
                return Err(format!("导出来源不是普通文件：{}", p.display()));
            }
            over.push((name.into(), p, meta.len()));
        }
    }
    if opts.schematics {
        collect_sources(&dir.join("schematics"), dir, &[], true, &mut over)?;
    }
    if opts.screenshots {
        for (name, path, size) in plain_paths(&dir.join("screenshots"), &["png", "jpg", "jpeg"])? {
            over.push((format!("screenshots/{name}"), path, size));
        }
    }
    if opts.saves {
        collect_sources(&dir.join("saves"), dir, &[], true, &mut over)?;
    }

    // ---- 2. 组装 index ----
    if !opts.game_body && over.is_empty() {
        return Err("没有可打包的资源文件，请检查导出选项".into());
    }
    let mut deps = BTreeMap::new();
    if opts.game_body {
        deps.insert("minecraft".to_string(), mc.trim().to_string());
        let key = match kind.as_str() {
            "fabric" => "fabric-loader",
            "quilt" => "quilt-loader",
            "forge" => "forge",
            "neoforge" => "neoforge",
            _ => "",
        };
        if !key.is_empty() && !ver.trim().is_empty() {
            deps.insert(key.to_string(), ver.trim().to_string());
        }
    }
    let index = Index {
        format_version: 1,
        game: "minecraft".to_string(),
        version_id: opts.version.trim().to_string(),
        name: opts.name.trim().to_string(),
        summary: opts.summary.trim().to_string(),
        files,
        dependencies: deps,
        resources_only: !opts.game_body,
    };
    let index_text = serde_json::to_string_pretty(&index).map_err(|e| format!("生成 index 失败：{e}"))?;

    // ---- 3. 写包（先写临时文件，成功后再改名） ----
    if let Some(parent) = opts.out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let launcher_path = opts.launcher.then(std::env::current_exe).transpose()
        .map_err(|e| format!("无法定位启动器：{e}"))?;
    let launcher_size = launcher_path.as_ref().map(std::fs::metadata).transpose()
        .map_err(|e| format!("读取启动器信息失败：{e}"))?.map_or(0, |m| m.len());

    // 带启动器时外面套一层普通 zip：解压就能双击 Glaze.exe，也不用改后缀
    let outer = launcher_path.is_some();
    let final_path = if outer { opts.out.with_extension("zip") } else { opts.out.clone() };
    let pack_name = final_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "整合包".to_string());

    let total_bytes: u64 = over.iter().map(|(_, _, s)| *s).sum::<u64>() + launcher_size;
    let total_files = over.len() + if outer { 3 } else { 0 };
    prog.files_total.store(total_files as u64, Ordering::Relaxed);
    prog.bytes_total.store(total_bytes, Ordering::Relaxed);
    prog.files_done.store(0, Ordering::Relaxed);
    prog.bytes_done.store(0, Ordering::Relaxed);
    prog.set_label("正在写整合包…");

    let mut tmp = ExportTemp::create(&final_path)?;
    let mut zip = ZipWriter::new(tmp.writer());
    let opt = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    zip.start_file("modrinth.index.json", opt).map_err(|e| format!("写 index 失败：{e}"))?;
    zip.write_all(index_text.as_bytes()).map_err(|e| format!("写 index 失败：{e}"))?;
    if !opts.game_body {
        zip.start_file("使用说明.txt", opt).map_err(|e| format!("写说明失败：{e}"))?;
        zip.write_all(RESOURCE_GUIDE.as_bytes()).map_err(|e| format!("写说明失败：{e}"))?;
    }

    let mut copy_buf = vec![0u8; OVERRIDE_COPY_BUF];
    for (rel, src, size) in &over {
        prog.ensure_not_cancelled()?;
        zip.start_file(format!("overrides/{rel}"), opt)
            .map_err(|e| format!("写 {rel} 失败：{e}"))?;
        copy_override_streaming(src, *size, rel, &mut zip, &mut copy_buf, prog)?;
        prog.files_done.fetch_add(1, Ordering::Relaxed);
    }
    zip.finish().map_err(|e| format!("收尾失败：{e}"))?;

    if outer {
        // 内层 .mrpack 已经写完，再把它和 Glaze.exe 一起装进外层 zip
        let exe = launcher_path.clone().unwrap_or_default();
        if prog.cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        prog.set_label("正在打包 Glaze.exe…");
        let pack_bytes = tmp.writer().metadata().map_err(|e| e.to_string())?.len();
        prog.bytes_total.fetch_add(pack_bytes, Ordering::Relaxed);

        let mut wrapped = ExportTemp::create(&final_path)?;
        let mut wz = ZipWriter::new(wrapped.writer());
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        wz.start_file(format!("{pack_name}.mrpack"), stored)
            .map_err(|e| format!("写内层整合包失败：{e}"))?;
        {
            use std::io::{Read, Seek};
            let src = tmp.writer();
            src.rewind().map_err(|e| format!("定位内层整合包失败：{e}"))?;
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = src.read(&mut buf).map_err(|e| format!("读内层整合包失败：{e}"))?;
                if n == 0 {
                    break;
                }
                wz.write_all(&buf[..n]).map_err(|e| format!("写内层整合包失败：{e}"))?;
                prog.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
            }
        }

        if prog.cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        wz.start_file("Glaze.exe", stored).map_err(|e| format!("写 Glaze.exe 失败：{e}"))?;
        let bytes = std::fs::read(&exe).map_err(|e| format!("读 Glaze.exe 失败：{e}"))?;
        wz.write_all(&bytes).map_err(|e| format!("写 Glaze.exe 失败：{e}"))?;
        prog.bytes_done.fetch_add(launcher_size, Ordering::Relaxed);
        prog.files_done.fetch_add(1, Ordering::Relaxed);

        wz.start_file("使用说明.txt", opt).map_err(|e| format!("写说明失败：{e}"))?;
        let guide = if opts.game_body {
            format!("可直接将此 ZIP 拖入 Glaze 导入整合包。也可解压后运行 Glaze.exe，在「资源下载」中选择「导入整合包」，打开 {pack_name}.mrpack。\n")
        } else {
            format!("请先解压外层 ZIP，找到 {pack_name}.mrpack。\n{RESOURCE_GUIDE}")
        };
        wz.write_all(guide.as_bytes()).map_err(|e| format!("写说明失败：{e}"))?;
        prog.files_done.fetch_add(1, Ordering::Relaxed);

        wz.finish().map_err(|e| format!("收尾失败：{e}"))?;
        prog.ensure_not_cancelled()?;
        wrapped.publish(&final_path)?;
    } else {
        prog.ensure_not_cancelled()?;
        tmp.publish(&final_path)?;
    }

    let bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    prog.set_label("导出完成");
    Ok(Report {
        path: final_path,
        files: index.files.len(),
        bundled: over.len(),
        bytes,
    })
}

/// 打包结果的 zip 内条目名（测试用）
#[cfg(test)]
pub fn list_zip(path: &Path) -> Result<Vec<String>, String> {
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut z = ZipArchive::new(f).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for i in 0..z.len() {
        if let Ok(e) = z.by_index(i) {
            out.push(e.name().to_string());
        }
    }
    Ok(out)
}

fn ua_of(mf: &manifest::InstallManifest) -> String {
    let _ = mf;
    let cfg = settings::Settings::load();
    if cfg.modrinth_ua.trim().is_empty() {
        crate::USER_AGENT.to_string()
    } else {
        cfg.modrinth_ua.trim().to_string()
    }
}

fn plain_paths(dir: &Path, exts: &[&str]) -> Result<Vec<ExportFile>, String> {
    let mut out = Vec::new();
    collect_sources(dir, dir, exts, true, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn selected_packs(dir: &Path, only: Option<&[String]>) -> Result<Vec<ExportFile>, String> {
    let mut files = plain_paths(dir, &["zip"])?;
    if let Some(names) = only {
        for name in names {
            if !files.iter().any(|(found, _, _)| found == name) {
                return Err(format!("已选文件不存在：{}", dir.join(name).display()));
            }
        }
        files.retain(|(name, _, _)| want(only, name));
    }
    Ok(files)
}

/// `only` 为 None 表示全选；Some 时按文件名过滤
fn want(only: Option<&[String]>, name: &str) -> bool {
    match only {
        None => true,
        Some(list) => list.iter().any(|n| n == name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::manifest::{InstallManifest, LoaderInfo};

    fn temp_dir(tag: &str) -> PathBuf {
        crate::util::temp_test_dir(&format!("export-{tag}"))
    }

    fn touch(p: &Path, bytes: usize) {
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(p, vec![7u8; bytes]).unwrap();
    }

    fn fake_instance(root: &Path) -> InstallManifest {
        touch(&root.join("mods/sodium.jar"), 2048);
        touch(&root.join("mods/hand-made.jar"), 1024);
        touch(&root.join("resourcepacks/中式.zip"), 512);
        touch(&root.join("shaderpacks/photon.zip"), 256);
        touch(&root.join("shaderpacks/photon.txt"), 32);
        touch(&root.join("config/iris.properties"), 64);
        touch(&root.join("options.txt"), 128);
        touch(&root.join("saves/世界/level.dat"), 4096);
        touch(&root.join("screenshots/a.png"), 1024);
        touch(&root.join("schematics/a.schem"), 256);
        touch(&root.join("servers.dat"), 64);
        InstallManifest {
            schema: 1,
            source: "modpack".into(),
            loader: Some(LoaderInfo { kind: "fabric".into(), version: "0.20.1".into() }),
            mc_version: "26.3".into(),
            pack_name: "新春".into(),
            pack_version: "1.0.0".into(),
            ..Default::default()
        }
    }

    fn opts(out: PathBuf) -> Options {
        Options {
            name: "新春".into(),
            version: "1.0.0".into(),
            summary: String::new(),
            game_body: true,
            game_options: true,
            game_personal: false,
            mods: true,
            mod_cfg: true,
            packs: true,
            pack_only: None,
            pack_cfg: false,
            shaders: true,
            shader_cfg: true,
            shader_only: None,
            screenshots: false,
            schematics: false,
            saves: true,
            servers: true,
            launcher: false,
            bundle: true,
            out,
        }
    }

    #[test]
    fn vanilla_export_with_empty_client_version_roundtrip() {
        let root = temp_dir("vanilla-export-metadata");
        let dir = root.join("renamed-instance");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("renamed-instance.json"), r#"{"id":"1.21.1","clientVersion":"","inheritsFrom":null,"libraries":[]}"#).unwrap();
        let settings = b"renderDistance:8\n";
        std::fs::write(dir.join("options.txt"), settings).unwrap();
        let manifest = InstallManifest { source: "vanilla".into(), base_id: "1.21.1".into(), ..Default::default() };
        assert_eq!(game_meta(&dir, &InstallManifest::default()).0, "1.21.1");
        assert_eq!(game_meta(&dir, &manifest).0, "1.21.1");
        let mut options = opts(root.join("pack.mrpack"));
        options.mods = false;
        options.packs = false;
        options.shaders = false;
        options.saves = false;
        options.servers = false;
        options.mod_cfg = false;
        options.shader_cfg = false;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let report = rt.block_on(run_at(&dir, &manifest, &options, &net::Progress::default())).unwrap();
        assert_eq!(mc::modpack::exported_minecraft_version(&report.path, &root.join("cache")).unwrap(), "1.21.1");
        let mut zip = ZipArchive::new(std::fs::File::open(&report.path).unwrap()).unwrap();
        let mut restored = Vec::new();
        std::io::Read::read_to_end(&mut zip.by_name("overrides/options.txt").unwrap(), &mut restored).unwrap();
        assert_eq!(restored.as_slice(), &settings[..]);
        drop(zip);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn loader_is_read_from_exact_coordinate() {
        // 1.20.1 Forge 实例的 libraries：同组里排在前面的 accesstransformers 不能被当成加载器
        let libs: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
                {"name":"net.minecraftforge:accesstransformers:8.0.4"},
                {"name":"net.minecraftforge:mergetool:1.1.5:api"},
                {"name":"cpw.mods:securejarhandler:2.1.10"},
                {"name":"net.minecraftforge:forge:1.20.1-47.3.33:universal"}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            loader_from_libraries(&libs),
            Some(("forge".to_string(), "47.3.33".to_string()))
        );

        let neo: Vec<serde_json::Value> =
            serde_json::from_str(r#"[{"name":"net.neoforged:neoforge:21.1.80"}]"#).unwrap();
        assert_eq!(
            loader_from_libraries(&neo),
            Some(("neoforge".to_string(), "21.1.80".to_string()))
        );

        // 真实世界的 1.20.1 Forge 实例：json 里没有 `net.minecraftforge:forge`，
        // 只有 fmlloader / fmlearlydisplay，必须还能认出 Forge 与版本
        let forge_modern: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
                {"name":"net.minecraftforge:accesstransformers:8.0.4"},
                {"name":"net.minecraftforge:fmlloader:1.20.1-47.3.33"},
                {"name":"net.minecraftforge:fmlearlydisplay:1.20.1-47.3.33"},
                {"name":"net.minecraftforge:JarJarSelector:0.3.19"}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            loader_from_libraries(&forge_modern),
            Some(("forge".to_string(), "47.3.33".to_string()))
        );

        let neo_modern: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"name":"net.neoforged:fmlloader:1.20.1-47.1.106"},{"name":"net.neoforged:bootstraplauncher:1.1.2"}]"#,
        )
        .unwrap();
        assert_eq!(
            loader_from_libraries(&neo_modern),
            Some(("neoforge".to_string(), "47.1.106".to_string()))
        );

        let fabric: Vec<serde_json::Value> =
            serde_json::from_str(r#"[{"name":"net.fabricmc:fabric-loader:0.15.11"}]"#).unwrap();
        assert_eq!(
            loader_from_libraries(&fabric),
            Some(("fabric".to_string(), "0.15.11".to_string()))
        );
    }

    #[test]
    fn missing_selected_pack_and_invalid_directory_keep_destination() {
        let root = temp_dir("sources");
        let mf = fake_instance(&root);
        let out = root.join("pack.mrpack");
        std::fs::write(&out, b"original").unwrap();
        let mut options = opts(out.clone());
        options.pack_only = Some(vec!["中式.zip".into()]);
        let prog = net::Progress::default();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        std::fs::remove_file(root.join("resourcepacks/中式.zip")).unwrap();
        let result = rt.block_on(run_at(&root, &mf, &options, &prog));
        assert!(result.err().unwrap().contains("中式.zip"));
        assert_eq!(std::fs::read(&out).unwrap(), b"original");
        options.packs = false;
        std::fs::remove_file(root.join("options.txt")).unwrap();
        let result = rt.block_on(run_at(&root, &mf, &options, &prog));
        assert!(result.unwrap_err().contains("options.txt"));
        assert_eq!(std::fs::read(&out).unwrap(), b"original");
        options.game_options = false;
        let saves = root.join("saves");
        std::fs::rename(&saves, root.join("moved")).unwrap();
        std::fs::write(&saves, b"invalid").unwrap();
        let result = rt.block_on(run_at(&root, &mf, &options, &prog));
        assert!(result.err().unwrap().contains("saves"));
        assert_eq!(std::fs::read(&out).unwrap(), b"original");
        std::fs::remove_file(saves).unwrap();
        rt.block_on(run_at(&root, &mf, &options, &prog)).unwrap();
        assert!(!list_zip(&out).unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn locked_world_file_aborts_export_and_keeps_destination() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = temp_dir("locked-world");
        let mf = fake_instance(&root);
        let out = root.join("pack.mrpack");
        std::fs::write(&out, b"original").unwrap();
        let lock = std::fs::File::options().read(true).share_mode(0)
            .open(root.join("saves/世界/level.dat")).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let result = rt.block_on(run_at(&root, &mf, &opts(out.clone()), &net::Progress::default()));
        assert!(result.err().unwrap().contains("level.dat"));
        assert_eq!(std::fs::read(&out).unwrap(), b"original");
        assert!(!std::fs::read_dir(&root).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".part")));
        drop(lock);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bundled_export_contains_index_and_overrides() {
        let root = temp_dir("bundled");
        let mf = fake_instance(&root);
        let out = root.join("out/pack.mrpack");
        let prog = net::Progress::new("test");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let rep = rt.block_on(run_at(&root, &mf, &opts(out.clone()), &prog)).unwrap();

        assert!(rep.path.is_file());
        assert_eq!(rep.files, 0, "bundle 模式不应有任何下载型文件");
        let names = list_zip(&rep.path).unwrap();
        assert!(names.contains(&"modrinth.index.json".to_string()));
        assert!(names.contains(&"overrides/mods/sodium.jar".to_string()));
        assert!(names.contains(&"overrides/mods/hand-made.jar".to_string()));
        assert!(names.contains(&"overrides/resourcepacks/中式.zip".to_string()));
        assert!(names.contains(&"overrides/shaderpacks/photon.zip".to_string()));
        assert!(names.contains(&"overrides/shaderpacks/photon.txt".to_string()));
        assert!(names.contains(&"overrides/config/iris.properties".to_string()));
        assert!(names.contains(&"overrides/options.txt".to_string()));
        assert!(names.contains(&"overrides/servers.dat".to_string()));
        assert!(names.contains(&"overrides/saves/世界/level.dat".to_string()));
        // 没勾的两项不能出现
        assert!(!names.contains(&"overrides/screenshots/a.png".to_string()));
        assert!(!names.contains(&"overrides/schematics/a.schem".to_string()));

        // index 里的依赖与包信息
        let f = std::fs::File::open(&rep.path).unwrap();
        let mut z = ZipArchive::new(f).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut z.by_name("modrinth.index.json").unwrap(), &mut text).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["formatVersion"], 1);
        assert_eq!(v["game"], "minecraft");
        assert_eq!(v["versionId"], "1.0.0");
        assert_eq!(v["name"], "新春");
        assert_eq!(v["dependencies"]["minecraft"], "26.3");
        assert_eq!(v["dependencies"]["fabric-loader"], "0.20.1");
        assert_eq!(v["files"].as_array().unwrap().len(), 0);
        assert_eq!(mc::modpack::exported_minecraft_version(&rep.path, &root.join("cache")).unwrap(), "26.3");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resources_only_bundles_selected_files_and_explains_manual_extraction() {
        use std::io::{Cursor, Read};
        let root = temp_dir("manual");
        fake_instance(&root);
        touch(&root.join("shaderpacks/other.zip"), 10);
        touch(&root.join("shaderpacks/other.txt"), 10);
        touch(&root.join("shaderpacks/photon.zip.txt"), 10);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for launcher in [false, true] {
            let mut options = opts(root.join("manual.mrpack"));
            options.game_body = false;
            options.launcher = launcher;
            options.bundle = false;
            options.saves = false;
            options.shader_only = Some(vec!["photon.zip".into()]);
            let report = rt.block_on(run_at(&root, &InstallManifest::default(), &options, &net::Progress::default())).unwrap();
            assert_eq!(report.files, 0);
            let error = mc::modpack::exported_minecraft_version(&report.path, &root.join("cache")).unwrap_err();
            assert!(error.contains("手动解压") && error.contains("overrides"), "{error}");
            let bytes = if launcher {
                let mut outer = ZipArchive::new(std::fs::File::open(&report.path).unwrap()).unwrap();
                let mut guide = String::new();
                outer.by_name("使用说明.txt").unwrap().read_to_string(&mut guide).unwrap();
                assert!(guide.contains("仅供手动解压") && !guide.contains("拖入"));
                let mut bytes = Vec::new();
                outer.by_name("manual.mrpack").unwrap().read_to_end(&mut bytes).unwrap();
                bytes
            } else {
                std::fs::read(&report.path).unwrap()
            };
            let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
            let mut guide = String::new();
            zip.by_name("使用说明.txt").unwrap().read_to_string(&mut guide).unwrap();
            assert_eq!(guide, RESOURCE_GUIDE);
            assert_eq!(zip.by_name("overrides/mods/sodium.jar").unwrap().size(), 2048);
            for name in ["photon.zip", "photon.txt", "photon.zip.txt"] {
                assert!(zip.by_name(&format!("overrides/shaderpacks/{name}")).is_ok());
            }
            assert!(!zip.file_names().any(|n| n.contains("other.") || n.starts_with("overrides/saves/")));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn export_refuses_unknown_game_version_or_empty_resources_before_publish() {
        let root = temp_dir("unknown-game");
        let out = root.join("pack.mrpack");
        std::fs::write(&out, b"keep").unwrap();
        let mut options = opts(out.clone());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let export = |o: &Options| rt.block_on(run_at(&root, &InstallManifest::default(), o, &net::Progress::default()));
        assert!(export(&options).unwrap_err().contains("Minecraft"));
        options.game_body = false;
        options.servers = false;
        options.game_options = false;
        assert!(export(&options).unwrap_err().contains("没有可打包"));
        assert_eq!(std::fs::read(out).unwrap(), b"keep");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unchecked_groups_are_skipped() {
        let root = temp_dir("skip");
        let mf = fake_instance(&root);
        let out = root.join("pack.mrpack");
        let mut o = opts(out.clone());
        o.packs = false;
        o.shaders = false;
        o.shader_cfg = false;
        o.saves = false;
        o.game_body = false;
        let prog = net::Progress::new("test");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(run_at(&root, &mf, &o, &prog)).unwrap();
        let names = list_zip(&out).unwrap();
        for name in &names {
            assert!(!name.contains("resourcepacks"), "资源包不该进包：{name}");
            assert!(!name.contains("shaderpacks"), "光影包不该进包：{name}");
            assert!(!name.contains("saves/"), "存档不该进包：{name}");
        }
        let f = std::fs::File::open(&out).unwrap();
        let mut z = ZipArchive::new(f).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut z.by_name("modrinth.index.json").unwrap(), &mut text).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(v["dependencies"].as_object().map(|m| m.is_empty()).unwrap_or(true), "不勾游戏本体就不该写 dependencies");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn export_temp_cleanup_preserves_replacement() {
        let root = temp_dir("replacement");
        let dest = root.join("pack.zip");
        let tmp = ExportTemp::create(&dest).unwrap();
        let path = tmp.path.clone();
        std::fs::rename(&path, root.join("moved")).unwrap();
        std::fs::write(&path, b"external").unwrap();
        assert!(tmp.publish(&dest).is_err());
        assert!(!dest.exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"external");
        let other = ExportTemp::create(&dest).unwrap();
        let owned = other.path.clone();
        drop(other);
        assert!(!owned.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_flag_wraps_zip_with_exe_and_mrpack() {
        let root = temp_dir("launcher");
        let mf = fake_instance(&root);
        for file in ["pack.part", "pack.zip.part"] {
            std::fs::write(root.join(file), b"keep").unwrap();
        }
        let out = root.join("pack.mrpack");
        let mut o = opts(out.clone());
        o.launcher = true;
        let prog = net::Progress::new("test");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let rep = rt.block_on(run_at(&root, &mf, &o, &prog)).unwrap();
        assert_eq!(rep.path.extension().and_then(|e| e.to_str()), Some("zip"), "带启动器时应输出 zip");
        for file in ["pack.part", "pack.zip.part"] {
            assert_eq!(std::fs::read(root.join(file)).unwrap(), b"keep");
        }
        let names = list_zip(&rep.path).unwrap();
        assert!(names.contains(&"Glaze.exe".to_string()), "外层应带 Glaze.exe");
        assert!(names.contains(&"使用说明.txt".to_string()), "外层应带使用说明");
        assert!(names.contains(&"pack.mrpack".to_string()), "外层应套一层正式 mrpack");
        // 内层 mrpack 还是标准的：index + overrides
        let mut zf = std::fs::File::open(&rep.path).unwrap();
        let mut z = zip::ZipArchive::new(&mut zf).unwrap();
        let nested = {
            use std::io::Read;
            let mut e = z.by_name("pack.mrpack").unwrap();
            let mut buf = Vec::new();
            e.read_to_end(&mut buf).unwrap();
            buf
        };
        let mut inner = zip::ZipArchive::new(std::io::Cursor::new(nested)).unwrap();
        assert!(inner.by_name("modrinth.index.json").is_ok());
        assert_eq!(mc::modpack::exported_minecraft_version(&rep.path, &root.join("cache")).unwrap(), "26.3");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真机自检：拿本机已装实例真导一次（`cargo test --release real_instance_export -- --ignored --nocapture`）
    #[test]
    #[ignore]
    fn real_instance_export() {
        // 测试进程的 exe 不在 Glaze 目录里，先指到真启动器目录，配置（游戏根、实例列表）才对得上
        let root = std::env::var("GLAZE_ROOT").unwrap_or_else(|_| "D:/Glaze".into());
        std::env::set_var("GLAZE_ROOT", &root);
        crate::paths::init();
        let id = std::env::var("GLAZE_EXPORT_ID").unwrap_or_else(|_| "catkingdom".into());
        let cfg = settings::Settings::load();
        if let Some(r) = cfg.game_roots.iter().find(|r| r.id == cfg.active_root) {
            crate::paths::set_game_root(&r.path);
        }
        let dir = instance_dir(&id);
        eprintln!(
            "[real] root={} cfg_path={} active_root={} game_dir={} dir={} exists={}",
            crate::paths::root().display(),
            cfg.config_path.display(),
            cfg.active_root,
            crate::paths::game_dir().display(),
            dir.display(),
            dir.is_dir()
        );
        let mf = manifest::load(&id).unwrap_or_default();
        let sv = survey_at(&dir, &mf);
        let out = PathBuf::from(
            std::env::var("GLAZE_EXPORT_OUT").unwrap_or_else(|_| format!("D:/Projects/Glaze_Dev/Temp/{id}.mrpack")),
        );
        let o = Options {
            name: if sv.pack_name.trim().is_empty() { id.clone() } else { sv.pack_name.clone() },
            version: "1.0.0".into(),
            summary: String::new(),
            game_body: true,
            game_options: sv.has_options,
            game_personal: sv.has_personal,
            mods: true,
            mod_cfg: sv.has_config,
            packs: true,
            pack_only: None,
            pack_cfg: false,
            shaders: true,
            shader_cfg: true,
            shader_only: None,
            screenshots: sv.has_options,
            schematics: true,
            saves: true,
            servers: sv.has_servers,
            launcher: true,
            bundle: false,
            out: out.clone(),
        };
        let prog = net::Progress::new("真机导出");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let rep = rt.block_on(run_at(&dir, &mf, &o, &prog)).unwrap();
        eprintln!(
            "[real] dir={} out={} files={} bundled={} bytes={}",
            dir.display(),
            rep.path.display(),
            rep.files,
            rep.bundled,
            rep.bytes
        );
        for n in list_zip(&rep.path).unwrap() {
            eprintln!("[real] entry {n}");
        }
    }

    #[test]
    fn empty_selection_is_rejected() {
        let root = temp_dir("empty");
        let mf = fake_instance(&root);
        let mut o = opts(root.join("pack.mrpack"));
        o.game_body = false;
        o.game_options = false;
        o.mods = false;
        o.mod_cfg = false;
        o.packs = false;
        o.shaders = false;
        o.shader_cfg = false;
        o.saves = false;
        o.servers = false;
        let prog = net::Progress::new("test");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt.block_on(run_at(&root, &mf, &o, &prog)).unwrap_err();
        assert!(err.contains("什么都没选"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn streaming_override_export_preserves_multi_chunk_content_and_progress() {
        use std::io::Read;
        let root = temp_dir("stream-multi-chunk");
        let payload: Vec<u8> = (0..(OVERRIDE_COPY_BUF * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let cfg_file = root.join("config/multi.bin");
        std::fs::create_dir_all(cfg_file.parent().unwrap()).unwrap();
        std::fs::write(&cfg_file, &payload).unwrap();

        let mf = InstallManifest {
            schema: 1,
            mc_version: "1.21.4".into(),
            ..Default::default()
        };
        let out = root.join("stream.mrpack");
        let mut o = opts(out.clone());
        o.game_options = false;
        o.mods = false;
        o.packs = false;
        o.shaders = false;
        o.shader_cfg = false;
        o.saves = false;
        o.servers = false;
        o.mod_cfg = true;

        let prog = net::Progress::new("stream-test");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let rep = rt.block_on(run_at(&root, &mf, &o, &prog)).unwrap();

        assert_eq!(rep.bundled, 1);
        assert_eq!(prog.bytes_done.load(Ordering::Relaxed), payload.len() as u64);
        assert_eq!(prog.files_done.load(Ordering::Relaxed), 1);

        let mut z = ZipArchive::new(std::fs::File::open(&rep.path).unwrap()).unwrap();
        let mut entry = z.by_name("overrides/config/multi.bin").unwrap();
        assert_eq!(entry.size(), payload.len() as u64);
        let mut got = Vec::new();
        entry.read_to_end(&mut got).unwrap();
        assert_eq!(got, payload);
        assert_eq!(std::fs::read(&cfg_file).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn streaming_override_copy_checks_size_and_cancel_with_rollback() {
        use std::io::Read;

        // 1. 大小不一致（流短于或长于预期）必须报错
        let prog = net::Progress::new("size-check");
        let mut out_buf = Vec::new();
        let mut copy_buf = [0u8; 16];
        let mut short_reader = std::io::Cursor::new(b"hello".to_vec());
        let err = copy_stream_exact(
            &mut short_reader,
            10,
            Path::new("demo.txt"),
            "config/demo.txt",
            &mut out_buf,
            &mut copy_buf,
            &prog,
        )
        .unwrap_err();
        assert!(err.contains("大小发生变化"), "{err}");

        let mut long_reader = std::io::Cursor::new(b"0123456789abcdef".to_vec());
        out_buf.clear();
        let err = copy_stream_exact(
            &mut long_reader,
            8,
            Path::new("demo.txt"),
            "config/demo.txt",
            &mut out_buf,
            &mut copy_buf,
            &prog,
        )
        .unwrap_err();
        assert!(err.contains("大小发生变化"), "{err}");

        // 2. 流式拷贝中途取消立即中止
        struct CancelAfterFirstRead {
            data: Vec<u8>,
            pos: usize,
            cancel: std::sync::Arc<AtomicBool>,
        }
        impl Read for CancelAfterFirstRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let remain = &self.data[self.pos..];
                let n = remain.len().min(buf.len());
                buf[..n].copy_from_slice(&remain[..n]);
                self.pos += n;
                if self.pos > 0 {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                Ok(n)
            }
        }
        let prog_cancel = net::Progress::new("cancel-mid");
        let mut cancel_reader = CancelAfterFirstRead {
            data: vec![9u8; 40],
            pos: 0,
            cancel: prog_cancel.cancel.clone(),
        };
        out_buf.clear();
        let err = copy_stream_exact(
            &mut cancel_reader,
            40,
            Path::new("demo.bin"),
            "config/demo.bin",
            &mut out_buf,
            &mut copy_buf,
            &prog_cancel,
        )
        .unwrap_err();
        assert_eq!(err, "已取消");
        assert_eq!(out_buf.len(), 16);

        // 3. 导出取消时保留原目标文件且不残留 .part 临时文件
        let root = temp_dir("stream-cancel-rollback");
        let mf = fake_instance(&root);
        let dest = root.join("pack.mrpack");
        std::fs::write(&dest, b"keep-original").unwrap();
        let prog_run = net::Progress::new("cancel-run");
        prog_run.cancel.store(true, Ordering::Relaxed);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt.block_on(run_at(&root, &mf, &opts(dest.clone()), &prog_run)).unwrap_err();
        assert_eq!(err, "已取消");
        assert_eq!(std::fs::read(&dest).unwrap(), b"keep-original");
        assert!(!std::fs::read_dir(&root)
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".part")));
        let _ = std::fs::remove_dir_all(&root);
    }
}
