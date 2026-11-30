//! `.mrpack`（Modrinth 整合包）导入
//!
//! 流程：读 `modrinth.index.json` → 按 `dependencies` 装原版 + 加载器（复用阶段 2）
//! → 解 `overrides/` 与 `client-overrides/` → 按 `files[]` 下资源 → 回写 `install.json`。
//!
//! 作者没授权分发的文件（`downloads` 为空）不会让整包失败：
//! 只记进 `files_missing`，同时写一份 `glaze/missing-files.txt` 让人手动放。

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use super::{install, loader, manifest};
use crate::net::{self, DlTask, Mirror, Progress};
use crate::paths;
use crate::settings::Settings;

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

pub async fn import(
    app: &AppHandle,
    settings: &Settings,
    pack_path: &Path,
    name_hint: &str,
    prog: &Progress,
) -> Result<PackReport, String> {
    prog.set_label("读取整合包");
    let file = std::fs::File::open(pack_path).map_err(|e| format!("打不开文件：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("不是有效的 mrpack / zip：{e}"))?;

    let index: PackIndex = {
        let mut entry = zip
            .by_name("modrinth.index.json")
            .map_err(|_| "这个包里没有 modrinth.index.json，可能不是 .mrpack".to_string())?;
        let mut text = String::new();
        entry
            .read_to_string(&mut text)
            .map_err(|e| format!("读 modrinth.index.json 失败：{e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("解析 modrinth.index.json 失败：{e}"))?
    };

    let mc = index
        .dependencies
        .get("minecraft")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "整合包没写 minecraft 依赖，不知道该装哪个原版".to_string())?;

    let name = pick_name(name_hint, &index.name);
    install::validate_name(&name)?;

    // 1. 原版 + 加载器
    let (loader_label, loader_ver);
    match detect_loader(&index.dependencies) {
        Some((kind, ver)) => {
            prog.set_label(&format!("安装 {} {}", kind.label(), mc));
            loader::install(app_opt(app), settings, kind, &mc, &ver, &name, prog).await?;
            loader_label = kind.label().to_string();
            loader_ver = ver;
        }
        None => {
            prog.set_label(&format!("安装原版 {mc}"));
            install::install(app_opt(app), settings, &mc, &name, prog).await?;
            loader_label = "无".into();
            loader_ver = String::new();
        }
    }

    let inst_dir = paths::instance_dir(&name, settings.version_isolation);
    std::fs::create_dir_all(&inst_dir).map_err(|e| format!("创建实例目录失败：{e}"))?;

    // 2. overrides / client-overrides
    prog.set_label("解压整合包配置");
    let overrides = extract_overrides(&mut zip, &inst_dir)?;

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
        let rel = f.path.replace('\\', "/");        let Some(dest) = safe_join(&inst_dir, &rel) else {
            missing.push(rel);
            continue;
        };
        let Some(url) = f.downloads.iter().find(|u| !u.trim().is_empty()) else {
            // 作者未授权分发
            missing.push(rel);
            continue;
        };
        let sha1 = f.hashes.get("sha1").cloned().filter(|s| !s.is_empty());
        tasks.push(DlTask::new(&mirror, url, dest, sha1, f.file_size));
    }

    prog.set_label("下载整合包文件");
    let tasks_len = tasks.len();
    if tasks_len > 0 {
        net::download_all(
            Some(app.clone()),
            tasks,
            prog,
            settings.download_threads as usize,
        )
        .await?;
    }

    // 4. 缺文件清单落盘，让人照着放
    if !missing.is_empty() {
        let list = paths::versions_dir()
            .join(&name)
            .join("glaze")
            .join("missing-files.txt");
        if let Some(dir) = list.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = format!(
            "以下文件作者没有授权自动分发，需要自己下载后放到对应位置：\n\n{}\n",
            missing.join("\n")
        );
        let _ = std::fs::write(&list, body);
    }

    // 5. 回写 install.json：source 记成 modpack，包名与版本一并留下
    let mut m = manifest::load(&name).unwrap_or_default();
    m.schema = 1;
    m.source = "modpack".into();
    m.pack_name = index.name.clone();
    m.pack_version = index.version_id.clone();
    if m.mc_version.trim().is_empty() {
        m.mc_version = mc.clone();
    }
    if m.base_id.trim().is_empty() {
        m.base_id = mc.clone();
    }
    if m.installed_at.trim().is_empty() {
        m.installed_at = manifest::now_iso();
    }
    manifest::write(&name, &m)?;

    // 6. 没写过备注的话，用包名当备注，列表里一眼能认出来
    if install::read_note(&inst_dir).is_empty() && !index.name.trim().is_empty() {
        let note = if index.version_id.trim().is_empty() {
            index.name.clone()
        } else {
            format!("{} {}", index.name.trim(), index.version_id.trim())
        };
        let _ = install::set_note(&name, &note);
    }

    Ok(PackReport {
        name,
        pack: index.name,
        pack_version: index.version_id,
        mc,
        loader: loader_label,
        loader_version: loader_ver,
        files_total: total,
        files_ok: tasks_len,
        files_missing: missing,
        overrides,
    })
}

fn app_opt(app: &AppHandle) -> Option<&AppHandle> {
    Some(app)
}

/// 把 `overrides/` 与 `client-overrides/` 摊到实例目录里，返回写了多少个文件
fn extract_overrides(
    zip: &mut zip::ZipArchive<std::fs::File>,
    inst_dir: &Path,
) -> Result<usize, String> {
    let mut count = 0usize;
    for i in 0..zip.len() {
        let mut entry = match zip.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.is_dir() {
            continue;
        }
        let raw = entry.name().replace('\\', "/");
        let rel = raw
            .strip_prefix("client-overrides/")
            .or_else(|| raw.strip_prefix("overrides/"))
            .map(|s| s.to_string());
        let Some(rel) = rel else { continue };
        let Some(dest) = safe_join(inst_dir, &rel) else { continue };
        if let Some(dir) = dest.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut buf = Vec::new();
        if entry.read_to_end(&mut buf).is_err() {
            continue;
        }
        if std::fs::write(&dest, &buf).is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
