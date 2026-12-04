//! loader 的子模块：instance

use super::*;

pub(crate) fn dir_names(dir: &Path) -> std::collections::HashSet<String> {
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
pub(crate) fn cleanup_new_dirs(dir: &Path, before: &std::collections::HashSet<String>) {
    for name in dir_names(dir) {
        if before.contains(&name) {
            continue;
        }
        let _ = std::fs::remove_dir_all(dir.join(name));
    }
}

/// 安装前有哪些版本带 `glaze/install.json`。
///
/// 取消/失败时要恢复到安装前的样子：原本没有清单的目录不能被这一次写的清单
/// “变成”启动器管理的版本（否则界面上会多一个幽灵版本）。
pub(crate) fn manifest_snapshot(dir: &Path) -> std::collections::HashSet<String> {
    dir_names(dir)
        .into_iter()
        .filter(|id| dir.join(id).join("glaze").join("install.json").exists())
        .collect()
}

/// 安装中途取消/失败时的回滚：删掉本次新建的版本目录，并还原安装清单的存在性。
pub(crate) fn rollback_install(
    dir: &Path,
    before_dirs: &std::collections::HashSet<String>,
    before_manifests: &std::collections::HashSet<String>,
) {
    for id in dir_names(dir) {
        let m = dir.join(&id).join("glaze").join("install.json");
        if !before_manifests.contains(&id) && m.exists() {
            let _ = std::fs::remove_file(m);
        }
    }
    cleanup_new_dirs(dir, before_dirs);
}

/// 装完的收尾：把底座原版 json 内联进实例 json、去掉 `inheritsFrom`，让实例自包含。
///
/// 对齐 PCL 的合并安装——`versions/` 里只留 `<原版>-<加载器>` 一个目录。底座只有在
/// “本次顺带装的”且“没有别的实例还靠它继承”时才会删；原版 json/jar 已经留在缓存里，
/// 以后给同一个原版装另一个加载器不用重下。
pub(crate) fn finalize_instance(mc: &str, name: &str, fresh_base: bool) -> Result<(), String> {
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
pub(crate) fn inline_base_json(mc: &str, name: &str) -> Result<bool, String> {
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
/// 目前没有调用点：新版安装流程产出的 json 已经是自包含的，这里留给仍在用旧实例的用户手动接入。
#[allow(dead_code)]
pub(crate) fn migrate_inherited_instances() -> usize {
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
pub(crate) fn merge_json(child: &serde_json::Value, parent: &serde_json::Value, name: &str, mc: &str) -> serde_json::Value {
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
pub(crate) fn base_referenced(mc: &str) -> bool {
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
pub(crate) fn carry_manifest(mc: &str, name: &str) {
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

pub(crate) fn write_manifest(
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
    use std::io::Write as _;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("glaze-rollback-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 在 `dir/<id>/glaze/install.json` 写一个最小清单
    fn touch_manifest(dir: &Path, id: &str) {
        let p = dir.join(id).join("glaze").join("install.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(p).unwrap();
        f.write_all(b"{}").unwrap();
    }

    #[test]
    fn rollback_removes_new_dirs_and_manifests() {
        let root = temp_dir("new");
        // 安装前：有一个用户自己的版本（没有清单）
        std::fs::create_dir_all(root.join("existing")).unwrap();
        let before_dirs = dir_names(&root);
        let before_manifests = manifest_snapshot(&root);

        // 安装中途：新建了带清单的实例 + 顺带装出的底座，还顺手给用户裸目录写了清单
        std::fs::create_dir_all(root.join("实例")).unwrap();
        touch_manifest(&root, "实例");
        std::fs::create_dir_all(root.join("1.20.1")).unwrap();
        touch_manifest(&root, "1.20.1");
        touch_manifest(&root, "existing");

        rollback_install(&root, &before_dirs, &before_manifests);

        // 本次新建的目录整个消失
        assert!(!root.join("实例").exists(), "取消后不能留下半成品实例");
        assert!(!root.join("1.20.1").exists(), "取消后不能留下底座版本");
        // 用户原有目录保留，但本次新写的清单要删掉（否则它会被当成已装版本）
        assert!(root.join("existing").is_dir(), "用户原有目录不能被删");
        assert!(
            !root.join("existing").join("glaze").join("install.json").exists(),
            "原本没有清单的目录不能被这一次写出来"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_keeps_pre_existing_manifests() {
        let root = temp_dir("keep");
        std::fs::create_dir_all(root.join("old")).unwrap();
        touch_manifest(&root, "old");
        let before_dirs = dir_names(&root);
        let before_manifests = manifest_snapshot(&root);

        // 安装过程中重新装了一遍 old（清单被覆盖），并新建一个实例
        touch_manifest(&root, "old");
        std::fs::create_dir_all(root.join("new")).unwrap();
        touch_manifest(&root, "new");

        rollback_install(&root, &before_dirs, &before_manifests);

        assert!(root.join("old").join("glaze").join("install.json").exists(), "原有清单不能删");
        assert!(!root.join("new").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}

