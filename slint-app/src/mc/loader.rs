//! 加载器安装（阶段 2）
//!
//! 两条完全不同的管道：
//! - Fabric / Quilt：从 meta 服务取 `profile/json`，把 `id` 改成实例名、`inheritsFrom` 指向原版，
//!   落盘为 `versions/<实例>/<实例>.json`，再按 library 列表把库下到共享 `libraries/`。
//! - Forge：按 0.3 方案 B（根目录装再搬）。installer 期望一个“像 .minecraft”的目录，产物直接落在
//!   游戏根的 `versions/` 与 `libraries/`；装完把 `versions/<mc>-forge_<ver>` 搬成实例名、改 json 的 `id`，
//!   期间临时改动的 `launcher_profiles.json` 由 `ProfileGuard` 还原。
//!
//! 两条管道最后都走 `finalize_instance`：把原版 json 内联进实例 json、去掉 `inheritsFrom`
//! （对齐 PCL 的合并安装，装完只剩 `<原版>-<加载器>` 一个目录）。只有底座是本次顺带装的、
//! 且没有别的实例还依赖它时，才会连底座目录一起删掉。

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};
use crate::report::Emitter;

use super::install;
use super::manifest;
use super::model::{rules_allow, Library, VersionJson};
use crate::net::{self, DlTask, Mirror, Progress};
use crate::paths;
use crate::settings::Settings;

const FORGE_METADATA: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml";
const FORGE_PROMOTIONS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const FABRIC_META: &str = "https://meta.fabricmc.net/v2/versions/loader";
const QUILT_META: &str = "https://meta.quiltmc.org/v3/versions/loader";
const NEOFORGE_MAVEN: &str = "https://maven.neoforged.net/releases/net/neoforged";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Forge,
    NeoForge,
    Fabric,
    Quilt,
}

impl Kind {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "forge" => Some(Kind::Forge),
            "neoforge" | "neo" => Some(Kind::NeoForge),
            "fabric" => Some(Kind::Fabric),
            "quilt" => Some(Kind::Quilt),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Kind::Forge => "forge",
            Kind::NeoForge => "neoforge",
            Kind::Fabric => "fabric",
            Kind::Quilt => "quilt",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Kind::Forge => "Forge",
            Kind::NeoForge => "NeoForge",
            Kind::Fabric => "Fabric",
            Kind::Quilt => "Quilt",
        }
    }

    /// Forge / NeoForge 共用 installer 管道
    pub fn is_forgelike(&self) -> bool {
        matches!(self, Kind::Forge | Kind::NeoForge)
    }
}

/// 默认实例名：`1.20.1-Forge_47.4.29`
pub fn default_name(mc: &str, kind: Kind, ver: &str) -> String {
    format!("{mc}-{}_{ver}", kind.label())
}

#[derive(serde::Serialize, Clone)]
pub struct LoaderReport {
    pub name: String,
    pub loader: String,
    pub version: String,
    pub mc: String,
}

// ---------------------------------------------------------------- 版本列表

#[derive(Deserialize)]
struct LoaderEntry {
    loader: LoaderVersion,
}

#[derive(Deserialize)]
struct LoaderVersion {
    version: String,
    #[serde(default)]
    stable: Option<bool>,
}

#[derive(Deserialize)]
struct Promotions {
    #[serde(default)]
    promos: HashMap<String, String>,
}

/// 「数字段」比较，`47.10.1` > `47.4.29`
fn ver_key(s: &str) -> Vec<u64> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

fn cmp_ver_desc(a: &str, b: &str) -> std::cmp::Ordering {
    ver_key(b).cmp(&ver_key(a))
}

/// 从 Forge 的 maven-metadata.xml 里挑出属于某个原版的加载器版本（新的在前）
fn parse_forge_metadata(xml: &str, mc: &str) -> Vec<String> {
    let prefix = format!("{mc}-");
    let mut out: Vec<String> = Vec::new();
    for chunk in xml.split("<version>").skip(1) {
        let Some(end) = chunk.find("</version>") else { continue };
        let full = chunk[..end].trim();
        let Some(rest) = full.strip_prefix(&prefix) else { continue };
        let starts_digit = rest.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if rest.is_empty() || !starts_digit {
            continue;
        }
        if !out.iter().any(|v| v == rest) {
            out.push(rest.to_string());
        }
    }
    out.sort_by(|a, b| cmp_ver_desc(a, b));
    out
}

// ---------------------------------------------------------------- 元数据缓存
// Forge / NeoForge 的 maven-metadata.xml 动辄几十上百 KB，Fabric 列表 20 KB，Quilt 那个 900 KB 还不压缩，
// 每次打开装加载器弹窗都重下一遍太亏。这里落一份磁盘缓存，镜像与官方地址并发竞速，谁先回来用谁。

/// maven-metadata.xml 的缓存有效期（加载器正式版发布频率低）
const META_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Fabric / Quilt 的「某个原版可用加载器」列表更新快，缓存短一些
const PROFILE_TTL: Duration = Duration::from_secs(60 * 60);
/// 单个元数据请求的超时（不跟客户端那个 300s 全局超时走，网络烂时别干等）
const META_TIMEOUT: Duration = Duration::from_secs(12);

fn meta_cache_path(key: &str) -> PathBuf {
    paths::cache_dir().join("loader-meta").join(key)
}

/// 读缓存；第二个返回值表示是否还在有效期内
fn read_meta_cache(key: &str, ttl: Duration) -> Option<(String, bool)> {
    let path = meta_cache_path(key);
    let text = std::fs::read_to_string(&path).ok()?;
    let fresh = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|age| age < ttl)
        .unwrap_or(false);
    Some((text, fresh))
}

fn write_meta_cache(key: &str, text: &str) {
    let path = meta_cache_path(key);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, text);
}

