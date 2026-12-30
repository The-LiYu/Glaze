//! loader 的子模块：instance

use super::*;

/// 装完的收尾：把底座原版 json 内联进实例 json、去掉 `inheritsFrom`，让实例自包含。
///
/// 对齐 PCL 的合并安装——`versions/` 里只留 `<原版>-<加载器>` 一个目录。底座只有在
/// “本次顺带装的”且“没有别的实例还靠它继承”时才会移出，非空目录保留在 Glaze-Recovery；
/// 原版 json/jar 已经留在缓存里，
/// 以后给同一个原版装另一个加载器不用重下。
pub(crate) fn finalize_instance(mc: &str, name: &str, base: Option<&install::CreatedDir>) -> Result<(), String> {
    crate::install_log::stage("收尾/写清单");
    let merged = inline_base_json(mc, name)?;
    let Some(base) = base else { return Ok(()) };
    if !merged || base_referenced(mc) {
        return Ok(());
    }
    base.verify()?;
    carry_manifest(mc, name)?;
    base.retire()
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
    base_referenced_in(&paths::versions_dir(), mc)
}

fn base_referenced_in(versions: &Path, mc: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(versions) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else { return true };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { return true };
        if install::resource_target::is_reparse(&meta) {
            return true;
        }
        if !meta.is_dir() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else { return true };
        if install::safe_fs::same_path(Path::new(&name), Path::new(mc)) {
            continue;
        }
        let json_path = entry.path().join(format!("{name}.json"));
        let Ok(text) = std::fs::read_to_string(&json_path) else { return true };
        let Ok(json) = serde_json::from_str::<VersionJson>(&text) else { return true };
        if json.id.trim().is_empty() {
            return true;
        }
        if json
            .inherits_from
            .as_deref()
            .map(str::trim)
            .is_some_and(|base| install::safe_fs::same_path(Path::new(base), Path::new(mc)))
        {
            return true;
        }
    }
    false
}

/// 底座的安装清单并进实例清单：底座目录移出后，“重补”还知道要检查哪些原版库
pub(crate) fn carry_manifest(mc: &str, name: &str) -> Result<(), String> {
    let Some(base) = manifest::load_checked(mc)? else { return Ok(()) };
    let mut inst = manifest::load_checked(name)?.ok_or_else(|| format!("无法读取实例 {name} 的安装清单"))?;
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
        manifest::write(name, &inst).map_err(|e| format!("合并实例 {name} 的安装清单失败：{e}"))?;
    }
    Ok(())
}

