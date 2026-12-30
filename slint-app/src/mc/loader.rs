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
//! 且没有别的实例还依赖它时，才会移出底座目录，非空内容保留在 Glaze-Recovery。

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

mod pipeline;
mod installer;
mod instance;
mod meta;
mod prefetch;
mod supervise;

// 四个子模块共享同一份上下文（paths / net / manifest 等），互相调用在 loader 命名空间内放行
pub(crate) use installer::*;
pub(crate) use instance::*;
pub(crate) use meta::*;
pub(crate) use pipeline::*;
pub(crate) use prefetch::*;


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

}

/// 默认实例名：`1.20.1-Forge_47.4.29`
pub fn default_name(mc: &str, kind: Kind, ver: &str) -> String {
    format!("{mc}-{}_{ver}", kind.label())
}

#[derive(serde::Serialize, Debug)]
pub struct LoaderReport {
    #[serde(skip)]
    pub(crate) created: install::CreatedDir,
    pub name: String,
    pub loader: String,
    pub version: String,
    pub mc: String,
}

// ---------------------------------------------------------------- 版本列表







// ---------------------------------------------------------------- 元数据缓存
// Forge / NeoForge 的 maven-metadata.xml 动辄几十上百 KB，Fabric 列表 20 KB，Quilt 那个 900 KB 还不压缩，
// 每次打开装加载器弹窗都重下一遍太亏。这里落一份磁盘缓存，镜像与官方地址并发竞速，谁先回来用谁。

/// maven-metadata.xml 的缓存有效期（加载器正式版发布频率低）
const META_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Fabric / Quilt 的「某个原版可用加载器」列表更新快，缓存短一些
const PROFILE_TTL: Duration = Duration::from_secs(60 * 60);
/// 单个元数据请求的超时（不跟客户端那个 300s 全局超时走，网络烂时别干等）
const META_TIMEOUT: Duration = Duration::from_secs(12);





/// 国内高校的 BMCLAPI 静态镜像：与 bmclapi 的 maven 树同构，速度稳定。
/// （bmclapi 自己的下载节点是随机分配的，经常撞到挂掉的 sakura.sld.tw，一等就是十几秒）
const CN_LOADER_MIRRORS: [&str; 3] = [
    "https://mirrors.nyist.edu.cn/bmclapi",
    "https://mirror4.nyist.edu.cn/bmclapi",
    "https://mirror.sjtu.edu.cn/bmclapi",
];

/// BMCLAPI 的 Fabric 元数据代理（实测 0.25s / 21 KB，官方要 1.2s 起步）
const BMCLAPI_FABRIC_META: &str = "https://bmclapi2.bangbang93.com/fabric-meta";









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
    install::safe_fs::validate_segment(mc)?;
    if name.eq_ignore_ascii_case(mc) {
        return Err("加载器实例名不能与原版版本号相同".into());
    }
    if paths::versions_dir().join(&name).exists() {
        return Err(format!("已经有一个叫 {name} 的版本了"));
    }
    let _task_id = crate::install_log::begin(mc, kind.label(), &ver, &name);
    crate::install_log::stage("准备安装");

    let versions_dir = paths::versions_dir();
    crate::log_info!("安装 {}：Minecraft {mc} / {}，实例 {name}", kind.label(), ver);
    let _cache = crate::cache::begin_install().await;
    std::fs::create_dir_all(&versions_dir).map_err(|e| e.to_string())?;
    let base = install::CreatedDir::reserve(versions_dir.join(mc))?;
    let mut created = None;
    let installed = async {
        match kind {
            Kind::Forge | Kind::NeoForge => {
                let mut preparation = Progress::new("准备加载器安装器");
                preparation.cancel = prog.cancel.clone();
                let prepared = tokio::try_join!(
                    async {
                        ensure_vanilla(app, settings, mc, prog, base.is_some()).await?;
                        // 原版先完成时，继续显示仍在下载的安装器，不能停在原版的 100%。
                        prog.set_report_source(Some(&preparation));
                        Ok::<(), String>(())
                    },
                    prepare_forgelike(settings, kind, mc, &ver, &preparation)
                );
                prog.begin_batch();
                prog.set_report_source(None);
                let ((), installer) = prepared?;
                let produced = installer_output_id(&installer, kind, mc, &ver);
                install::safe_fs::validate_segment(&produced)?;
                let dir = install::CreatedDir::create(versions_dir.join(&produced))?;
                let output = created.insert(dir);
                install_forgelike(app, settings, kind, mc, (&ver, &name), prog, (installer, produced, output)).await?;
            }
            _ => {
                let ((), profile) = tokio::try_join!(
                    ensure_vanilla(app, settings, mc, prog, base.is_some()),
                    prepare_profile(settings, kind, mc, &ver)
                )?;
                created = Some(install::CreatedDir::create(versions_dir.join(&name))?);
                install_profile(app, settings, kind, mc, (&ver, &name), prog, profile).await?;
            }
        };
        finalize_instance(mc, &name, base.as_ref())
    };
    if let Err(e) = installed.await {
        if e.contains("取消") {
            crate::log_warn!("安装 {} 已取消：{e}", kind.label());
            crate::install_log::mark_cancelled();
            crate::install_log::warn(&format!("安装已取消：{e}"));
            crate::install_log::finish(false);
            if let Some(dir) = created {
                dir.rollback();
            }
            if let Some(dir) = base {
                if !base_referenced(mc) {
                    dir.rollback();
                }
            }
        } else {
            if matches!(kind, Kind::Forge | Kind::NeoForge) {
                if let Some(dir) = created {
                    dir.rollback();
                }
            }
            crate::log_error!("安装 {} 失败：{e}", kind.label());
            crate::install_log::error(&format!("安装失败：{e}"));
            crate::install_log::finish(false);
        }
        return Err(e);
    }
    crate::log_info!("{} 安装完成：{name}", kind.label());
    crate::install_log::finish(true);

    Ok(LoaderReport {
        created: created.ok_or("未记录新建实例目录")?,
        name,
        loader: kind.label().to_string(),
        version: ver,
        mc: mc.to_string(),
    })
}