async fn fetch_text(url: &str) -> Result<String, String> {
    let resp = net::client()
        .get(url)
        .timeout(META_TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.text().await.map_err(|e| e.to_string())
}

/// 国内高校的 BMCLAPI 静态镜像：与 bmclapi 的 maven 树同构，速度稳定。
/// （bmclapi 自己的下载节点是随机分配的，经常撞到挂掉的 sakura.sld.tw，一等就是十几秒）
const CN_LOADER_MIRRORS: [&str; 3] = [
    "https://mirrors.nyist.edu.cn/bmclapi",
    "https://mirror4.nyist.edu.cn/bmclapi",
    "https://mirror.sjtu.edu.cn/bmclapi",
];

/// BMCLAPI 的 Fabric 元数据代理（实测 0.25s / 21 KB，官方要 1.2s 起步）
const BMCLAPI_FABRIC_META: &str = "https://bmclapi2.bangbang93.com/fabric-meta";

/// 给加载器元数据地址配上一组国内候选（原创地址也保留，一起竞速）
fn cn_loader_candidates(url: &str) -> Vec<String> {
    // Forge / NeoForge 的 maven 树：三所高校镜像同步了 bmclapi 的 maven 目录
    if let Some(path) = url
        .strip_prefix("https://maven.minecraftforge.net")
        .or_else(|| url.strip_prefix("https://maven.neoforged.net/releases"))
    {
        return CN_LOADER_MIRRORS
            .iter()
            .map(|base| format!("{base}{path}"))
            .collect();
    }
    // Fabric：官方 meta 只有 bmclapi 代理（高校镜像没同步 fabric-meta）
    if let Some(path) = url.strip_prefix("https://meta.fabricmc.net") {
        return vec![format!("{BMCLAPI_FABRIC_META}{path}")];
    }
    // Quilt：bmclapi 与高校镜像都没有 quilt-meta，只能走官方
    Vec::new()
}

/// 镜像与官方同时打，取最先成功的那份；全挂再重来一轮
/// （BMCLAPI 的存储节点是随机分配的，撞到挂掉的节点重试一次多半就好了）
async fn get_text_via(mirror: &Mirror, url: &str) -> Result<String, String> {
    let mut urls = cn_loader_candidates(url);
    urls.extend(mirror.candidates(url));
    let mut seen: Vec<String> = Vec::new();
    urls.retain(|u| {
        if seen.contains(u) {
            false
        } else {
            seen.push(u.clone());
            true
        }
    });
    let mut errors: Vec<String> = Vec::new();
    for _round in 0..2 {
        if urls.len() == 1 {
            match fetch_text(&urls[0]).await {
                Ok(text) => return Ok(text),
                Err(e) => errors.push(format!("{} → {e}", urls[0])),
            }
            continue;
        }
        let mut racing = FuturesUnordered::new();
        for candidate in urls.clone() {
            racing.push(async move {
                let result = fetch_text(&candidate).await;
                (candidate, result)
            });
        }
        while let Some((candidate, result)) = racing.next().await {
            match result {
                Ok(text) => return Ok(text),
                Err(e) => errors.push(format!("{candidate} → {e}")),
            }
        }
    }
    Err(format!("请求失败 {url}：{}", errors.join("；")))
}

/// 取加载器元数据文本：缓存优先，失败时退回旧缓存
async fn meta_text(key: &str, ttl: Duration, mirror: &Mirror, url: &str) -> Result<String, String> {
    if let Some((text, fresh)) = read_meta_cache(key, ttl) {
        if fresh {
            return Ok(text);
        }
    }
    match get_text_via(mirror, url).await {
        Ok(text) => {
            write_meta_cache(key, &text);
            Ok(text)
        }
        Err(e) => match read_meta_cache(key, ttl) {
            Some((text, _)) => Ok(text),
            None => Err(e),
        },
    }
}

async fn forge_versions(mirror: &Mirror, mc: &str) -> Result<Vec<String>, String> {
    if let Ok(xml) = meta_text("forge-maven-metadata.xml", META_TTL, mirror, FORGE_METADATA).await {
        let list = parse_forge_metadata(&xml, mc);
        if !list.is_empty() {
            return Ok(list);
        }
    }
    // 兜底：promotions 只有 latest / recommended 两条
    let promos: Promotions = net::get_json(mirror, FORGE_PROMOTIONS).await?;
    let mut out = Vec::new();
    for key in ["latest", "recommended"] {
        if let Some(v) = promos.promos.get(&format!("{mc}-{key}")) {
            if !out.iter().any(|x: &String| x == v) {
                out.push(v.clone());
            }
        }
    }
    if out.is_empty() {
        return Err(format!("Forge 没有支持 {mc} 的版本"));
    }
    Ok(out)
}

async fn profile_versions(mirror: &Mirror, kind: Kind, mc: &str) -> Result<Vec<String>, String> {
    let base = match kind {
        Kind::Fabric => FABRIC_META,
        Kind::Quilt => QUILT_META,
        Kind::Forge | Kind::NeoForge => return Err(format!("{} 不用 profile 接口", kind.label())),
    };
    // 缓存按「加载器 + 原版号」分开：同一个原版反复切换类型就不用重下了
    let url = format!("{base}/{mc}");
    let key = format!("{}-loader-{mc}.json", kind.name());
    let text = meta_text(&key, PROFILE_TTL, mirror, &url).await?;
    let entries: Vec<LoaderEntry> =
        serde_json::from_str(&text).map_err(|e| format!("解析 {} 版本列表失败：{e}", kind.label()))?;
    let mut pairs: Vec<(String, bool)> = entries
        .into_iter()
        .map(|e| (e.loader.version, e.loader.stable.unwrap_or(false)))
        .collect();
    if pairs.is_empty() {
        return Err(format!("{} 没有支持 {mc} 的版本", kind.label()));
    }
    // 稳定版在前，同组内新版本在前
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_ver_desc(&a.0, &b.0)));
    Ok(pairs.into_iter().map(|(v, _)| v).collect())
}

/// NeoForge 的 maven 坐标与版本前缀。
///
/// - 1.20.1 走遗留包 `net/neoforged/forge`，版本号形如 `1.20.1-47.1.106`
/// - 1.20.2 起走 `net/neoforged/neoforge`，版本号直接是 `20.2.88` / `21.1.268` / `26.3.0.118`
///   （即「原版号去掉开头的 1.」；`1.21` 这种两段原版对应 `21.0.x`）
fn neoforge_package(mc: &str) -> (&'static str, String) {
    if mc == "1.20.1" {
        return ("forge", "1.20.1-".to_string());
    }
    let rest = mc.strip_prefix("1.").unwrap_or(mc);
    if rest.contains('.') {
        ("neoforge", format!("{rest}."))
    } else {
        ("neoforge", format!("{rest}.0."))
    }
}

fn parse_neoforge_metadata(xml: &str, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for chunk in xml.split("<version>").skip(1) {
        let Some(end) = chunk.find("</version>") else { continue };
        let full = chunk[..end].trim();
        let Some(rest) = full.strip_prefix(prefix) else { continue };
        let starts_digit = rest.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if rest.is_empty() || !starts_digit {
            continue;
        }
        // 前缀只是筛选用，存下来的必须是完整版本号：installer 地址里就是它
        // （现代版 `21.1.268`，遗留版 `1.20.1-47.1.106`）
        let value = full.to_string();
        if !out.iter().any(|v| v == &value) {
            out.push(value);
        }
    }
    out.sort_by(|a, b| cmp_ver_desc(a, b));
    out
}

