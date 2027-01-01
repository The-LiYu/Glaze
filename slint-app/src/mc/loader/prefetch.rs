//! loader 的子模块：prefetch
//!
//! Forge / NeoForge 安装器自己串行下载依赖库：一次一个文件、连接与读取超时各 5 秒，
//! 地址是官方 maven 或随机挑的 CreeperHost 镜像。冷装时绝大部分时间都耗在这一段。
//!
//! 这里先把安装器 jar 里 `install_profile.json`（spec 1 的 model）以及它引用的
//! `version.json` 列出的库，用启动器自己的并发下载器（按用户设置的下载源，另一个源兜底）
//! 落到 `libraries/` 下。安装器跑起来时每个库都命中「File exists: Checksum validated」，
//! 直接进 processor 阶段。

use super::*;
use std::fs::File;
use std::io::Read;

/// 安装器要用的一个库（install_profile / version.json 的 artifact 条目）
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LibArtifact {
    /// 相对 `libraries/` 的路径
    pub(crate) path: String,
    pub(crate) url: String,
    pub(crate) sha1: Option<String>,
    pub(crate) size: u64,
}

/// 一个 library 条目 -> artifact。老格式没有 `downloads.artifact` 时按 `url` + maven 坐标补。
fn artifact_from(lib: &serde_json::Value) -> Option<LibArtifact> {
    let name = lib.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
    let artifact = lib
        .get("downloads")
        .and_then(|d| d.get("artifact"))
        .filter(|a| a.is_object());

    if let Some(a) = artifact {
        let url = a.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
        // 空 url = 由安装器自己从 jar 里解出来（例如老版 Forge 的 universal jar），不用下
        if url.is_empty() {
            return None;
        }
        let path = a
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| Some(Library::maven_path(name)))?;
        let sha1 = a
            .get("sha1")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some(LibArtifact {
            path,
            url: url.to_string(),
            sha1,
            size: a.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
        });
    }

    // 老格式（spec 0）：只有 maven 基地址，路径按坐标拼
    let base = lib.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    if base.is_empty() || name.is_empty() {
        return None;
    }
    let path = Library::maven_path(name);
    Some(LibArtifact {
        url: format!("{}/{path}", base.trim_end_matches('/')),
        path,
        sha1: None,
        size: 0,
    })
}

fn push_libs(json: &serde_json::Value, out: &mut Vec<LibArtifact>) {
    let Some(list) = json.get("libraries").and_then(|v| v.as_array()) else {
        return;
    };
    for lib in list {
        if let Some(a) = artifact_from(lib) {
            if !out.iter().any(|x| x.path == a.path) {
                out.push(a);
            }
        }
    }
}

pub(crate) fn read_profile_text(entry: impl Read) -> Result<String, String> {
    let mut body = String::new();
    entry.take(net::MAX_METADATA_BYTES as u64 + 1).read_to_string(&mut body)
        .map_err(|e| format!("读取安装描述失败：{e}"))?;
    if body.len() > net::MAX_METADATA_BYTES {
        return Err("安装描述超过大小上限".into());
    }
    Ok(body)
}