// ---------------------------------------------------------------- 客户端 jar



// ---------------------------------------------------------------- Forge（方案 B）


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













// ---------------------------------------------------------------- 合并收尾







// ---------------------------------------------------------------- 清单


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn real_forge_1_21_7_stability() {
        let root = PathBuf::from(std::env::var("GLAZE_ROOT").expect("GLAZE_ROOT 必须指向 Temp 下的新目录"));
        let java = std::env::var("GLAZE_REAL_JAVA").expect("GLAZE_REAL_JAVA 必须指向 Java 21");
        let temp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Temp").canonicalize().unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let canonical = root.canonicalize().unwrap();
        assert!(
            canonical.starts_with(&temp),
            "真实安装根目录必须在仓库 Temp 下：{} 不在 {}",
            canonical.display(),
            temp.display()
        );
        assert!(
            !root.join("config.json").exists(),
            "必须使用全新根目录，不能复用已有 config.json"
        );
        paths::init();
        let cfg = Settings {
            mirror: "official".into(),
            download_engine: "v2".into(),
            download_threads: 32,
            java_path: java,
            ..Settings::default()
        };
        cfg.save().unwrap();
        let name = default_name("1.21.7", Kind::Forge, "57.0.3");
        let started = std::time::Instant::now();
        let result = install(
            None,
            &cfg,
            Kind::Forge,
            "1.21.7",
            "57.0.3",
            &name,
            &Progress::default(),
        )
        .await;
        let elapsed = started.elapsed();
        let log_path = crate::install_log::current_path();
        println!(
            "ACCEPTANCE result={} elapsed={:.1}s log={} version_dir={}",
            result.as_ref().map(|r| r.name.clone()).unwrap_or_else(|e| format!("ERR {e}")),
            elapsed.as_secs_f64(),
            log_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "无".into()),
            paths::versions_dir().join(&name).display()
        );
        print_acceptance_metrics(log_path.as_deref(), &name, elapsed);
        let version_dir = paths::versions_dir().join(&name);
        println!(
            "ACCEPTANCE_PATHS install_json={} libraries={}",
            version_dir.join("glaze").join("install.json").exists(),
            paths::libraries_dir().exists()
        );
        match result {
            Ok(report) => {
                assert!(version_dir.join("glaze").join("install.json").is_file(), "成功后应有 install.json");
                println!("ACCEPTANCE_OK name={} loader={} ver={}", report.name, report.loader, report.version);
            }
            Err(error) => panic!("真实 Forge 安装失败：{error}"),
        }
    }

    fn print_acceptance_metrics(log: Option<&Path>, name: &str, elapsed: Duration) {
        let Some(path) = log else {
            println!("ACCEPTANCE_METRIC task_log=缺失");
            return;
        };
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut files = 0u64;
        let mut bytes = 0u64;
        let mut retries = 0u64;
        let mut min_file_bps: Option<f64> = None;
        let mut stages: Vec<(String, String)> = Vec::new();
        let mut installer_states = 0u64;
        let mut max_progress_gap = 0u64;
        let mut result_line = String::new();
        for line in text.lines() {
            if let Some(rest) = line.split("下载文件：").nth(1) {
                files += 1;
                if let Some(value) = field_u64(rest, "字节=") {
                    bytes += value;
                }
                if let Some(value) = field_u64(rest, "重试=") {
                    retries += value;
                }
                if let Some(byte_count) = field_u64(rest, "字节=") {
                    if let Some(seconds) = field_f64(rest, "耗时=") {
                        if seconds > 0.0 && byte_count > 0 {
                            let bps = byte_count as f64 / seconds;
                            min_file_bps = Some(min_file_bps.map_or(bps, |cur| cur.min(bps)));
                        }
                    }
                }
            }
            if let Some(rest) = line.split("阶段结束：").nth(1) {
                let mut parts = rest.split(" 耗时=");
                let stage = parts.next().unwrap_or("").trim().to_string();
                let spent = parts.next().unwrap_or("").trim().to_string();
                stages.push((stage, spent));
            }
            if line.contains("安装器状态：") {
                installer_states += 1;
                if let Some(rest) = line.split("最后进展=").nth(1) {
                    let token = rest.split_whitespace().next().unwrap_or("00:00");
                    let gap = mmss_secs(token);
                    max_progress_gap = max_progress_gap.max(gap);
                }
            }
            if line.contains("安装任务结束：") {
                result_line = line.split("安装任务结束：").nth(1).unwrap_or("").trim().to_string();
            }
        }
        let version_dir = paths::versions_dir().join(name);
        let install_json = version_dir.join("glaze").join("install.json");
        let dep_files = crate::mc::manifest::load(name).map(|m| m.files.len()).unwrap_or(0);
        let installer_log = paths::cache_dir()
            .join("loaders")
            .join("forge-1.21.7-57.0.3-installer.jar.log");
        let game_installer_log = paths::game_dir().join("forge-1.21.7-57.0.3-installer.jar.log");
        println!("ACCEPTANCE_METRIC files={files}");
        println!("ACCEPTANCE_METRIC bytes={bytes}");
        println!("ACCEPTANCE_METRIC retries={retries}");
        println!("ACCEPTANCE_METRIC elapsed_s={:.1}", elapsed.as_secs_f64());
        let avg = if elapsed.as_secs_f64() > 0.0 { bytes as f64 / elapsed.as_secs_f64() } else { 0.0 };
        println!("ACCEPTANCE_METRIC avg_Bps={avg:.0}");
        match min_file_bps {
            Some(bps) => println!("ACCEPTANCE_METRIC min_file_Bps={bps:.0}"),
            None => println!("ACCEPTANCE_METRIC min_file_Bps=无"),
        }
        println!("ACCEPTANCE_METRIC installer_state_lines={installer_states}");
        println!("ACCEPTANCE_METRIC max_progress_gap_s={max_progress_gap}");
        println!("ACCEPTANCE_METRIC result={result_line}");
        println!("ACCEPTANCE_METRIC dep_files={dep_files}");
        println!(
            "ACCEPTANCE_METRIC install_json={} installer_log_cache={} installer_log_game={}",
            install_json.exists(),
            installer_log.exists(),
            game_installer_log.exists()
        );
        for (stage, spent) in stages {
            println!("ACCEPTANCE_METRIC stage={stage} spent={spent}");
        }
        let _ = std::io::stdout().flush();
    }

    fn field_u64(text: &str, key: &str) -> Option<u64> {
        let rest = text.split(key).nth(1)?;
        let token = rest.split_whitespace().next()?.trim_end_matches('s');
        token.parse().ok()
    }

    fn field_f64(text: &str, key: &str) -> Option<f64> {
        let rest = text.split(key).nth(1)?;
        let token = rest.split_whitespace().next()?.trim_end_matches('s');
        token.parse().ok()
    }

    fn mmss_secs(token: &str) -> u64 {
        let mut parts = token.split(':');
        let mins = parts.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let secs = parts.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        mins * 60 + secs
    }
    #[tokio::test]
    #[ignore]
    async fn real_forge_installer_downloads() {
        let root = paths::init();
        let temp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Temp").canonicalize().unwrap();
        assert!(root.canonicalize().unwrap().starts_with(temp));
        assert!(!root.join("config.json").exists() && !paths::cache_dir().join("loaders").exists());
        for (mc, ver) in [("1.20", "46.0.14"), ("1.21.6", "56.0.9")] {
            let started = std::time::Instant::now();
            let prog = Progress::default();
            let path = prepare_forgelike(&Settings::default(), Kind::Forge, mc, ver, &prog)
                .await.unwrap();
            let size = std::fs::metadata(path).unwrap().len();
            assert_eq!(prog.snapshot(0).bytes_done, size);
            println!("Forge {mc}-{ver}: {size} bytes, {:?}", started.elapsed());
        }
    }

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