async fn neoforge_versions(mirror: &Mirror, mc: &str) -> Result<Vec<String>, String> {
    let (package, prefix) = neoforge_package(mc);
    let url = format!("{NEOFORGE_MAVEN}/{package}/maven-metadata.xml");
    let key = format!("neoforge-{package}-metadata.xml");
    let xml = meta_text(&key, META_TTL, mirror, &url).await?;
    let list = parse_neoforge_metadata(&xml, &prefix);
    if list.is_empty() {
        return Err(format!("NeoForge 没有支持 {mc} 的版本"));
    }
    Ok(list)
}

/// 后台预热元数据：启动后顺手把 Forge / NeoForge 的 maven-metadata.xml 抓进缓存，
/// 之后打开「装加载器」弹窗就是秒出（这几个文件 70~210 KB，代价很小）
pub async fn prefetch_metadata(mirror: &Mirror) {
    let jobs: [(&str, &str); 3] = [
        ("forge-maven-metadata.xml", FORGE_METADATA),
        (
            "neoforge-neoforge-metadata.xml",
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml",
        ),
        (
            "neoforge-forge-metadata.xml",
            "https://maven.neoforged.net/releases/net/neoforged/forge/maven-metadata.xml",
        ),
    ];
    for (key, url) in jobs {
        if read_meta_cache(key, META_TTL).map(|(_, fresh)| fresh).unwrap_or(false) {
            continue;
        }
        let _ = meta_text(key, META_TTL, mirror, url).await;
    }
}

/// 某个原版可用的加载器版本（新 → 旧）
pub async fn versions(mirror: &Mirror, kind: Kind, mc: &str) -> Result<Vec<String>, String> {    let mc = mc.trim();
    if mc.is_empty() {
        return Err("缺少原版版本号".into());
    }
    match kind {
        Kind::Forge => forge_versions(mirror, mc).await,
        Kind::NeoForge => neoforge_versions(mirror, mc).await,
        _ => profile_versions(mirror, kind, mc).await,
    }
}

pub async fn latest(mirror: &Mirror, kind: Kind, mc: &str) -> Result<String, String> {
    versions(mirror, kind, mc)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| format!("{} 没有支持 {mc} 的版本", kind.label()))
}

// ---------------------------------------------------------------- 入口

/// 装一个加载器实例。`ver` 为空取最新；`name` 为空用默认名。
pub async fn install(
    app: Option<&Emitter>,
    settings: &Settings,
    kind: Kind,
    mc: &str,
    ver: &str,
    name: &str,
    prog: &Progress,
) -> Result<LoaderReport, String> {
    // 整段安装常驻上报：Forge / NeoForge 跑安装器那段没有任何 download_all 在跑，
    // 不常驻上报的话界面一条 progress 都收不到（进度条丝毫不动）。
    let _keep = prog.keep_reporting(app.cloned(), "install-progress");
    let mc = mc.trim();
    if mc.is_empty() {
        return Err("缺少原版版本号".into());
    }
    let mirror = Mirror::from_settings(settings);
    let ver = if ver.trim().is_empty() || ver.trim() == "latest" {
        latest(&mirror, kind, mc).await?
    } else {
        ver.trim().to_string()
    };
    let name = if name.trim().is_empty() {
        default_name(mc, kind, &ver)
    } else {
        name.trim().to_string()
    };
    install::validate_name(&name)?;
    if paths::versions_dir().join(&name).exists() {
        return Err(format!("已经有一个叫 {name} 的版本了"));
    }

    let fresh_base = ensure_vanilla(app, settings, mc, prog).await?;

    match kind {
        Kind::Forge | Kind::NeoForge => {
            install_forgelike(app, settings, kind, mc, &ver, &name, prog).await?
        }
        _ => install_profile(app, settings, kind, mc, &ver, &name, prog).await?,
    }
    finalize_instance(mc, &name, fresh_base)?;

    Ok(LoaderReport {
        name,
        loader: kind.label().to_string(),
        version: ver,
        mc: mc.to_string(),
    })
}

/// 原版 json 是 installer / 合并的前提；缺了就先按原 id 装一份原版。
///
/// 返回 true 表示这份底座是本次顺带装的（用户自己的原版目录不会被当成可删的底座）。
async fn ensure_vanilla(
    app: Option<&Emitter>,
    settings: &Settings,
    mc: &str,
    prog: &Progress,
) -> Result<bool, String> {
    let json = install::version_json_path(mc);
    let jar = paths::versions_dir().join(mc).join(format!("{mc}.jar"));
    let mut restored = false;
    if json.exists() && jar.exists() {
        // json 与 jar 在，但共享目录可能被清过（例如手动删了 .minecraft）：只补 json/jar
        // 是不够的，库和资源还缺着，装出来的实例一启动就 ClassNotFound。这里先做个完整性判断。
        if install::missing_files(mc) == 0 {
            return Ok(false);
        }
    } else {
        // 上次合并安装后删掉的底座，从缓存里恢复：json / jar 有缓存，libraries 与 assets 本该在共享目录
        let cache = vanilla_cache_dir(mc);
        let cached_json = cache.join(format!("{mc}.json"));
        let cached_jar = cache.join(format!("{mc}.jar"));
        let dir = paths::versions_dir().join(mc);
        if cached_json.exists() && cached_jar.exists() {
            prog.set_label(&format!("恢复原版 {mc}"));
            std::fs::create_dir_all(&dir).map_err(|e| format!("创建原版目录失败：{e}"))?;
            std::fs::copy(&cached_json, &json).map_err(|e| format!("还原原版 json 失败：{e}"))?;
            std::fs::copy(&cached_jar, &jar).map_err(|e| format!("还原原版 jar 失败：{e}"))?;
            restored = true;
        }
    }

    // 库 / 资源缺了就按原版完整装一遍（已存在的文件会被 sha1 校验后跳过，不会重下）
    if json.exists() && jar.exists() {
        if install::missing_files(mc) == 0 {
            return Ok(restored);
        }
        prog.set_label(&format!("补齐原版 {mc} 的依赖库与资源"));
        install::install(app, settings, mc, mc, prog).await?;
        let _ = write_vanilla_cache(mc);
        return Ok(true);
    }

    prog.set_label(&format!("先安装原版 {mc}"));
    install::install(app, settings, mc, mc, prog).await?;
    if !json.exists() {
        return Err(format!("原版 {mc} 的 json 仍不存在，加载器无法安装"));
    }
    let _ = write_vanilla_cache(mc);
    Ok(true)
}