/// 列出安装器会下载的全部库（install_profile + 它引用的 version.json，按路径去重）。
pub(crate) fn profile_artifacts(installer: &Path) -> Result<Vec<LibArtifact>, String> {
    let file = std::fs::File::open(installer).map_err(|e| format!("打开安装器失败：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("安装器不是有效 zip：{e}"))?;

    let entry = zip.by_name("install_profile.json")
        .map_err(|e| format!("安装器里没有 install_profile.json：{e}"))?;
    let text = read_profile_text(entry)?;
    let profile: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 install_profile.json 失败：{e}"))?;

    let mut out = Vec::new();
    push_libs(&profile, &mut out);

    // spec 1 用 `json` 指向版本描述；老格式没有这个字段，但包里通常带一份 version.json
    let json_name = profile
        .get("json")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();
    let candidates = if json_name.is_empty() {
        vec!["version.json".to_string()]
    } else {
        vec![json_name]
    };
    for name in candidates {
        let entry = match zip.by_name(&name) {
            Ok(entry) => entry,
            Err(zip::result::ZipError::FileNotFound) if profile["json"].as_str().is_none_or(str::is_empty) => continue,
            Err(e) => return Err(format!("读取安装器版本描述失败：{e}")),
        };
        let body = read_profile_text(entry)?;
        let json = serde_json::from_str(&body).map_err(|e| format!("解析安装器版本描述失败：{e}"))?;
        push_libs(&json, &mut out);
    }
    for artifact in &mut out {
        artifact.path = install::safe_fs::validate_relative(&artifact.path)?;
    }
    Ok(out)
}

/// 预下载安装器要用的库；返回实际提交的下载任务数。
///
/// 失败不致命：某个库拉不下来就交给安装器自己再试一次，别让整个安装因为预下载挂掉。
pub(crate) async fn prefetch_installer_libs(
    app: Option<&Emitter>,
    settings: &Settings,
    installer: &Path,
    mirror: &Mirror,
    prog: &Progress,
    label: &str,
) -> Result<usize, String> {
    let artifacts = profile_artifacts(installer)?;
    if artifacts.is_empty() {
        return Ok(0);
    }
    let libraries = paths::libraries_dir();
    let mut tasks = Vec::with_capacity(artifacts.len());
    for a in artifacts {
        let dest = install::safe_fs::install_path(&libraries, &a.path)?;
        tasks.push(DlTask::loader(mirror, &a.url, dest, a.sha1, a.size));
    }
    let n = tasks.len();
    prog.ensure_not_cancelled()?;
    prog.set_label(&format!("预下载 {label} 依赖库（{n} 个）"));
    let threads = settings.download_threads.max(1) as usize;
    if let Err(e) = net::download_all(app.cloned(), tasks, prog, threads).await {
        crate::log_warn!("[loader] 依赖库预取失败，交给安装器重试：{e}");
    }
    prog.ensure_not_cancelled()?;
    Ok(n)
}

/// 安装器眼里「原版 client jar」的版本号，形如 `1.20.1-20230612.114412`。
///
/// 它不以库的形式列在 `libraries` 里，只出现在 processor 的参数
/// `net.minecraft:client:<ver>:mappings@txt` 中；安装器自己按这个坐标去
/// `libraries/net/minecraft/client/<ver>/client-<ver>.jar` 找文件，找不到就直连
/// piston-data 下一个 20 多 MB 的 jar（国内只有几百 KB/s，是冷装第二慢的一段）。
pub(crate) fn client_lib_version(installer: &Path) -> Option<String> {
    let mut zip = zip::ZipArchive::new(File::open(installer).ok()?).ok()?;
    let text = read_profile_text(zip.by_name("install_profile.json").ok()?).ok()?;
    let key = "net.minecraft:client:";
    let mut rest = text.as_str();
    while let Some(i) = rest.find(key) {
        let tail = &rest[i + key.len()..];
        let ver: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .collect();
        if ver.starts_with(|c: char| c.is_ascii_digit()) {
            return Some(ver);
        }
        rest = tail;
    }
    None
}

/// 用启动器自己的镜像链路把原版 client jar 备到安装器期望的位置。
///
/// `versions/<mc>/<mc>.jar` 与安装器要的 `libraries/net/minecraft/client/<ver>/client-<ver>.jar`
/// 是同一个文件，只是落点不同；前者走启动器自己的下载链路（按设置的下载源），后者安装器直连 Mojang。
pub(crate) async fn seed_client_jar(
    app: Option<&Emitter>,
    settings: &Settings,
    merged: &VersionJson,
    mc: &str,
    installer: &Path,
    mirror: &Mirror,
    prog: &Progress,
) -> Result<(), String> {
    let Some(lib_ver) = client_lib_version(installer) else {
        return Ok(());
    };
    install::safe_fs::validate_segment(&lib_ver)?;
    let target = install::safe_fs::install_path(
        &paths::libraries_dir(),
        &format!("net/minecraft/client/{lib_ver}/client-{lib_ver}.jar"),
    )?;
    if target.exists() {
        return Ok(());
    }
    let vanilla = paths::versions_dir().join(mc).join(format!("{mc}.jar"));
    if !vanilla.exists() {
        let Some(client) = merged.downloads.as_ref().and_then(|d| d.client.as_ref()) else {
            return Ok(());
        };
        if client.url.is_empty() {
            return Ok(());
        }
        prog.ensure_not_cancelled()?;
        prog.set_label(&format!("准备原版 {mc} 游戏本体"));
        let threads = settings.download_threads.max(1) as usize;
        net::download_all(
            app.cloned(),
            vec![DlTask::loader(
                mirror,
                &client.url,
                vanilla.clone(),
                client.sha1.clone(),
                client.size.unwrap_or(0),
            )],
            prog,
            threads,
        )
        .await?;
    }
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    install::safe_fs::copy_atomic(&vanilla, &target, false).map_err(|e| format!("复制原版 jar 失败：{e}"))?;
    prog.ensure_not_cancelled()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    /// 测试产物落到仓库根的 Temp/（全局约定：不写系统临时目录）
    fn temp_dir(tag: &str) -> PathBuf {
        crate::util::temp_test_dir(&format!("prefetch-{tag}"))
    }

    fn build_installer(path: &Path, profile: &str, version: Option<&str>) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opt = SimpleFileOptions::default();
        zip.start_file("install_profile.json", opt).unwrap();
        zip.write_all(profile.as_bytes()).unwrap();
        if let Some(v) = version {
            zip.start_file("version.json", opt).unwrap();
            zip.write_all(v.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn installer_declared_output_takes_priority_over_guessed_name() {
        let dir = temp_dir("output");
        let jar = dir.join("installer.jar");
        build_installer(
            &jar,
            r#"{"json":"/version.json","version":"fallback"}"#,
            Some(r#"{"id":"custom-forge-output"}"#),
        );
        assert_eq!(
            super::super::installer_output_id(&jar, super::super::Kind::Forge, "1.20.1", "47"),
            "custom-forge-output"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn collects_profile_and_version_artifacts() {
        let dir = temp_dir("modern");
        let jar = dir.join("installer.jar");
        let profile = r#"{
            "spec": 1,
            "json": "/version.json",
            "libraries": [
                {"name":"a:b:1","downloads":{"artifact":{"path":"a/b/1/b-1.jar","url":"https://maven.minecraftforge.net/a/b/1/b-1.jar","sha1":"aa","size":5}}},
                {"name":"c:d:2","downloads":{"artifact":{"path":"c/d/2/d-2.jar","url":"","sha1":"bb","size":9}}}
            ]
        }"#;
        let version = r#"{
            "libraries": [
                {"name":"e:f:3","downloads":{"artifact":{"path":"e/f/3/f-3.jar","url":"https://maven.neoforged.net/releases/e/f/3/f-3.jar","sha1":"cc","size":7}}},
                {"name":"a:b:1","downloads":{"artifact":{"path":"a/b/1/b-1.jar","url":"https://maven.minecraftforge.net/a/b/1/b-1.jar","sha1":"aa","size":5}}}
            ]
        }"#;
        build_installer(&jar, profile, Some(version));
        let got = profile_artifacts(&jar).unwrap();
        // 空 url 的条目（安装器自己解出来的）跳过；同一个 path 只留一份
        assert_eq!(
            got,
            vec![
                LibArtifact {
                    path: "a/b/1/b-1.jar".into(),
                    url: "https://maven.minecraftforge.net/a/b/1/b-1.jar".into(),
                    sha1: Some("aa".into()),
                    size: 5,
                },
                LibArtifact {
                    path: "e/f/3/f-3.jar".into(),
                    url: "https://maven.neoforged.net/releases/e/f/3/f-3.jar".into(),
                    sha1: Some("cc".into()),
                    size: 7,
                },
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_installers_parse_if_present() {
        // 手工回归用：把真实的安装器 jar 放进 Temp/glaze-prefetch-real/ 就会解析一遍，
        // 校验 spec 1 的 `json` 指针与老格式的 maven 基地址分支都对得上
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("Temp").join("glaze-prefetch-real");
        for name in ["forge-installer.jar", "neoforge-installer.jar"] {
            let path = dir.join(name);
            if !path.exists() {
                continue;
            }
            let list = profile_artifacts(&path).unwrap();
            assert!(list.len() > 30, "{name} 只解析出 {} 个库", list.len());
            assert!(
                list.iter().all(|a| a.path.ends_with(".jar") || a.path.ends_with(".zip")),
                "{name} 有不是文件的路径：{:?}",
                list.iter().map(|a| &a.path).collect::<Vec<_>>()
            );
            assert!(list.iter().any(|a| !a.url.is_empty()));
        }
    }

    #[test]
    fn profile_rejects_incomplete_library_path() {
        let dir = temp_dir("path");
        let jar = dir.join("installer.jar");
        let profile = r#"{"libraries":[{"downloads":{"artifact":{"path":"lib/","url":"https://example.invalid/lib.jar"}}}]}"#;
        build_installer(&jar, profile, None);
        assert!(profile_artifacts(&jar).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_profile_uses_maven_base_url() {
        let dir = temp_dir("legacy");
        let jar = dir.join("installer.jar");
        let profile = r#"{
            "spec": 0,
            "libraries": [
                {"name":"net.minecraftforge:forge:1.12.2-14.23.5.2859","downloads":{"artifact":{"path":"x.jar","url":""}}},
                {"name":"net.minecraftforge:mergetool:1.1.5","url":"https://maven.minecraftforge.net"}
            ]
        }"#;
        build_installer(&jar, profile, None);
        let got = profile_artifacts(&jar).unwrap();
        assert_eq!(
            got,
            vec![LibArtifact {
                path: "net/minecraftforge/mergetool/1.1.5/mergetool-1.1.5.jar".into(),
                url: "https://maven.minecraftforge.net/net/minecraftforge/mergetool/1.1.5/mergetool-1.1.5.jar".into(),
                sha1: None,
                size: 0,
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