pub(crate) fn write_manifest(
    name: &str,
    kind: Kind,
    ver: &str,
    mc: &str,
    files: Vec<manifest::ManifestFile>,
) -> Result<(), String> {
    let (asset_index, asset_count) = match manifest::load_checked(mc)? {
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
        crate::util::temp_test_dir(&format!("rollback-{tag}"))
    }

    /// 在 `dir/<id>/glaze/install.json` 写一个最小清单
    fn touch_manifest(dir: &Path, id: &str) {
        let p = dir.join(id).join("glaze").join("install.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut f = std::fs::File::create(p).unwrap();
        f.write_all(b"{}").unwrap();
    }

    #[tokio::test]
    async fn repairing_existing_base_never_grants_cleanup() {
        // 游戏目录是进程全局状态，子进程隔离此用例与其他并行测试。
        let root = temp_dir("repair");
        if std::env::var_os("GLAZE_TEST_REPAIR_BASE").is_none() {
            let result = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg(std::thread::current().name().unwrap())
                .env("GLAZE_TEST_REPAIR_BASE", "1")
                .current_dir(&root)
                .output().unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        paths::set_game_root(root.to_str().unwrap());
        paths::set_cache_dir(root.to_str().unwrap());
        let versions = paths::versions_dir();
        let base = versions.join("1.20.1");
        std::fs::create_dir_all(base.join("saves")).unwrap();
        std::fs::write(base.join("saves/world"), b"keep").unwrap();
        std::fs::write(base.join("1.20.1.jar"), b"fixture").unwrap();
        std::fs::write(base.join("1.20.1.json"), r#"{"id":"1.20.1","assets":"missing"}"#).unwrap();
        assert!(install::missing_files("1.20.1") > 0);
        let owned = install::CreatedDir::reserve(base.clone()).unwrap();
        ensure_vanilla(None, &Settings::default(), "1.20.1", &Progress::default(), owned.is_some())
            .await.unwrap();
        assert!(!manifest::path("1.20.1").exists());
        // 模拟清单目录被普通文件占用，修复必须明确失败，不能误报完成。
        std::fs::write(base.join("glaze"), b"blocked").unwrap();
        let error = install::repair(None, &Settings::default(), "1.20.1", &Progress::default())
            .await.unwrap_err();
        assert!(error.contains("安装清单"), "{error}");
        assert_eq!(std::fs::read(base.join("glaze")).unwrap(), b"blocked");
        std::fs::remove_file(base.join("glaze")).unwrap();
        std::fs::create_dir(versions.join("modded")).unwrap();
        std::fs::write(
            install::version_json_path("modded"),
            r#"{"id":"modded","inheritsFrom":"1.20.1"}"#,
        ).unwrap();
        finalize_instance("1.20.1", "modded", owned.as_ref()).unwrap();
        assert!(install::read_local_version("modded").unwrap().inherits_from.is_none());
        assert_eq!(std::fs::read(base.join("saves/world")).unwrap(), b"keep");
        // 本次新建的底座只有在最后一个引用解除后才移出，保留外部写入。
        let fresh = install::CreatedDir::create(versions.join("fresh")).unwrap();
        std::fs::write(install::version_json_path("fresh"), r#"{"id":"fresh"}"#).unwrap();
        std::fs::write(versions.join("fresh/external"), b"keep").unwrap();
        for id in ["child-a", "child-b"] {
            std::fs::create_dir(versions.join(id)).unwrap();
            std::fs::write(install::version_json_path(id),
                format!(r#"{{"id":"{id}","inheritsFrom":"fresh"}}"#)).unwrap();
        }
        finalize_instance("fresh", "child-a", Some(&fresh)).unwrap();
        assert!(versions.join("fresh").is_dir());
        finalize_instance("fresh", "child-b", Some(&fresh)).unwrap();
        drop(fresh);
        assert!(!versions.join("fresh").exists());
        let recovered = std::fs::read_dir(root.join("Glaze-Recovery")).unwrap()
            .next().unwrap().unwrap().path();
        assert_eq!(std::fs::read(recovered.join("external")).unwrap(), b"keep");
        assert!(recovered.join("fresh.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn uncertain_and_case_variant_references_keep_base() {
        let versions = temp_dir("base-refs");
        std::fs::create_dir(versions.join("base")).unwrap();
        std::fs::write(versions.join("notes.txt"), b"ignore").unwrap();
        assert!(!base_referenced_in(&versions, "base"));
        let child = versions.join("child");
        std::fs::create_dir(&child).unwrap();
        assert!(base_referenced_in(&versions, "base"));
        let path = child.join("child.json");
        for text in ["{", "{}", r#"{"id":"child","inheritsFrom":"base"}"#] {
            std::fs::write(&path, text).unwrap();
            assert!(base_referenced_in(&versions, "base"));
        }
        std::fs::write(&path, r#"{"id":"child","inheritsFrom":"BASE"}"#).unwrap();
        assert_eq!(base_referenced_in(&versions, "base"), cfg!(windows));
        std::fs::write(&path, r#"{"id":"child","inheritsFrom":"other"}"#).unwrap();
        assert!(!base_referenced_in(&versions, "base"));
        std::fs::remove_dir_all(versions).unwrap();
    }

    #[test]
    fn rollback_only_removes_owned_dirs() {
        let game = temp_dir("new");
        let root = game.join("versions");
        touch_manifest(&root, "old");
        install::CreatedDir::create(root.join("empty")).unwrap().rollback();
        assert!(!root.join("empty").exists());
        assert!(!game.join("Glaze-Recovery").exists());
        let owned = install::CreatedDir::create(root.join("new")).unwrap();
        touch_manifest(&root, "new");
        std::fs::write(root.join("new/external.txt"), b"keep").unwrap();
        touch_manifest(&root, "other-forge");
        owned.rollback();
        assert!(!root.join("new").exists());
        let mut entries = std::fs::read_dir(game.join("Glaze-Recovery")).unwrap();
        let recovered = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none());
        drop(entries);
        assert_eq!(std::fs::read(recovered.join("external.txt")).unwrap(), b"keep");
        assert!(recovered.join("glaze/install.json").is_file());
        for id in ["old", "other-forge"] {
            assert!(root.join(id).join("glaze/install.json").is_file());
        }
        std::fs::remove_dir_all(game).unwrap();
    }

    #[test]
    fn blocked_recovery_keeps_original_directory() {
        let game = temp_dir("blocked-recovery");
        let versions = game.join("versions");
        std::fs::create_dir(&versions).unwrap();
        let owned = install::CreatedDir::create(versions.join("new")).unwrap();
        std::fs::write(versions.join("new/keep"), b"external").unwrap();
        std::fs::write(game.join("Glaze-Recovery"), b"blocked").unwrap();
        owned.rollback();
        assert_eq!(std::fs::read(versions.join("new/keep")).unwrap(), b"external");
        assert_eq!(std::fs::read(game.join("Glaze-Recovery")).unwrap(), b"blocked");
        std::fs::remove_dir_all(game).unwrap();
    }

    #[test]
    fn rollback_rejects_replaced_directory_after_relocation() {
        let root = temp_dir("replace");
        let mut owned = install::CreatedDir::create(root.join("produced")).unwrap();
        owned.relocate(root.join("target")).unwrap();
        std::fs::rename(root.join("target"), root.join("moved")).unwrap();
        touch_manifest(&root, "target");
        assert!(owned.retire().is_err());
        assert!(root.join("target/glaze/install.json").is_file());
        drop(owned);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn loader_rejects_base_name_before_install() {
        let result = super::super::install(
            None, &Settings::default(), Kind::Fabric, "23w01a", "test", " 23W01A ",
            &Progress::default(),
        ).await;
        assert!(result.unwrap_err().contains("原版版本号"));
    }
}