fn vanilla_cache_dir(mc: &str) -> PathBuf {
    paths::cache_dir().join("vanilla").join(mc)
}

/// 把底座的原版 json 与客户端 jar 留一份在缓存里（失败不影响安装）
fn write_vanilla_cache(mc: &str) -> Option<()> {
    let dir = vanilla_cache_dir(mc);
    std::fs::create_dir_all(&dir).ok()?;
    let src_dir = paths::versions_dir().join(mc);
    std::fs::copy(src_dir.join(format!("{mc}.json")), dir.join(format!("{mc}.json"))).ok()?;
    std::fs::copy(src_dir.join(format!("{mc}.jar")), dir.join(format!("{mc}.jar"))).ok()?;
    Some(())
}


// ---------------------------------------------------------------- 客户端 jar

/// 把原版客户端 jar 复制进实例目录，命名成 `<实例名>.jar`。
///
/// Forge 1.20.1 的 bootstrap 用 `ignoreList` 里的 `${version_name}.jar` 把游戏本体排除在
/// 自动生成的模块之外；如果 classpath 里还是 `1.20.1.jar`，同一个包会以 `_1._20._1` 和
/// `minecraft` 两个模块出现，启动直接撞 `module.ResolutionException`。PCL 的实例也是这个结构。
fn copy_client_jar(name: &str, mc: &str) -> Result<manifest::ManifestFile, String> {
    let src = paths::versions_dir().join(mc).join(format!("{mc}.jar"));
    let dst = paths::versions_dir().join(name).join(format!("{name}.jar"));
    if !src.exists() {
        return Err(format!("原版客户端 jar 不存在：{}", src.display()));
    }
    if !dst.exists() {
        std::fs::copy(&src, &dst).map_err(|e| format!("复制客户端 jar 失败：{e}"))?;
    }
    let size = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
    Ok(manifest::ManifestFile {
        path: manifest::rel_path(&dst),
        sha1: String::new(),
        size,
    })
}

// ---------------------------------------------------------------- Fabric / Quilt
async fn install_profile(
    app: Option<&Emitter>,
    settings: &Settings,
    kind: Kind,
    mc: &str,
    ver: &str,
    name: &str,
    prog: &Progress,
) -> Result<(), String> {
    let mirror = Mirror::from_settings(settings);
    let base = match kind {
        Kind::Fabric => FABRIC_META,
        Kind::Quilt => QUILT_META,
        Kind::Forge | Kind::NeoForge => {
            return Err(format!("{} 不走 profile 接口", kind.label()))
        }
    };

    prog.set_label(&format!("获取 {} 安装信息", kind.label()));
    let url = format!("{base}/{mc}/{ver}/profile/json");
    let mut json: VersionJson = net::get_json(&mirror, &url).await?;
    json.id = name.to_string();
    json.inherits_from = Some(mc.to_string());

    let dir = paths::versions_dir().join(name);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建实例目录失败：{e}"))?;
    let json_path = dir.join(format!("{name}.json"));
    std::fs::write(&json_path, serde_json::to_string_pretty(&json).unwrap_or_default())
        .map_err(|e| format!("写入版本 json 失败：{e}"))?;

    // 加载器自己的库（原版的库由 ensure_vanilla 负责）
    let features: HashMap<String, bool> = HashMap::new();
    let mut tasks: Vec<DlTask> = Vec::new();
    let mut files: Vec<manifest::ManifestFile> = vec![copy_client_jar(name, mc)?];
    for lib in &json.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        let Some(art) = lib.artifact() else { continue };
        let rel = art.path.clone().unwrap_or_else(|| Library::maven_path(&lib.name));
        let abs = paths::libraries_dir().join(&rel);
        files.push(manifest::ManifestFile {
            path: manifest::rel_path(&abs),
            sha1: art.sha1.clone().unwrap_or_default(),
            size: art.size.unwrap_or(0),
        });
        tasks.push(DlTask::new(
            &mirror,
            &art.url,
            abs,
            art.sha1.clone(),
            art.size.unwrap_or(0),
        ));
    }
    prog.set_label(&format!("下载 {} 依赖库", kind.label()));
    let threads = settings.download_threads.max(1) as usize;
    net::download_all(app.cloned(), tasks, prog, threads).await?;

    write_manifest(name, kind, ver, mc, files)
}

// ---------------------------------------------------------------- Forge（方案 B）

/// 安装期间临时占用 `launcher_profiles.json`，离开作用域时还原成原样
/// （原来没有就删掉，原来有就写回原字节）。installer 会往里塞自己的 profile 条目。
struct ProfileGuard {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl ProfileGuard {
    fn new(game: &Path) -> Result<Self, String> {
        let path = game.join("launcher_profiles.json");
        let original = std::fs::read(&path).ok();
        if original.is_none() {
            let stub = r#"{"profiles":{},"settings":{},"version":3}"#;
            std::fs::write(&path, stub).map_err(|e| format!("写 launcher_profiles.json 失败：{e}"))?;
        }
        Ok(Self { path, original })
    }
}

impl Drop for ProfileGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(bytes) => {
                let _ = std::fs::write(&self.path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

struct RunOut {
    ok: bool,
    tail: Vec<String>,
}

/// 去掉 installer 输出里的 ANSI 颜色码
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // ESC [ ... 字母
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn short(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let cut: String = t.chars().take(max).collect();
    format!("{cut}…")
}

/// installer 输出的一行 → 这一阶段该显示的百分比。
///
/// 数值照 PCL 的 `ForgelikeInjectorLine` 抄（同一个 installer，阶段名一样），但我们的
/// 判定是「包含」而不是「完全相等」，因为同一阶段在不同版本里会带路径 / 进度后缀。
/// 没匹配上的行只更新 label，不倒退百分比。
fn advance_installer_percent(line: &str, current: f64) -> Option<f64> {
    let text = line.trim();
    // installer 会为每个已存在的库打一行校验通过，靠它让下载阶段也有细微推进
    if text.contains("File exists: Checksum validated") {
        return Some((current + 0.3).min(99.0));
    }
    // 每个库下载一行，在 28%~37% 之间慢慢挪，别让长安装卡死在 28%
    if text.contains("Downloading library from") {
        return Some((current + 0.15).min(37.0));
    }
    const STEPS: [(&str, f64); 14] = [
        ("Extracting json", 27.0),
        ("Downloading libraries", 28.0),
        ("Building Processors", 38.0),
        ("Task: DOWNLOAD_MOJMAPS", 40.0),
        ("Task: MERGE_MAPPING", 50.0),
        ("Splitting: ", 55.0),
        ("Parameter Annotations", 60.0),
        ("Processing Complete", 67.0),
        ("log: null", 67.0),
        ("Sorting", 80.0),
        ("Remapping final jar", 85.0),
        // 100% 那条要排在 50% 前面判断，别被误匹配
        ("Remapping jar... 100%", 95.0),
        ("Remapping jar... 50%", 90.0),
        ("Injecting profile", 98.0),
    ];
    for (needle, pct) in STEPS {
        if text.contains(needle) {
            return Some(pct.max(current));
        }
    }
    None
}

/// 把跑 installer（同步阻塞、狂读 stdout）挪到阻塞线程池，
/// 否则会把 tokio 的异步 worker 占死，进度上报任务排不上队，界面就卡住不动。
async fn run_installer_async(
    java: &Path,
    installer: &Path,
    game: &Path,
    prog: &Progress,
    label: &str,
) -> Result<RunOut, String> {
    let java = java.to_path_buf();
    let installer = installer.to_path_buf();
    let game = game.to_path_buf();
    let prog = prog.clone();
    let label = label.to_string();
    tokio::task::spawn_blocking(move || run_installer(&java, &installer, &game, &prog, &label))
        .await
        .map_err(|e| format!("安装器线程异常退出：{e}"))?
}

fn run_installer(
    java: &Path,
    installer: &Path,
    game: &Path,
    prog: &Progress,
    label: &str,
) -> Result<RunOut, String> {
    let mut cmd = Command::new(java);
    cmd.arg("-jar")
        .arg(installer)
        .arg("--installClient")
        .arg(game)
        .current_dir(game)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动 {label} 安装器失败：{e}"))?;

    let stderr = child.stderr.take();
    let err_thread = stderr.map(|st| {
        std::thread::spawn(move || {
            let mut lines: Vec<String> = Vec::new();
            for line in BufReader::new(st).lines().map_while(Result::ok) {
                lines.push(strip_ansi(&line));
            }
            lines
        })
    });

    let mut tail: VecDeque<String> = VecDeque::new();
    let mut pct = prog.percent().unwrap_or(0.0);
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let text = strip_ansi(&line);
            if text.trim().is_empty() {
                continue;
            }
            prog.set_label(&format!("{label} 安装器：{}", short(&text, 48)));
            if let Some(next) = advance_installer_percent(&text, pct) {
                if next > pct {
                    pct = next;
                    prog.raise_percent(pct);
                }
            }
            tail.push_back(text);
            if tail.len() > 20 {
                tail.pop_front();
            }
        }
    }

    let status = child.wait().map_err(|e| format!("等待安装器结束失败：{e}"))?;
    let mut errs = err_thread
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    for line in errs.drain(..) {
        if !line.trim().is_empty() {
            tail.push_back(line);
            if tail.len() > 20 {
                tail.pop_front();
            }
        }
    }

    let success_line = tail
        .iter()
        .any(|l| l.contains("Successfully installed"));
    Ok(RunOut {
        ok: status.success() && success_line,
        tail: tail.into_iter().collect(),
    })
}

fn installer_log_path(game: &Path, installer: &Path) -> PathBuf {
    let name = installer
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    game.join(format!("{name}.log"))
}

/// 从安装器日志里抠出处理器用到的输入路径（`Left:` / `Right:` 行）
fn inputs_from_log(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let Some(rest) = line
            .strip_prefix("Left:")
            .or_else(|| line.strip_prefix("Right:"))
        else {
            continue;
        };
        let path = rest.trim();
        if !path.is_empty() && !out.iter().any(|p| p == path) {
            out.push(path.to_string());
        }
    }
    out
}

/// 安装器自己只检查“文件存在”就跳过下载，网络断一下就会留下截断的 mappings / 中间产物，
/// 后面 processor 直接崩。这里从它自己的日志里把处理器用到的输入文件捞出来删掉，让它重下。
fn drop_broken_inputs(game: &Path, installer: &Path) -> usize {
    let Ok(text) = std::fs::read_to_string(installer_log_path(game, installer)) else {
        return 0;
    };
    let libs = paths::libraries_dir();
    let mut removed = 0;
    for path in inputs_from_log(&text) {
        let p = Path::new(&path);
        if p.is_file() && p.starts_with(&libs) && std::fs::remove_file(p).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Forge / NeoForge 共用：下载 installer → 在游戏根跑 `--installClient` → 归位成实例。
///
/// 两者的产物目录名不一样（Forge 是 `<mc>-forge-<ver>`，NeoForge 是 `neoforge-<ver>`，
/// 1.20.1 的 NeoForge 又退回 `<mc>-forge-<ver>`），所以不硬猜：跑之前给 `versions/`
/// 拍个快照，跑完取「新出现的、名字里带 forge 的目录」。
async fn install_forgelike(
    app: Option<&Emitter>,
    settings: &Settings,
    kind: Kind,
    mc: &str,
    ver: &str,
    name: &str,
    prog: &Progress,
) -> Result<(), String> {
    let mirror = Mirror::from_settings(settings);
    let game = paths::game_dir();
    let label = kind.label();

    // 1. installer
    let (installer_name, url) = match kind {
        Kind::NeoForge => {
            let (package, _) = neoforge_package(mc);
            (
                format!("{package}-{ver}-installer.jar"),
                format!("{NEOFORGE_MAVEN}/{package}/{ver}/{package}-{ver}-installer.jar"),
            )
        }
        _ => (
            format!("forge-{mc}-{ver}-installer.jar"),
            format!(
                "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{ver}/forge-{mc}-{ver}-installer.jar"
            ),
        ),
    };
    let installer = paths::cache_dir().join("loaders").join(&installer_name);
    let usable = std::fs::metadata(&installer).map(|m| m.len() > 1024).unwrap_or(false);
    if !usable {
        prog.set_label(&format!("下载 {label} 安装器"));
        // installer jar 的 profile 里没有 size，先探一下总大小，进度条才有百分比
        let size = net::remote_size(&mirror, &url).await;
        net::download_all(app.cloned(), vec![DlTask::new(&mirror, &url, installer.clone(), None, size)], prog, 1)
            .await?;
    }

    // 2. Java（installer 与里面跑的 processor 用同一份）
    let merged = install::load_merged(mc)?;
    let required = merged.required_java();
    let component = merged
        .java_version
        .as_ref()
        .map(|j| j.component.clone())
        .unwrap_or_default();
    prog.set_label(&format!("准备 Java {required}"));
    let java = crate::java::ensure(app, settings, required, &component, prog).await?;

    // 3. 跑 installer：临时占用 launcher_profiles.json，出错也会还原
    let versions_dir = paths::versions_dir();
    let before = dir_names(&versions_dir);
    // 这一段没有可靠的下载计数（安装器自己吞了下载），进度条交给安装器输出行 + 兜底蠕动
    prog.raise_percent(3.0);
    let creep = prog.spawn_creep(0.35, 92.0);
    let guard = ProfileGuard::new(&game)?;
    prog.set_label(&format!("运行 {label} 安装器"));
    let first = run_installer_async(&java, &installer, &game, prog, label).await;
    drop(guard);
    let mut run = first?;
    if !run.ok {
        // 安装器只认“文件存在”，下载被截断也会照用；删掉它用到的输入后重来一次
        prog.set_label(&format!("{label} 安装器失败，清理中间文件后重试"));
        let removed = drop_broken_inputs(&game, &installer);
        if removed > 0 {
            let guard = ProfileGuard::new(&game)?;
            let retry = run_installer_async(&java, &installer, &game, prog, label).await;
            drop(guard);
            run = retry?;
        }
    }
    creep.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = std::fs::remove_file(installer_log_path(&game, &installer));
    if !run.ok {
        // 本次留下的半成品会挡住下次安装
        cleanup_new_dirs(&versions_dir, &before);
        let tail = run.tail.join("\n");
        return Err(format!("{label} 安装器没有成功：\n{tail}"));
    }

    // 4. 找产物目录
    let expected = match kind {
        Kind::NeoForge => format!("neoforge-{ver}"),
        _ => format!("{mc}-forge-{ver}"),
    };
    let produced = if versions_dir.join(&expected).is_dir() {
        expected
    } else {
        dir_names(&versions_dir)
            .into_iter()
            .filter(|d| !before.contains(d))
            .filter(|d| d.to_lowercase().contains("forge"))
            .max_by_key(|d| d.len())
            .ok_or_else(|| format!("{label} 安装器说成功了，但没找到新生成的版本目录"))?
    };
    let produced_dir = versions_dir.join(&produced);

    // 5. 归位：目录改名 + json 改名 + 改 id
    let target = versions_dir.join(name);
    if target.exists() {
        return Err(format!("已经有一个叫 {name} 的版本了"));
    }
    std::fs::rename(&produced_dir, &target).map_err(|e| format!("搬目录失败：{e}"))?;
    let old_json = target.join(format!("{produced}.json"));
    let new_json = target.join(format!("{name}.json"));
    let text = std::fs::read_to_string(&old_json)
        .map_err(|e| format!("读取 {label} 版本 json 失败：{e}"))?;
    let mut value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 {label} 版本 json 失败：{e}"))?;
    value["id"] = serde_json::Value::String(name.to_string());
    std::fs::write(
        &new_json,
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    )
    .map_err(|e| format!("写入版本 json 失败：{e}"))?;
    if old_json != new_json {
        let _ = std::fs::remove_file(&old_json);
    }

    // 6. 客户端 jar 也搬进实例（名字必须是 <实例>.jar，见 copy_client_jar 的说明）
    let mut files: Vec<manifest::ManifestFile> = vec![copy_client_jar(name, mc)?];

    // 7. 清单：记加载器自己的库（原版的库已记在原版清单里）
    let parsed: VersionJson = serde_json::from_str(&text).unwrap_or_default();
    for lib in &parsed.libraries {
        let Some(art) = lib.artifact() else { continue };
        let rel = art.path.clone().unwrap_or_else(|| Library::maven_path(&lib.name));
        let abs = paths::libraries_dir().join(&rel);
        files.push(manifest::ManifestFile {
            path: manifest::rel_path(&abs),
            sha1: art.sha1.unwrap_or_default(),
            size: art.size.unwrap_or(0),
        });
    }
    prog.raise_percent(100.0);
    write_manifest(name, kind, ver, mc, files)
}

fn dir_names(dir: &Path) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                out.insert(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    out
}

/// 安装失败时清掉本次新冒出来的版本目录（别把用户已有的版本误删）
fn cleanup_new_dirs(dir: &Path, before: &std::collections::HashSet<String>) {
    for name in dir_names(dir) {
        if before.contains(&name) {
            continue;
        }
        let _ = std::fs::remove_dir_all(dir.join(name));
    }
}

// ---------------------------------------------------------------- 合并收尾

/// 装完的收尾：把底座原版 json 内联进实例 json、去掉 `inheritsFrom`，让实例自包含。
///
/// 对齐 PCL 的合并安装——`versions/` 里只留 `<原版>-<加载器>` 一个目录。底座只有在
/// “本次顺带装的”且“没有别的实例还靠它继承”时才会删；原版 json/jar 已经留在缓存里，
/// 以后给同一个原版装另一个加载器不用重下。
fn finalize_instance(mc: &str, name: &str, fresh_base: bool) -> Result<(), String> {
    let _ = inline_base_json(mc, name)?;
    if !fresh_base || base_referenced(mc) {
        return Ok(());
    }
    carry_manifest(mc, name);
    let dir = paths::versions_dir().join(mc);
    if dir.is_dir() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("清理原版底座失败：{e}"))?;
    }
    Ok(())
}

/// 把 `versions/<mc>/<mc>.json` 内联进实例 json。真的合并了返回 true。
fn inline_base_json(mc: &str, name: &str) -> Result<bool, String> {
    let inst_path = install::version_json_path(name);
    let base_path = install::version_json_path(mc);
    if inst_path == base_path || !inst_path.exists() || !base_path.exists() {
        return Ok(false);
    }
    let inst_text = std::fs::read_to_string(&inst_path)
        .map_err(|e| format!("读取实例 json 失败：{e}"))?;
    let inst: serde_json::Value = serde_json::from_str(&inst_text)
        .map_err(|e| format!("解析实例 json 失败：{e}"))?;
    // 只处理确实指向这份底座的实例；别的（比如已经合并过的）原样不动
    if inst.get("inheritsFrom").and_then(|v| v.as_str()).map(str::trim) != Some(mc) {
        return Ok(false);
    }
    let base_text = std::fs::read_to_string(&base_path)
        .map_err(|e| format!("读取原版 json 失败：{e}"))?;
    let base: serde_json::Value = serde_json::from_str(&base_text)
        .map_err(|e| format!("解析原版 json 失败：{e}"))?;
    let merged = merge_json(&inst, &base, name, mc);
    std::fs::write(
        &inst_path,
        serde_json::to_string_pretty(&merged).unwrap_or_default(),
    )
    .map_err(|e| format!("写入合并后的实例 json 失败：{e}"))?;
    Ok(true)
}

/// 启动时的一次性迁移：把老的「薄 json + `inheritsFrom`」实例合并成自包含 json。
///
/// 只合并 json，不碰底座目录（底座可能是用户自己装的，删不删由用户决定）。
/// 合并之后底座就只是普通原版版本，删掉也不会让加载器实例起不来。
pub fn migrate_inherited_instances() -> usize {
    let Ok(entries) = std::fs::read_dir(paths::versions_dir()) else {
        return 0;
    };
    let mut merged = 0;
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let json_path = entry.path().join(format!("{name}.json"));
        let Ok(text) = std::fs::read_to_string(&json_path) else { continue };
        let Ok(json) = serde_json::from_str::<VersionJson>(&text) else { continue };
        let Some(base) = json
            .inherits_from
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        if inline_base_json(&base, &name).unwrap_or(false) {
            merged += 1;
        }
    }
    merged
}

/// 子版本 json ⊕ 父版本 json。规则和运行时 `VersionJson::merge` 一致：
/// 父打底、子覆盖；`libraries` 子在前、父在后（同名以子为准）；`arguments` 父在前、子在后。
fn merge_json(child: &serde_json::Value, parent: &serde_json::Value, name: &str, mc: &str) -> serde_json::Value {
    let mut out = parent.clone();
    let (Some(co), Some(po)) = (child.as_object(), parent.as_object()) else {
        return child.clone();
    };
    for (key, value) in co {
        match key.as_str() {
            // 单独处理，或者必须丢掉
            "libraries" | "arguments" | "id" | "inheritsFrom" | "jar" => continue,
            _ => {}
        }
        // 子版本里的空值不能把父版本的内容抹掉（Fabric 的 assets 是空串、assetIndex 是 null）
        let empty = value.is_null()
            || value.as_str().map(|s| s.trim().is_empty()).unwrap_or(false)
            || value.as_array().map(|a| a.is_empty()).unwrap_or(false);
        if empty {
            continue;
        }
        out[key] = value.clone();
    }

    // libraries：子在前，父在后；同名库以子版本为准（子版本改过版本号的库不能被父覆盖）
    let mut libs: Vec<serde_json::Value> = co
        .get("libraries")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let names: std::collections::HashSet<String> = libs
        .iter()
        .filter_map(|l| l.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect();
    for lib in po.get("libraries").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        let lib_name = lib.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
        if !lib_name.is_empty() && names.contains(&lib_name) {
            continue;
        }
        libs.push(lib);
    }
    out["libraries"] = serde_json::Value::Array(libs);

    // arguments：父在前、子在后
    let mut args = po.get("arguments").cloned().unwrap_or(serde_json::Value::Null);
    if let Some(child_args) = co.get("arguments") {
        match (args.as_object_mut(), child_args.as_object()) {
            (Some(dst), Some(src)) => {
                for field in ["game", "jvm"] {
                    let mut all = dst.get(field).and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    all.extend(
                        src.get(field)
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default(),
                    );
                    dst.insert(field.to_string(), serde_json::Value::Array(all));
                }
                for (key, value) in src {
                    if key != "game" && key != "jvm" {
                        dst.insert(key.clone(), value.clone());
                    }
                }
            }
            _ => args = child_args.clone(),
        }
    }
    if !args.is_null() {
        out["arguments"] = args;
    }

    if let Some(obj) = out.as_object_mut() {
        obj.remove("inheritsFrom");
        // 合并后客户端 jar 就是 <实例名>.jar，`jar` 字段指的原版名必须去掉
        obj.remove("jar");
    }
    out["id"] = serde_json::Value::String(name.to_string());
    // 让版本列表还能显示它基于哪个原版（resolve_mc_version 先读这个）
    out["clientVersion"] = serde_json::Value::String(mc.to_string());
    out
}

/// 还有别的实例靠 `inheritsFrom` 指向这份底座吗
fn base_referenced(mc: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(paths::versions_dir()) else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == mc {
            continue;
        }
        let json_path = entry.path().join(format!("{name}.json"));
        let Ok(text) = std::fs::read_to_string(&json_path) else { continue };
        let Ok(json) = serde_json::from_str::<VersionJson>(&text) else { continue };
        if json
            .inherits_from
            .as_deref()
            .map(str::trim)
            .map(|base| base == mc)
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// 底座的安装清单并进实例清单：底座目录删掉后，“重补”还知道要检查哪些原版库
fn carry_manifest(mc: &str, name: &str) {
    let (Some(base), Some(mut inst)) = (manifest::load(mc), manifest::load(name)) else {
        return;
    };
    let known: std::collections::HashSet<String> = inst.files.iter().map(|f| f.path.clone()).collect();
    let mut added = false;
    for file in base.files {
        if known.contains(&file.path) {
            continue;
        }
        inst.files.push(file);
        added = true;
    }
    if added {
        let _ = manifest::write(name, &inst);
    }
}

// ---------------------------------------------------------------- 清单

fn write_manifest(
    name: &str,
    kind: Kind,
    ver: &str,
    mc: &str,
    files: Vec<manifest::ManifestFile>,
) -> Result<(), String> {
    let (asset_index, asset_count) = match manifest::load(mc) {
        Some(m) => (m.asset_index, m.asset_count),
        None => (
            install::load_merged(mc).map(|m| m.assets).unwrap_or_default(),
            0,
        ),
    };
    let m = manifest::InstallManifest {
        schema: 1,
        source: "loader".into(),
        loader: Some(manifest::LoaderInfo {
            kind: kind.name().to_string(),
            version: ver.to_string(),
        }),
        base_id: mc.to_string(),
        mc_version: mc.to_string(),
        installed_at: manifest::now_iso(),
        asset_index,
        asset_count,
        pack_name: String::new(),
        pack_version: String::new(),
        files,
    };
    manifest::write(name, &m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_inlines_base_json() {
        let parent = serde_json::json!({
            "id": "1.20.1",
            "type": "release",
            "assets": "5",
            "assetIndex": { "id": "5", "url": "x" },
            "mainClass": "net.minecraft.client.main.Main",
            "libraries": [
                { "name": "a:b:1" },
                { "name": "org.lwjgl:lwjgl:3.4.1" }
            ],
            "arguments": { "game": ["--username"], "jvm": ["-Xmx2G"] },
            "downloads": { "client": { "url": "y" } }
        });
        let child = serde_json::json!({
            "id": "old",
            "assets": "",
            "assetIndex": null,
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "libraries": [
                { "name": "org.lwjgl:lwjgl:3.4.1" },
                { "name": "net.fabricmc:fabric-loader:0.20.1" }
            ],
            "arguments": { "game": ["--fabric"], "jvm": ["-DFabricMcEmu=net.minecraft.client.main.Main"] },
            "inheritsFrom": "1.20.1",
            "jar": "1.20.1"
        });

        let out = merge_json(&child, &parent, "1.20.1-Fabric_0.20.1", "1.20.1");
        assert_eq!(out["id"], "1.20.1-Fabric_0.20.1");
        assert!(out.get("inheritsFrom").is_none());
        assert!(out.get("jar").is_none());
        assert_eq!(out["clientVersion"], "1.20.1");
        // 子版本的空串 / null 不能抹掉父版本的内容
        assert_eq!(out["assets"], "5");
        assert_eq!(out["assetIndex"]["id"], "5");
        assert_eq!(out["mainClass"], "net.fabricmc.loader.impl.launch.knot.KnotClient");

        let libs = out["libraries"].as_array().unwrap();
        assert_eq!(libs.len(), 3);
        // 子在前、父在后；同名库保留子版本
        assert_eq!(libs[0]["name"], "org.lwjgl:lwjgl:3.4.1");
        assert_eq!(libs[1]["name"], "net.fabricmc:fabric-loader:0.20.1");
        assert_eq!(libs[2]["name"], "a:b:1");

        let game = out["arguments"]["game"].as_array().unwrap();
        assert_eq!(game[0], "--username");
        assert_eq!(game[1], "--fabric");
    }

    #[test]
    fn installer_progress_mapping() {
        assert_eq!(advance_installer_percent("Extracting json", 0.0), Some(27.0));
        assert_eq!(
            advance_installer_percent("Downloading libraries", 27.0),
            Some(28.0)
        );
        // 每个已存在的库校验通过 → 挪一点点
        assert_eq!(
            advance_installer_percent("    File exists: Checksum validated.", 28.0),
            Some(28.3)
        );
        // 每个库下载一行，最多挪到 37%
        assert_eq!(
            advance_installer_percent("Downloading library from https://x/a.jar", 30.0),
            Some(30.15)
        );
        assert_eq!(
            advance_installer_percent("Downloading library from https://x/a.jar", 37.0),
            Some(37.0)
        );
        // 不能倒退
        assert_eq!(advance_installer_percent("Extracting json", 50.0), Some(50.0));
        // 100% 那条不能被 50% 规则吃掉
        assert_eq!(
            advance_installer_percent("Remapping jar... 100%", 85.0),
            Some(95.0)
        );
        assert_eq!(
            advance_installer_percent("Remapping jar... 50%", 85.0),
            Some(90.0)
        );
        assert_eq!(advance_installer_percent("Injecting profile", 95.0), Some(98.0));
        // 认不出来的行不动百分比
        assert_eq!(advance_installer_percent("Some random noise", 95.0), None);
    }

    #[test]
    fn neoforge_maps_mc_to_maven_prefix() {
        assert_eq!(neoforge_package("1.21.1"), ("neoforge", "21.1.".to_string()));
        assert_eq!(neoforge_package("26.3"), ("neoforge", "26.3.".to_string()));
        // 两段原版：1.21 → 21.0.x
        assert_eq!(neoforge_package("1.21"), ("neoforge", "21.0.".to_string()));
        // 1.20.1 走遗留包，版本号带完整原版前缀
        assert_eq!(neoforge_package("1.20.1"), ("forge", "1.20.1-".to_string()));
    }

    #[test]
    fn neoforge_metadata_filters_by_prefix() {
        let xml = r#"<metadata>
  <versioning>
    <versions>
      <version>21.1.266</version>
      <version>21.1.268</version>
      <version>21.0.167</version>
      <version>20.2.88</version>
    </versions>
  </versioning>
</metadata>"#;
        assert_eq!(
            parse_neoforge_metadata(xml, "21.1."),
            vec!["21.1.268", "21.1.266"]
        );
        // 遗留包保留完整版本名，下载地址直接能用
        let legacy = r#"<metadata><versioning><versions>
  <version>1.20.1-47.1.106</version>
  <version>1.20.1-47.1.90</version>
</versions></versioning></metadata>"#;
        assert_eq!(
            parse_neoforge_metadata(legacy, "1.20.1-"),
            vec!["1.20.1-47.1.106", "1.20.1-47.1.90"]
        );
    }

    #[test]
    fn forge_metadata_filters_by_mc() {
        let xml = r#"<metadata>
  <versioning>
    <versions>
      <version>1.20.1-47.3.0</version>
      <version>1.20.1-47.4.29</version>
      <version>1.20.1-47.4.9</version>
      <version>1.20.10-52.0.1</version>
      <version>1.21.1-52.0.1</version>
    </versions>
  </versioning>
</metadata>"#;
        let list = parse_forge_metadata(xml, "1.20.1");
        assert_eq!(list, vec!["47.4.29", "47.4.9", "47.3.0"]);
    }

    #[test]
    fn forge_metadata_ignores_unknown() {
        assert!(parse_forge_metadata("<version>1.21.1-52.0.1</version>", "1.20.1").is_empty());
    }

    #[test]
    fn version_compare_is_numeric() {
        let mut v = vec!["47.4.29", "47.10.1", "47.9.0"];
        v.sort_by(|a, b| cmp_ver_desc(a, b));
        assert_eq!(v, vec!["47.10.1", "47.9.0", "47.4.29"]);
    }

    #[test]
    fn default_instance_name() {
        assert_eq!(default_name("1.20.1", Kind::Forge, "47.4.29"), "1.20.1-Forge_47.4.29");
        assert_eq!(default_name("1.21.1", Kind::Fabric, "0.16.9"), "1.21.1-Fabric_0.16.9");
    }

    #[test]
    fn strip_ansi_removes_color_codes() {
        assert_eq!(strip_ansi("\u{1b}[32mDone\u{1b}[0m ok"), "Done ok");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn log_inputs_are_extracted() {
        let log = "Args: --task, MERGE_MAPPING\n\
Task: MERGE_MAPPING\n\
Left:    D:\\game\\libraries\\a\\mappings.txt\n\
         Reversed=false\n\
Right:   D:\\game\\libraries\\b\\mappings.txt\n\
Left:    D:\\game\\libraries\\a\\mappings.txt\n";
        assert_eq!(
            inputs_from_log(log),
            vec![
                r"D:\game\libraries\a\mappings.txt".to_string(),
                r"D:\game\libraries\b\mappings.txt".to_string()
            ]
        );
        assert!(inputs_from_log("no paths here").is_empty());
    }
}
