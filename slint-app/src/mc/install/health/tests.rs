use super::*;
use crate::net::{DlTask, Progress, StagedDl};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

fn bytes_sha1(bytes: &[u8]) -> String {
    format!("{:x}", Sha1::digest(bytes))
}

fn bytes_sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn java_exe_name() -> &'static str {
    if cfg!(windows) {
        "java.exe"
    } else {
        "java"
    }
}

#[cfg(windows)]
fn make_dir_symlink(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_dir(target, link).is_ok()
}

#[cfg(not(windows))]
fn make_dir_symlink(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

fn tree(root: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.push((rel, "<dir>".into()));
                walk(&path, base, out);
            } else {
                let bytes = fs::read(&path).unwrap_or_default();
                out.push((rel, bytes_sha256(&bytes)));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    version: String,
    isolated: bool,
    java_dir: PathBuf,
    target: HealthTarget,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Fixture {
    fn new(tag: &str, version: &str, isolated: bool) -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Temp")
            .join(format!("g11-core-{tag}-{}", uuid::Uuid::new_v4().simple()));
        let root = base.join("root");
        fs::create_dir_all(root.join("versions").join(version)).unwrap();
        let java_dir = base.join("java");
        fs::create_dir_all(java_dir.join("bin")).unwrap();
        fs::write(java_dir.join("bin").join(java_exe_name()), b"").unwrap();
        fs::write(
            java_dir.join("release"),
            "JAVA_VERSION=\"21.0.1\"\nIMPLEMENTOR=\"Test\"\n",
        )
        .unwrap();
        let target = HealthTarget {
            game_root: root.clone(),
            version: version.to_string(),
            isolated,
            java_path: java_dir.to_string_lossy().to_string(),
            window_mode: "window".into(),
            width: 854,
            height: 480,
        };
        Self {
            base,
            root,
            version: version.to_string(),
            isolated,
            java_dir,
            target,
        }
    }

    fn target(&self) -> HealthTarget {
        self.target.clone()
    }

    fn path(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for seg in rel.split('/') {
            p.push(seg);
        }
        p
    }

    fn vdir(&self) -> PathBuf {
        self.root.join("versions").join(&self.version)
    }

    fn write_rel(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.path(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, bytes).unwrap();
        p
    }

    fn write_version(&self, name: &str, value: &Value) {
        let dir = self.root.join("versions").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{name}.json")),
            serde_json::to_vec_pretty(value).unwrap(),
        )
        .unwrap();
    }

    fn write_version_text(&self, name: &str, text: &str) {
        let dir = self.root.join("versions").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{name}.json")), text).unwrap();
    }

    fn set_java_release(&self, version: &str) {
        fs::write(
            self.java_dir.join("release"),
            format!("JAVA_VERSION=\"{version}\"\nIMPLEMENTOR=\"Test\"\n"),
        )
        .unwrap();
    }

    fn mods_dir(&self) -> PathBuf {
        if self.isolated {
            self.vdir().join("mods")
        } else {
            self.root.join("mods")
        }
    }

    fn add_mod<B: AsRef<[u8]>>(&self, name: &str, metadata: &[(&str, B)]) -> PathBuf {
        let bytes = make_jar(metadata);
        let p = self.mods_dir().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, bytes).unwrap();
        p
    }
}

fn make_jar<B: AsRef<[u8]>>(entries: &[(&str, B)]) -> Vec<u8> {
    use std::io::Cursor;
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opt = zip::write::SimpleFileOptions::default();
    for (name, bytes) in entries {
        w.start_file(*name, opt).unwrap();
        w.write_all(bytes.as_ref()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn fabric_mod(id: &str, version: &str, extra: Value) -> Vec<u8> {
    let mut v = json!({"schemaVersion": 1, "id": id, "version": version, "name": id});
    if let (Some(obj), Some(extra)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in extra {
            obj.insert(k.clone(), val.clone());
        }
    }
    serde_json::to_vec(&v).unwrap()
}

fn quilt_mod(id: &str, version: &str, extra: Value) -> Vec<u8> {
    let mut loader = json!({"id": id, "version": version});
    if let (Some(obj), Some(extra)) = (loader.as_object_mut(), extra.as_object()) {
        for (k, val) in extra {
            obj.insert(k.clone(), val.clone());
        }
    }
    serde_json::to_vec(&json!({"quilt_loader": loader})).unwrap()
}

fn base_version(libs: Vec<Value>, extra: Value) -> Value {
    let mut v = json!({
        "id": "1.20.1",
        "mainClass": "net.minecraft.client.main.Main",
        "clientVersion": "1.20.1",
        "assets": "5",
        "javaVersion": {"majorVersion": 21, "component": "java-runtime-delta"},
        "libraries": libs
    });
    if let (Some(obj), Some(extra)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in extra {
            obj.insert(k.clone(), val.clone());
        }
    }
    v
}

fn loader_lib(name: &str) -> Value {
    let rel = crate::mc::model::Library::maven_path(name);
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    let url_base = if name.starts_with("net.fabricmc") {
        "https://maven.fabricmc.net"
    } else if name.starts_with("org.quiltmc") {
        "https://maven.quiltmc.org"
    } else if name.starts_with("net.neoforged") {
        "https://maven.neoforged.net/releases"
    } else {
        "https://maven.minecraftforge.net"
    };
    json!({
        "name": name,
        "downloads": {"artifact": {
            "path": rel,
            "url": format!("{url_base}/{rel}"),
            "sha1": bytes_sha1(&bytes),
            "size": bytes.len()
        }}
    })
}

fn put_lib_file(f: &Fixture, name: &str) {
    let rel = crate::mc::model::Library::maven_path(name);
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    f.write_rel(&format!("libraries/{rel}"), &bytes);
}

fn simple_instance(tag: &str, version: &str, libs: Vec<Value>) -> Fixture {
    let f = Fixture::new(tag, version, true);
    let client = b"client-bytes".to_vec();
    let client_sha = bytes_sha1(&client);
    let mut v = base_version(libs, json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "downloads".into(),
            json!({"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{client_sha}/client.jar"),
                "sha1": client_sha,
                "size": client.len()
            }}),
        );
    }
    f.write_version(version, &v);
    f.write_rel(&format!("versions/{version}/{version}.jar"), &client);
    f
}

fn missing_libs_fixture(tag: &str, count: usize) -> (Fixture, Vec<(String, Vec<u8>)>) {
    let f = Fixture::new(tag, "1.20.1", true);
    let client = b"client-bytes".to_vec();
    let mut libs = Vec::new();
    let mut infos = Vec::new();
    for i in 0..count {
        let name = format!("com.example:lib{i}:1.0");
        let rel = crate::mc::model::Library::maven_path(&name);
        let data = format!("library-payload-{i}").into_bytes();
        let sha = bytes_sha1(&data);
        libs.push(json!({
            "name": name,
            "downloads": {"artifact": {
                "path": rel,
                "url": format!("https://libraries.minecraft.net/{rel}"),
                "sha1": sha,
                "size": data.len()
            }}
        }));
        infos.push((format!("libraries/{rel}"), data));
    }
    let v = base_version(
        libs,
        json!({
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
                "sha1": bytes_sha1(&client),
                "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    (f, infos)
}

fn missing_keys(plan: &HealthPlan) -> Vec<String> {
    plan.report()
        .issues
        .iter()
        .filter(|i| i.kind == HealthKind::FileMissing && i.action == HealthAction::DownloadMissing)
        .map(|i| i.key.clone())
        .collect()
}

#[derive(Clone)]
#[allow(dead_code)]
struct Rec {
    urls: Vec<String>,
    path: PathBuf,
    sha1: Option<String>,
    size: u64,
}

type Writer = Box<dyn FnMut(&StagedDl, &Progress) -> Result<(), String> + Send>;

fn fake_download(recs: Arc<Mutex<Vec<Rec>>>, mut writer: Writer) -> super::repair::DownloadFn {
    Box::new(move |tasks: Vec<StagedDl>, prog| {
        let recorded: Vec<Rec> = tasks
            .iter()
            .map(|t| Rec {
                urls: t.urls(),
                path: t.path.clone(),
                sha1: t.sha1.clone(),
                size: t.size,
            })
            .collect();
        recs.lock().unwrap().extend(recorded);
        Box::pin(async move {
            for t in &tasks {
                writer(t, &prog)?;
            }
            Ok(())
        })
    })
}

type PayloadMap = Arc<Mutex<HashMap<String, Vec<u8>>>>;

fn writer_from_map(map: PayloadMap) -> Writer {
    Box::new(move |t: &StagedDl, _p: &Progress| {
        let sha = t.sha1.clone().unwrap_or_default();
        let data = map
            .lock()
            .unwrap()
            .get(&sha)
            .cloned()
            .ok_or_else(|| format!("fake missing payload for {sha}"))?;
        t.write_staged_bytes(&data)
    })
}

fn repair_options() -> RepairOptions {
    RepairOptions {
        mirror: "official".into(),
        custom_mirror: String::new(),
        download_engine: "v2".into(),
        download_threads: 2,
    }
}

async fn run_fake(
    plan: HealthPlan,
    selected: Vec<String>,
    download: super::repair::DownloadFn,
) -> Result<RepairOutcome, HealthError> {
    let prog = Progress::default();
    super::repair::repair_selected_with_download(
        plan,
        selected,
        repair_options(),
        &prog,
        download,
    )
    .await
}

fn issues_of(plan: &HealthPlan, kind: HealthKind) -> Vec<&HealthIssue> {
    plan.report().issues.iter().filter(|i| i.kind == kind).collect()
}

#[test]
fn h01_complete_vanilla_is_clean_and_scan_is_read_only() {
    let f = Fixture::new("h01", "1.20.1", true);
    let client = b"client-jar-bytes".to_vec();
    let lib_name = "org.example:example:1.0";
    let lib_rel = crate::mc::model::Library::maven_path(lib_name);
    let lib_bytes = b"example-library".to_vec();
    let obj = b"asset-object-bytes".to_vec();
    let obj_hash = bytes_sha1(&obj);
    let index = serde_json::to_vec(&json!({
        "objects": {
            "minecraft/sounds/test.ogg": {"hash": obj_hash, "size": obj.len()}
        }
    }))
    .unwrap();
    let index_sha = bytes_sha1(&index);
    let v = base_version(
        vec![json!({
            "name": lib_name,
            "downloads": {"artifact": {
                "path": lib_rel,
                "url": format!("https://libraries.minecraft.net/{lib_rel}"),
                "sha1": bytes_sha1(&lib_bytes),
                "size": lib_bytes.len()
            }}
        })],
        json!({
            "assetIndex": {
                "id": "5",
                "url": format!("https://piston-meta.mojang.com/v1/packages/{index_sha}/5.json"),
                "sha1": index_sha,
                "size": index.len()
            },
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
                "sha1": bytes_sha1(&client),
                "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    f.write_rel(&format!("libraries/{lib_rel}"), &lib_bytes);
    f.write_rel("assets/indexes/5.json", &index);
    f.write_rel(
        &format!("assets/objects/{}/{}", &obj_hash[..2], obj_hash),
        &obj,
    );
    let before = tree(&f.root);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let after = tree(&f.root);
    assert_eq!(before, after, "扫描必须是只读的");
    assert_eq!(plan.report().summary.mc.as_deref(), Some("1.20.1"));
    assert_eq!(plan.report().summary.java_required, Some(21));
    assert!(plan.report().summary.java_requirement_explicit);
    assert!(plan.report().summary.files_checked >= 4);
    for issue in &plan.report().issues {
        assert!(
            issue.level != HealthLevel::Error,
            "完整原版实例不应有错误：{issue:?}"
        );
    }
    assert!(issues_of(&plan, HealthKind::FileMissing).is_empty());
}

#[test]
fn h02_version_json_missing_damaged_and_empty_are_diagnosed() {
    let f = Fixture::new("h02-missing", "1.20.1", true);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().summary.incomplete);
    assert!(!issues_of(&plan, HealthKind::VersionMetadata).is_empty());

    for (tag, text) in [("h02-damaged", "{bad json"), ("h02-empty", "{}")] {
        let f = Fixture::new(tag, "1.20.1", true);
        f.write_version_text("1.20.1", text);
        let plan = super::scan(f.target(), &Progress::default()).unwrap();
        assert!(plan.report().summary.incomplete, "{tag}");
        let meta = issues_of(&plan, HealthKind::VersionMetadata);
        assert!(!meta.is_empty(), "{tag} 应报告版本元数据问题");
    }
}

#[test]
fn h03_inheritance_chain_cycle_and_depth() {
    let f = Fixture::new("h03-normal", "child", true);
    let parent = base_version(
        vec![],
        json!({
            "id": "1.20.1",
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(b"parent-jar")),
                "sha1": bytes_sha1(b"parent-jar"),
                "size": b"parent-jar".len()
            }}
        }),
    );
    f.write_version("1.20.1", &parent);
    f.write_rel("versions/1.20.1/1.20.1.jar", b"parent-jar");
    let child = json!({"id": "child", "inheritsFrom": "1.20.1", "clientVersion": "1.20.1"});
    f.write_version("child", &child);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert_eq!(plan.report().summary.mc.as_deref(), Some("1.20.1"));
    assert!(issues_of(&plan, HealthKind::FileMissing).is_empty());

    let f = Fixture::new("h03-cycle", "a", true);
    f.write_version("a", &json!({"id": "a", "inheritsFrom": "b"}));
    f.write_version("b", &json!({"id": "b", "inheritsFrom": "a"}));
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().summary.incomplete);
    assert!(plan
        .report()
        .issues
        .iter()
        .any(|i| i.key.contains("cycle") && i.kind == HealthKind::VersionMetadata));

    let f = Fixture::new("h03-depth", "v0", true);
    for i in 0..129 {
        if i + 1 < 129 {
            f.write_version(
                &format!("v{i}"),
                &json!({"id": format!("v{i}"), "inheritsFrom": format!("v{}", i + 1)}),
            );
        } else {
            f.write_version(&format!("v{i}"), &json!({"id": format!("v{i}")}));
        }
    }
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().summary.incomplete);
    assert!(plan
        .report()
        .issues
        .iter()
        .any(|i| i.key.contains("depth")));
}

#[test]
fn h04_h05_client_jar_inheritance_uses_actual_startup_jar() {
    let f = Fixture::new("h04", "child", true);
    let parent_jar = b"parent-client";
    let parent = base_version(
        vec![],
        json!({
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(parent_jar)),
                "sha1": bytes_sha1(parent_jar),
                "size": parent_jar.len()
            }}
        }),
    );
    f.write_version("1.20.1", &parent);
    f.write_rel("versions/1.20.1/1.20.1.jar", parent_jar);
    f.write_version(
        "child",
        &json!({"id": "child", "inheritsFrom": "1.20.1"}),
    );
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(issues_of(&plan, HealthKind::FileMissing).is_empty());

    let f = Fixture::new("h05", "child", true);
    f.write_version("1.20.1", &parent);
    f.write_rel("versions/1.20.1/1.20.1.jar", parent_jar);
    f.write_version(
        "child",
        &json!({"id": "child", "inheritsFrom": "1.20.1"}),
    );
    f.write_rel("versions/child/child.jar", b"child-custom-jar");
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!plan
        .report()
        .issues
        .iter()
        .any(|i| i.kind == HealthKind::FileDamaged && i.files.iter().any(|f| f.contains("child.jar"))));
}

#[test]
fn h06_custom_instance_dir_does_not_guess_mc_or_loader() {
    let f = Fixture::new("h06", "我的实例", true);
    let client = b"client".to_vec();
    let v = json!({
        "id": "1.20.1",
        "mainClass": "net.minecraft.client.main.Main",
        "downloads": {"client": {
            "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
            "sha1": bytes_sha1(&client),
            "size": client.len()
        }}
    });
    f.write_version("我的实例", &v);
    f.write_rel("versions/我的实例/我的实例.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert_eq!(plan.report().summary.mc.as_deref(), Some("1.20.1"));
    assert!(plan.report().summary.loader.is_none());
}

#[test]
fn h07_rules_features_and_dep_key_match_launch() {
    let f = Fixture::new("h07", "1.20.1", true);
    let client = b"client".to_vec();
    let present = b"asm-new".to_vec();
    let rel_old = crate::mc::model::Library::maven_path("com.example:asm:9.6");
    let rel_new = crate::mc::model::Library::maven_path("com.example:asm:9.10");
    let rel_linux = crate::mc::model::Library::maven_path("com.example:linuxonly:1");
    let rel_feat_off = crate::mc::model::Library::maven_path("com.example:featoff:1");
    let rel_feat_on = crate::mc::model::Library::maven_path("com.example:featon:1");
    let featon_bytes = b"feature-lib".to_vec();
    let v = json!({
        "id": "1.20.1",
        "mainClass": "net.minecraft.client.main.Main",
        "clientVersion": "1.20.1",
        "downloads": {"client": {
            "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
            "sha1": bytes_sha1(&client),
            "size": client.len()
        }},
        "libraries": [
            {"name":"com.example:asm:9.6","downloads":{"artifact":{
                "path": rel_old,
                "url": format!("https://libraries.minecraft.net/{rel_old}"),
                "sha1": bytes_sha1(b"old"), "size": 3
            }}},
            {"name":"com.example:asm:9.10","downloads":{"artifact":{
                "path": rel_new,
                "url": format!("https://libraries.minecraft.net/{rel_new}"),
                "sha1": bytes_sha1(&present), "size": present.len()
            }}},
            {"name":"com.example:linuxonly:1","rules":[{"action":"allow","os":{"name":"linux"}}],
             "downloads":{"artifact":{
                "path": rel_linux,
                "url": format!("https://libraries.minecraft.net/{rel_linux}"),
                "sha1": bytes_sha1(b"linux"), "size": 5
            }}},
            {"name":"com.example:featoff:1","rules":[{"action":"allow","features":{"has_custom_resolution":false}}],
             "downloads":{"artifact":{
                "path": rel_feat_off,
                "url": format!("https://libraries.minecraft.net/{rel_feat_off}"),
                "sha1": bytes_sha1(b"off"), "size": 3
            }}},
            {"name":"com.example:featon:1","rules":[{"action":"allow","features":{"has_custom_resolution":true}}],
             "downloads":{"artifact":{
                "path": rel_feat_on,
                "url": format!("https://libraries.minecraft.net/{rel_feat_on}"),
                "sha1": bytes_sha1(&featon_bytes), "size": featon_bytes.len()
            }}}
        ]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    f.write_rel(&format!("libraries/{rel_new}"), &present);
    f.write_rel(&format!("libraries/{rel_feat_on}"), &featon_bytes);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let missing = issues_of(&plan, HealthKind::FileMissing);
    assert!(missing.is_empty(), "{:?}", missing);
    for name in ["asm:9.6", "linuxonly", "featoff"] {
        assert!(!plan.report().issues.iter().any(|i| i.files.iter().any(|f| f.contains(name))), "{name}");
    }
}

#[test]
fn h08_h09_h10_h11_file_and_asset_diagnostics() {
    let f = Fixture::new("h08", "1.20.1", true);
    let client = b"client".to_vec();
    let missing_lib = b"missing-lib".to_vec();
    let damaged_lib = b"damaged-lib".to_vec();
    let rel_missing = crate::mc::model::Library::maven_path("com.example:missing:1");
    let rel_damaged = crate::mc::model::Library::maven_path("com.example:damaged:1");
    let rel_unknown = crate::mc::model::Library::maven_path("com.example:unknown:1");
    let rel_invalid = crate::mc::model::Library::maven_path("com.example:invalidhash:1");
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[
            {"name":"com.example:missing:1","downloads":{"artifact":{"path":rel_missing,"url":format!("https://libraries.minecraft.net/{rel_missing}"),"sha1":bytes_sha1(&missing_lib),"size":missing_lib.len()}}},
            {"name":"com.example:damaged:1","downloads":{"artifact":{"path":rel_damaged,"url":format!("https://libraries.minecraft.net/{rel_damaged}"),"sha1":bytes_sha1(&damaged_lib),"size":damaged_lib.len()}}},
            {"name":"com.example:unknown:1","downloads":{"artifact":{"path":rel_unknown,"url":format!("https://libraries.minecraft.net/{rel_unknown}")}}},
            {"name":"com.example:invalidhash:1","downloads":{"artifact":{"path":rel_invalid,"url":format!("https://libraries.minecraft.net/{rel_invalid}"),"sha1":"not-a-sha1","size":5}}}
        ]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    f.write_rel(&format!("libraries/{rel_damaged}"), b"wrong-content");
    f.write_rel(&format!("libraries/{rel_unknown}"), b"unknown-content");
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let missing = issues_of(&plan, HealthKind::FileMissing);
    let missing_lib_issue = missing.iter().find(|i| i.files.iter().any(|f| f.contains("missing-1.jar"))).unwrap();
    assert_eq!(missing_lib_issue.action, HealthAction::DownloadMissing);
    let invalid_issue = missing.iter().find(|i| i.files.iter().any(|f| f.contains("invalidhash-1.jar"))).unwrap();
    assert_eq!(invalid_issue.action, HealthAction::None);
    let damaged = issues_of(&plan, HealthKind::FileDamaged);
    assert!(damaged.iter().any(|i| i.files.iter().any(|f| f.contains("damaged-1.jar"))));
    assert!(issues_of(&plan, HealthKind::FileUnknown).iter().any(|i| i.level == HealthLevel::Unknown && i.files.iter().any(|f| f.contains("unknown-1.jar"))));
    let jar = make_jar(&[("example.class", b"test")]);
    f.write_rel(&format!("libraries/{rel_unknown}"), &jar);
    let verified = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(verified.report().issues.iter().any(|i| i.level == HealthLevel::Info
        && i.title.contains("CRC") && i.files.iter().any(|f| f.contains("unknown-1.jar"))));

    // 索引缺失：只报索引缺失 + 资源对象未检查，不虚构大批缺失对象
    let f = Fixture::new("h10", "1.20.1", true);
    let client = b"client".to_vec();
    let v = base_version(
        vec![],
        json!({
            "assetIndex": {
                "id": "5",
                "url": format!("https://piston-meta.mojang.com/v1/packages/{}/5.json", bytes_sha1(b"index-payload")),
                "sha1": bytes_sha1(b"index-payload"),
                "size": b"index-payload".len()
            },
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
                "sha1": bytes_sha1(&client), "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().summary.incomplete);
    let missing = issues_of(&plan, HealthKind::FileMissing);
    assert!(missing.iter().any(|i| i.files.iter().any(|f| f == "assets/indexes/5.json")));
    assert!(!plan.report().issues.iter().any(|i| i.files.iter().any(|f| f.starts_with("assets/objects/"))));

    // 相同哈希多名称：一个物理修复目标
    let f = Fixture::new("h11", "1.20.1", true);
    let client = b"client".to_vec();
    let obj = b"shared-asset".to_vec();
    let hash = bytes_sha1(&obj);
    let index = serde_json::to_vec(&json!({
        "objects": {
            "a/one.ogg": {"hash": hash, "size": obj.len()},
            "b/two.ogg": {"hash": hash, "size": obj.len()}
        }
    }))
    .unwrap();
    let v = base_version(
        vec![],
        json!({
            "assetIndex": {
                "id": "5",
                "url": format!("https://piston-meta.mojang.com/v1/packages/{}/5.json", bytes_sha1(&index)),
                "sha1": bytes_sha1(&index), "size": index.len()
            },
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
                "sha1": bytes_sha1(&client), "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    f.write_rel("assets/indexes/5.json", &index);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    assert_eq!(keys.len(), 1, "相同哈希只应有一个物理修复目标：{keys:?}");
    let preview = super::preview_repair(&plan, &keys).unwrap();
    assert_eq!(preview.keys, keys);
    assert_eq!(preview.files.len(), 1);
    assert_eq!(preview.total_bytes, obj.len() as u64);
}

#[test]
fn h12_h13_java_checks_are_read_only_and_honest() {
    let f = Fixture::new("h12", "1.21.1", true);
    let client = b"client".to_vec();
    let v = json!({
        "id":"1.21.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.21.1",
        "javaVersion":{"majorVersion":21,"component":"java-runtime-delta"},
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}}
    });
    f.write_version("1.21.1", &v);
    f.write_rel("versions/1.21.1/1.21.1.jar", &client);
    f.set_java_release("17.0.1");
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let mismatch = issues_of(&plan, HealthKind::JavaMismatch);
    assert!(!mismatch.is_empty());
    assert!(mismatch[0].evidence.contains("明确声明"));
    assert_eq!(plan.report().summary.java_required, Some(21));
    assert!(plan.report().summary.java_requirement_explicit);

    // 无 release：只说明无法读取声明，不执行 Java
    fs::remove_file(f.java_dir.join("release")).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(issues_of(&plan, HealthKind::JavaUnknown).iter().any(|i| i.evidence.contains("release")));

    // 推算要求 + 不匹配
    let f = Fixture::new("h12-infer", "1.20.1", true);
    let client = b"client".to_vec();
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}}
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    f.set_java_release("16.0.1");
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert_eq!(plan.report().summary.java_required, Some(17));
    assert!(!plan.report().summary.java_requirement_explicit);
    assert!(issues_of(&plan, HealthKind::JavaMismatch).iter().any(|i| i.evidence.contains("推算")));

    // 实例配置损坏必须诊断
    let cfg_path = f.write_rel("versions/1.20.1/glaze/config.json", b"{broken");
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().issues.iter().any(|i| i.key == "metadata/instance-config/damaged"));
    fs::remove_file(&cfg_path).unwrap();

    // 手动路径失效与无本地候选
    let mut t = f.target();
    t.java_path = f.base.join("missing-java").to_string_lossy().to_string();
    let plan = super::scan(t, &Progress::default()).unwrap();
    assert!(issues_of(&plan, HealthKind::JavaMissing).iter().any(|i| i.key == "java/manual-path/missing"));
    assert!(issues_of(&plan, HealthKind::JavaUnknown).iter().any(|i| i.key == "java/runtime/absent"));
}

#[test]
fn h14_h15_loader_detection_conflict_and_manifest_cross_check() {
    for (tag, mc, lib, expect_kind, expect_ver) in [
        ("h14-fabric", "1.20.1", "net.fabricmc:fabric-loader:0.16.0", "Fabric", "0.16.0"),
        ("h14-quilt", "1.20.1", "org.quiltmc:quilt-loader:0.27.0", "Quilt", "0.27.0"),
        ("h14-forge", "1.20.1", "net.minecraftforge:forge:1.20.1-47.2.0", "Forge", "47.2.0"),
        ("h14-neo", "1.21.1", "net.neoforged:neoforge:21.1.72", "NeoForge", "21.1.72"),
    ] {
        let f = Fixture::new(tag, mc, true);
        let client = b"client".to_vec();
        let v = json!({
            "id": mc, "mainClass":"net.minecraft.client.main.Main", "clientVersion": mc,
            "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
            "libraries":[loader_lib(lib)]
        });
        f.write_version(mc, &v);
        f.write_rel(&format!("versions/{mc}/{mc}.jar"), &client);
        put_lib_file(&f, lib);
        let plan = super::scan(f.target(), &Progress::default()).unwrap();
        assert_eq!(plan.report().summary.loader.as_deref(), Some(expect_kind), "{tag}");
        assert_eq!(plan.report().summary.loader_version.as_deref(), Some(expect_ver), "{tag}");
    }

    // 多加载器冲突
    let f = Fixture::new("h15-conflict", "1.20.1", true);
    let client = b"client".to_vec();
    let fabric = "net.fabricmc:fabric-loader:0.16.0";
    let forge = "net.minecraftforge:forge:1.20.1-47.2.0";
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[loader_lib(fabric), loader_lib(forge)]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    put_lib_file(&f, fabric);
    put_lib_file(&f, forge);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!issues_of(&plan, HealthKind::LoaderConflict).is_empty());
    assert!(plan.report().summary.loader.is_none());

    // 过期安装清单与实际启动库矛盾
    f.write_rel(
        "versions/1.20.1/glaze/install.json",
        &serde_json::to_vec(&json!({
            "schema": 1, "source": "loader", "loader": {"kind": "forge", "version": "47.2.0"},
            "base_id": "1.20.1", "mc_version": "1.20.1", "installed_at": "2026-01-01T00:00:00Z",
            "asset_index": "5", "asset_count": 0, "files": []
        }))
        .unwrap(),
    );
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().issues.iter().any(|i| i.key.contains("manifest-mismatch") || i.kind == HealthKind::LoaderConflict));
    assert!(plan.report().summary.loader.is_none());

    // 仅启动类线索
    let f = Fixture::new("h15-clue", "1.20.1", true);
    f.write_version(
        "1.20.1",
        &json!({"id":"1.20.1","mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient","clientVersion":"1.20.1"}),
    );
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().summary.loader.is_none());
    assert!(plan.report().issues.iter().any(|i| i.key.contains("main-class-clue")));

    // 过期安装清单与实际 Fabric 启动库矛盾
    let f = fabric_loader_fixture("h15-stale");
    f.write_rel(
        "versions/1.20.1/glaze/install.json",
        &serde_json::to_vec(&json!({
            "schema": 1, "source": "loader", "loader": {"kind": "forge", "version": "47.2.0"},
            "base_id": "1.20.1", "mc_version": "1.20.1", "installed_at": "2026-01-01T00:00:00Z",
            "asset_index": "5", "asset_count": 0, "files": []
        }))
        .unwrap(),
    );
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().issues.iter().any(|i| i.key == "metadata/loader/manifest-mismatch"));
    assert!(plan.report().summary.loader.is_none());
}

fn fabric_loader_fixture(tag: &str) -> Fixture {
    let f = Fixture::new(tag, "1.20.1", true);
    let client = b"client".to_vec();
    let lib = "net.fabricmc:fabric-loader:0.16.0";
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[loader_lib(lib)]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    put_lib_file(&f, lib);
    f
}

fn quilt_loader_fixture(tag: &str) -> Fixture {
    let f = Fixture::new(tag, "1.20.1", true);
    let client = b"client".to_vec();
    let lib = "org.quiltmc:quilt-loader:0.27.0";
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[loader_lib(lib)]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    put_lib_file(&f, lib);
    f
}

#[test]
fn quilt_metadata_simple_dependency_is_supported() {
    let f = quilt_loader_fixture("quilt-deps");
    let q = quilt_mod(
        "q",
        "1.0",
        json!({
            "depends": [{"id": "missingq", "versions": ">=1.0"}],
            "provides": [{"id": "qalias", "version": "1.0"}]
        }),
    );
    f.add_mod("q.jar", &[("quilt.mod.json", &q)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let missing = issues_of(&plan, HealthKind::MissingDependency);
    assert_eq!(missing.len(), 1, "{:?}", missing);
    assert!(missing[0].evidence.contains("missingq"));
}

fn forge_loader_fixture(tag: &str) -> Fixture {
    let f = Fixture::new(tag, "1.20.1", true);
    let client = b"client".to_vec();
    let lib = "net.minecraftforge:forge:1.20.1-47.2.0";
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[loader_lib(lib)]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    put_lib_file(&f, lib);
    f
}

#[test]
fn h16_h17_h18_mod_metadata_and_duplicates() {
    let f = fabric_loader_fixture("h16");
    f.add_mod("a.jar", &[("fabric.mod.json", &fabric_mod("same", "1.0", json!({})))]);
    f.add_mod("b.jar", &[("fabric.mod.json", &fabric_mod("same", "2.0", json!({})))]);
    f.add_mod("a.jar.disabled", &[("fabric.mod.json", &fabric_mod("same", "9.9", json!({})))]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let dup = issues_of(&plan, HealthKind::DuplicateModId);
    assert_eq!(dup.len(), 1);
    assert_eq!(dup[0].files.len(), 2);
    assert!(!dup[0].files.iter().any(|x| x.contains("disabled")));
    assert_eq!(plan.report().summary.mods_checked, 2);

    // 同一 JAR 内多个合法 ID 分开记录，不产生虚假重复
    let f = forge_loader_fixture("h17");
    let toml = br#"
modLoader="javafml"
loaderVersion="[47,)"
license="MIT"
[[mods]]
modId="one"
version="1.0"
[[mods]]
modId="two"
version="1.0"
"#;
    f.add_mod("multi.jar", &[("META-INF/mods.toml", toml)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(issues_of(&plan, HealthKind::DuplicateModId).is_empty());
    assert!(issues_of(&plan, HealthKind::MetadataUnknown).is_empty());

    // 坏 ZIP、文件名回退、损坏 TOML、重复元数据条目
    let f = fabric_loader_fixture("h18-bad");
    let bad = f.mods_dir().join("sodium.jar");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, b"not a zip").unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!issues_of(&plan, HealthKind::MetadataUnknown).is_empty());
    assert!(issues_of(&plan, HealthKind::DuplicateModId).is_empty());
    assert!(plan.report().summary.mods_unknown >= 1);
    assert!(plan.report().summary.incomplete);

    let f = forge_loader_fixture("h18-toml");
    f.add_mod("bad.jar", &[("META-INF/mods.toml", b"mods = [")]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!issues_of(&plan, HealthKind::MetadataUnknown).is_empty());
    assert!(issues_of(&plan, HealthKind::DuplicateModId).is_empty());

    let f = fabric_loader_fixture("h18-nometa");
    f.add_mod("fallback-name.jar", &[("other.txt", b"hi")]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!issues_of(&plan, HealthKind::MetadataUnknown).is_empty());

    // 重复元数据条目
    let f = fabric_loader_fixture("h18-dupentry");
    let p = f.mods_dir().join("dup.jar");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut w = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
    let opt = zip::write::SimpleFileOptions::default();
    let text = fabric_mod("dup", "1.0", json!({}));
    w.start_file("fabric.mod.json", opt).unwrap();
    w.write_all(&text).unwrap();
    // The writer correctly rejects duplicate names; mutate only the two
    // equal-length name fields in the synthetic archive to exercise the reader.
    w.start_file("fabric.m0d.json", opt).unwrap();
    w.write_all(&text).unwrap();
    drop(w.finish().unwrap());
    let mut archive = fs::read(&p).unwrap();
    let alias = b"fabric.m0d.json";
    let offsets: Vec<_> = archive.windows(alias.len()).enumerate()
        .filter_map(|(i, x)| (x == alias).then_some(i)).collect();
    assert_eq!(offsets.len(), 2);
    for i in offsets {
        archive[i..i + alias.len()].copy_from_slice(b"fabric.mod.json");
    }
    fs::write(&p, archive).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!issues_of(&plan, HealthKind::MetadataUnknown).is_empty());
}

#[test]
fn h21_version_range_three_state() {
    use super::mods::{eval_range, parse_range};
    use super::mods::Verdict;
    let any = parse_range("*");
    assert_eq!(eval_range(&any, None), Verdict::Match);
    let simp = parse_range(">=1.0.0 <2.0.0");
    assert_eq!(eval_range(&simp, Some("1.5.0")), Verdict::Match);
    assert_eq!(eval_range(&simp, Some("2.0.0")), Verdict::Mismatch);
    assert_eq!(eval_range(&simp, None), Verdict::Unknown);
    let mvn = parse_range("[1.0,2.0)");
    assert_eq!(eval_range(&mvn, Some("1.0")), Verdict::Match);
    assert_eq!(eval_range(&mvn, Some("2.0")), Verdict::Mismatch);
    let open = parse_range("(1.0,2.0)");
    assert_eq!(eval_range(&open, Some("1.0")), Verdict::Mismatch);
    for raw in ["[1.0,2.0),[3.0,)", "~1.2.3", ">=${version}", "latest", "1.x", "^1.2"] {
        assert_eq!(eval_range(&parse_range(raw), Some("1.2.3")), Verdict::Unknown, "{raw}");
    }
    assert_eq!(eval_range(&simp, Some("1.5.0-beta")), Verdict::Unknown);
    assert_eq!(eval_range(&parse_range("1.2.3"), Some("1.2.3")), Verdict::Match);
}

#[test]
fn fabric_nested_provider_and_version_alternatives() {
    let f = fabric_loader_fixture("fabric-nested-ok");
    let a = fabric_mod("consumer", "1.0", json!({"depends": {
        "inner": ">=4.2.0", "minecraft": ["1.19", "1.20.x"], "bundle": ">=2.0- <2.1-"
    }}));
    let b = fabric_mod("bundle", "2.0", json!({"jars": [{"file": "inner.jar"}]}));
    let inner = make_jar(&[("fabric.mod.json", fabric_mod("inner", "4.2.1+build", json!({})))]);
    f.add_mod("a.jar", &[("fabric.mod.json", &a)]);
    f.add_mod("b.jar", &[("fabric.mod.json", &b), ("inner.jar", &inner)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert_eq!(plan.report().summary.mods_checked, 2);
    assert!(!plan.report().issues.iter().any(|i| i.key.starts_with("mods/nested/") || i.key.starts_with("deps/")));
}

#[test]
fn h19_h20_mod_dependencies_optional_side_provides_nested() {
    let f = fabric_loader_fixture("h19");
    let a = fabric_mod(
        "a",
        "1.0",
        json!({
            "depends": {
                "b": "*",
                "fabricloader": ">=0.16.0",
                "minecraft": ">=1.20"
            },
            "recommends": {"rec": "*"},
            "suggests": {"sug": "*"}
        }),
    );
    f.add_mod("a.jar", &[("fabric.mod.json", &a)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let missing = issues_of(&plan, HealthKind::MissingDependency);
    assert_eq!(missing.len(), 1, "{:?}", missing);
    assert_eq!(missing[0].level, HealthLevel::Error);
    assert!(missing[0].evidence.contains("b"));

    // provides 别名参与存在性；版本证据不足保持未知
    let f = fabric_loader_fixture("h20-provides");
    let a = fabric_mod(
        "a",
        "1.0",
        json!({"depends": {"alias-star": "*", "alias-ver": ">=1.0"}}),
    );
    let b = fabric_mod("b", "2.0", json!({"provides": ["alias-star", "alias-ver"]}));
    f.add_mod("a.jar", &[("fabric.mod.json", &a)]);
    f.add_mod("b.jar", &[("fabric.mod.json", &b)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(issues_of(&plan, HealthKind::MissingDependency).is_empty());
    let incompat = issues_of(&plan, HealthKind::IncompatibleDependency);
    assert!(incompat.iter().any(|i| i.level == HealthLevel::Unknown && i.evidence.contains("alias-ver")));

    // 嵌套 JAR：不武断断言缺失
    let f = fabric_loader_fixture("h20-nested");
    let a = fabric_mod("a", "1.0", json!({"depends": {"inner": "*"}}));
    let b = fabric_mod("b", "2.0", json!({"jars": [{"file": "inner.jar"}]}));
    f.add_mod("a.jar", &[("fabric.mod.json", &a)]);
    f.add_mod("b.jar", &[("fabric.mod.json", &b)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let missing = issues_of(&plan, HealthKind::MissingDependency);
    assert!(missing.iter().any(|i| i.level == HealthLevel::Unknown));
    assert!(missing.iter().all(|i| i.level != HealthLevel::Error));
    assert!(plan.report().issues.iter().any(|i| i.key.contains("mods/nested/")));

    // Forge side=SERVER 不作为客户端缺失；mandatory=false 不缺失
    let f = forge_loader_fixture("h19-forge");
    let toml = br#"
modLoader="javafml"
loaderVersion="[47,)"
license="MIT"
[[mods]]
modId="a"
version="1.0"
[[dependencies.a]]
modId="serveronly"
mandatory=true
versionRange="*"
ordering="NONE"
side="SERVER"
[[dependencies.a]]
modId="optionaldep"
mandatory=false
versionRange="*"
ordering="NONE"
side="BOTH"
[[dependencies.a]]
modId="clientreq"
mandatory=true
versionRange="[1.0,2.0)"
ordering="NONE"
side="CLIENT"
"#;
    f.add_mod("a.jar", &[("META-INF/mods.toml", toml)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let missing = issues_of(&plan, HealthKind::MissingDependency);
    assert_eq!(missing.len(), 1, "{:?}", missing);
    assert!(missing[0].evidence.contains("clientreq"));
}

#[test]
fn h22_declared_conflicts_definite_and_potential() {
    let f = fabric_loader_fixture("h22");
    let a = fabric_mod("a", "1.0", json!({"breaks": {"b": ">=1.0"}, "conflicts": {"c": "*"}}));
    let b = fabric_mod("b", "2.0", json!({}));
    let c = fabric_mod("c", "1.0", json!({}));
    f.add_mod("a.jar", &[("fabric.mod.json", &a)]);
    f.add_mod("b.jar", &[("fabric.mod.json", &b)]);
    f.add_mod("c.jar", &[("fabric.mod.json", &c)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let conflicts = issues_of(&plan, HealthKind::DeclaredConflict);
    assert!(conflicts.iter().any(|i| i.level == HealthLevel::Error && i.key.contains("/breaks/")));
    assert!(conflicts.iter().any(|i| i.level == HealthLevel::Warning && i.key.contains("/conflicts/")));

    // 目标版本未知：潜在冲突 Warning
    let f = fabric_loader_fixture("h22-unknown");
    let a = fabric_mod("a", "1.0", json!({"breaks": {"b": ">=1.0"}}));
    let b = fabric_mod("b", "${version}", json!({}));
    f.add_mod("a.jar", &[("fabric.mod.json", &a)]);
    f.add_mod("b.jar", &[("fabric.mod.json", &b)]);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let conflicts = issues_of(&plan, HealthKind::DeclaredConflict);
    assert!(conflicts.iter().any(|i| i.level == HealthLevel::Warning));
    assert!(conflicts.iter().all(|i| i.level != HealthLevel::Error));
}

#[tokio::test]
async fn h23_isolation_shared_mods_and_roots() {
    let f = fabric_loader_fixture("h23-shared");
    let shared_jar = f.root.join("mods").join("shared.jar");
    fs::create_dir_all(shared_jar.parent().unwrap()).unwrap();
    fs::write(
        &shared_jar,
        make_jar(&[("fabric.mod.json", &fabric_mod("same", "1.0", json!({})))]),
    )
    .unwrap();
    let iso_jar = f.vdir().join("mods").join("iso.jar");
    fs::create_dir_all(iso_jar.parent().unwrap()).unwrap();
    fs::write(
        &iso_jar,
        make_jar(&[("fabric.mod.json", &fabric_mod("same", "2.0", json!({})))]),
    )
    .unwrap();
    let mut shared_target = f.target();
    shared_target.isolated = false;
    let shared = super::scan(shared_target, &Progress::default()).unwrap();
    assert_eq!(shared.report().summary.mods_checked, 1);
    assert!(issues_of(&shared, HealthKind::DuplicateModId).is_empty());
    assert_eq!(shared.snap.mods.dir_rel, "mods");

    let iso = super::scan(f.target(), &Progress::default()).unwrap();
    assert_eq!(iso.report().summary.mods_checked, 1);
    assert!(issues_of(&iso, HealthKind::DuplicateModId).is_empty());
    assert_eq!(iso.snap.mods.dir_rel, "versions/1.20.1/mods");

    // 同名实例在另一个游戏根：计划与修复只绑定原根
    let (fa, infos) = missing_libs_fixture("h23-root-a", 1);
    let other = Fixture::new("h23-root-b", "1.20.1", true);
    other.write_version_text("1.20.1", "{not even json");
    let plan = super::scan(fa.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    assert_eq!(keys.len(), 1);
    let mut map = HashMap::new();
    for (_, data) in &infos {
        map.insert(bytes_sha1(data), data.clone());
    }
    let recs = Arc::new(Mutex::new(Vec::new()));
    let download = fake_download(recs.clone(), writer_from_map(Arc::new(Mutex::new(map))));
    let outcome = run_fake(plan, keys, download).await.unwrap();
    assert_eq!(outcome.repaired.len(), 1);
    assert!(recs
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.path.starts_with(fa.root.as_path())));
    let rel = &infos[0].0;
    assert!(fa.path(rel).is_file());
    assert!(!other.path(rel).exists());
}

#[test]
fn h24_h25_unsafe_paths_and_hardlinks() {
    let f = Fixture::new("h24", "1.20.1", true);
    let client = b"client".to_vec();
    let bad_url_rel = "https://libraries.minecraft.net/../escape.jar";
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[
            {"name":"com.example:escape:1","downloads":{"artifact":{"path":"../escape.jar","url":bad_url_rel,"sha1":bytes_sha1(b"x"),"size":1}}},
            {"name":"com.example:abs:1","downloads":{"artifact":{"path":"C:/escape.jar","url":"https://libraries.minecraft.net/C:/escape.jar","sha1":bytes_sha1(b"x"),"size":1}}},
            {"name":"com.example:dev:1","downloads":{"artifact":{"path":"a/CON.jar","url":"https://libraries.minecraft.net/a/CON.jar","sha1":bytes_sha1(b"x"),"size":1}}}
        ],
        "assetIndex":{"id":"../evil","url":"https://piston-meta.mojang.com/x.json","sha1":bytes_sha1(b"x"),"size":1},
        "assets":"../evil"
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(!issues_of(&plan, HealthKind::UnsafePath).is_empty());
    assert!(missing_keys(&plan).is_empty());
    assert!(!f.base.join("escape.jar").exists());

    // 硬链接：存在但内容与声明不符 -> 仅损坏诊断，不覆盖外部文件
    let f = Fixture::new("h25-hard", "1.20.1", true);
    let client = b"client".to_vec();
    let outside = f.base.join("outside.bin");
    fs::write(&outside, b"outside-hardlink-content").unwrap();
    let rel = crate::mc::model::Library::maven_path("com.example:hard:1");
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[{"name":"com.example:hard:1","downloads":{"artifact":{
            "path":rel,"url":format!("https://libraries.minecraft.net/{rel}"),
            "sha1":bytes_sha1(b"xxxxxxxxxxxxxxxxxxxxxxxx"),"size":24
        }}}]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let target_path = f.path(&format!("libraries/{rel}"));
    fs::create_dir_all(target_path.parent().unwrap()).unwrap();
    if fs::hard_link(&outside, &target_path).is_ok() {
        let plan = super::scan(f.target(), &Progress::default()).unwrap();
        assert!(!issues_of(&plan, HealthKind::FileDamaged).is_empty());
        assert_eq!(fs::read(&outside).unwrap(), b"outside-hardlink-content");
        assert!(missing_keys(&plan).is_empty());
    }

    // 符号链接/联接点父目录：不越界
    let f = Fixture::new("h25-link", "1.20.1", true);
    let client = b"client".to_vec();
    let outside_dir = f.base.join("outside-dir");
    fs::create_dir_all(&outside_dir).unwrap();
    let link_dir = f.path("libraries/evil");
    fs::create_dir_all(link_dir.parent().unwrap()).unwrap();
    let linked = make_dir_symlink(&outside_dir, &link_dir);
    if linked {
        let rel = "evil/lib-1.jar";
        let v = json!({
            "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
            "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
            "libraries":[{"name":"com.example:link:1","downloads":{"artifact":{
                "path":rel,"url":format!("https://libraries.minecraft.net/{rel}"),
                "sha1":bytes_sha1(b"x"),"size":1
            }}}]
        });
        f.write_version("1.20.1", &v);
        f.write_rel("versions/1.20.1/1.20.1.jar", &client);
        let plan = super::scan(f.target(), &Progress::default()).unwrap();
        assert!(!issues_of(&plan, HealthKind::UnsafePath).is_empty());
        assert!(missing_keys(&plan).is_empty());
        assert!(!outside_dir.join("lib-1.jar").exists());
    }
}

#[test]
fn h26_oversized_metadata_is_bounded() {
    let f = fabric_loader_fixture("h26");
    let big = vec![b'a'; 2 * 1024 * 1024 + 16];
    let p = f.mods_dir().join("huge.jar");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, make_jar(&[("fabric.mod.json", &big)])).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().summary.incomplete);
    let meta = issues_of(&plan, HealthKind::MetadataUnknown);
    assert!(meta.iter().any(|i| i.evidence.contains("上限")));
    assert!(issues_of(&plan, HealthKind::DuplicateModId).is_empty());
}

#[test]
fn h28_unfinished_transaction_is_reported_not_recovered() {
    let f = fabric_loader_fixture("h28");
    let tx_id = uuid::Uuid::new_v4().to_string();
    let batches = f.vdir().join("glaze").join("mod-batches");
    let tx_dir = batches.join(&tx_id);
    fs::create_dir_all(&tx_dir).unwrap();
    let instance_key = fs::canonicalize(f.vdir())
        .unwrap()
        .to_string_lossy()
        .to_string();
    let manifest = json!({
        "schema": 1,
        "tx_id": tx_id,
        "instance": instance_key,
        "mods_dir": "",
        "mc": "1.20.1",
        "loader": "fabric",
        "status": "prepared",
        "created_at": 1,
        "locks": [],
        "items": []
    });
    fs::write(tx_dir.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(plan.report().issues.iter().any(|i| i.key == "mods/unfinished-transaction"));
    assert!(plan.report().summary.incomplete);
    assert!(tx_dir.join("manifest.json").is_file(), "不得自动恢复或清理事务");
}

#[test]
fn h29_scan_cancel_returns_cancelled_without_plan() {
    let f = simple_instance("h29", "1.20.1", vec![]);
    let prog = Progress::new("scan");
    prog.cancel.store(true, Ordering::Relaxed);
    let res = super::scan(f.target(), &prog);
    assert!(matches!(res, Err(HealthError::Cancelled)));
}

fn key_to_rel(plan: &HealthPlan) -> HashMap<String, String> {
    plan.report()
        .issues
        .iter()
        .filter_map(|i| i.files.first().map(|f| (i.key.clone(), f.clone())))
        .collect()
}

fn payload_map(infos: &[(String, Vec<u8>)]) -> PayloadMap {
    let mut m = HashMap::new();
    for (_, data) in infos {
        m.insert(bytes_sha1(data), data.clone());
    }
    Arc::new(Mutex::new(m))
}

#[tokio::test]
async fn r01_r02_r19_only_selected_targets_are_downloaded_and_published() {
    let (f, infos) = missing_libs_fixture("r01", 5);
    let version_before = fs::read(f.vdir().join("1.20.1.json")).unwrap();
    let client_before = fs::read(f.path("versions/1.20.1/1.20.1.jar")).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    assert_eq!(keys.len(), 5);
    let rels = key_to_rel(&plan);
    let choose = vec![keys[0].clone()];
    let preview = super::preview_repair(&plan, &choose).unwrap();
    assert_eq!(preview.keys, choose);
    assert_eq!(preview.files, vec![rels[&choose[0]].clone()]);
    let chosen_rel = preview.files[0].clone();
    let recs = Arc::new(Mutex::new(Vec::new()));
    let map = payload_map(&infos);
    let download = fake_download(recs.clone(), writer_from_map(map));
    let outcome = run_fake(plan, choose.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, choose);
    assert!(outcome.failed.is_empty());
    assert!(!outcome.cancelled);
    assert!(outcome.residual.is_none());
    let recs_now = recs.lock().unwrap().clone();
    assert_eq!(recs_now.len(), 1);
    assert_eq!(recs_now[0].urls[0], format!("https://libraries.minecraft.net/{}", chosen_rel.strip_prefix("libraries/").unwrap()));
    assert!(recs_now[0]
        .path
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(".glaze-health-"));
    for (rel, _) in &infos {
        if *rel == chosen_rel {
            assert!(f.path(rel).is_file());
        } else {
            assert!(!f.path(rel).exists(), "未选项不得被创建：{rel}");
        }
    }
    assert_eq!(fs::read(f.vdir().join("1.20.1.json")).unwrap(), version_before);
    assert_eq!(fs::read(f.path("versions/1.20.1/1.20.1.jar")).unwrap(), client_before);
    let leftover = fs::read_dir(&f.root)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".glaze-health-"));
    assert!(!leftover, "暂存目录应被清理");

    // 选择不连续三项
    let (f, infos) = missing_libs_fixture("r02", 5);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let rels = key_to_rel(&plan);
    let choose = vec![keys[0].clone(), keys[2].clone(), keys[4].clone()];
    let mut chosen_rels: Vec<String> = choose.iter().map(|k| rels[k].clone()).collect();
    chosen_rels.sort();
    let recs = Arc::new(Mutex::new(Vec::new()));
    let map = payload_map(&infos);
    let download = fake_download(recs.clone(), writer_from_map(map));
    let outcome = run_fake(plan, choose.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, choose);
    let recs_now = recs.lock().unwrap().clone();
    assert_eq!(recs_now.len(), 3);
    let mut urls: Vec<String> = recs_now
        .iter()
        .map(|r| r.urls[0].clone())
        .collect();
    urls.sort();
    let mut expected: Vec<String> = chosen_rels
        .iter()
        .map(|r| format!("https://libraries.minecraft.net/{}", r.strip_prefix("libraries/").unwrap()))
        .collect();
    expected.sort();
    assert_eq!(urls, expected);
    for (i, (rel, _)) in infos.iter().enumerate() {
        let selected = chosen_rels.contains(rel);
        assert_eq!(f.path(rel).exists(), selected, "文件 {i} {rel}");
    }
}

#[tokio::test]
async fn r03_invalid_selections_are_rejected_without_side_effects() {
    let (f, infos) = missing_libs_fixture("r03", 2);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let unrepairable = plan
        .report()
        .issues
        .iter()
        .find(|i| !plan.snap.targets.iter().any(|t| t.key == i.key))
        .map(|i| i.key.clone())
        .expect("应有不可修复诊断项");
    assert!(super::preview_repair(&plan, &[]).is_err());
    assert!(super::preview_repair(&plan, &[keys[0].clone(), keys[0].clone()]).is_err());
    assert!(super::preview_repair(&plan, &["no-such-key".into()]).is_err());
    assert!(super::preview_repair(&plan, std::slice::from_ref(&unrepairable)).is_err());
    let recs = Arc::new(Mutex::new(Vec::new()));
    let map = payload_map(&infos);
    let download = fake_download(recs.clone(), writer_from_map(map));
    let err = run_fake(plan, vec![keys[0].clone(), "no-such-key".into()], download)
        .await
        .unwrap_err();
    assert!(matches!(err, HealthError::InvalidSelection(_)));
    assert!(recs.lock().unwrap().is_empty());
    for (rel, _) in &infos {
        assert!(!f.path(rel).exists());
    }
    assert!(!fs::read_dir(&f.root)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".glaze-health-")));
}

#[tokio::test]
async fn r04_r05_r06_stale_plans_are_rejected() {
    // R04 声明 JSON 变化
    let (f, infos) = missing_libs_fixture("r04", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let json_path = f.vdir().join("1.20.1.json");
    let mut text = fs::read_to_string(&json_path).unwrap();
    text = text.replacen("\"1.20.1\"", "\"1.20.2\"", 2);
    fs::write(&json_path, text).unwrap();
    let recs = Arc::new(Mutex::new(Vec::new()));
    let download = fake_download(recs.clone(), writer_from_map(payload_map(&infos)));
    let err = run_fake(plan, keys, download).await.unwrap_err();
    assert!(matches!(&err, HealthError::Changed(_)), "{err:?}");
    assert!(recs.lock().unwrap().is_empty());
    assert!(!f.path(&infos[0].0).exists());

    // R05 目标被外部补齐
    let (f, infos) = missing_libs_fixture("r05", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    f.write_rel(&infos[0].0, b"external-file");
    let download = fake_download(Arc::new(Mutex::new(Vec::new())), writer_from_map(payload_map(&infos)));
    let err = run_fake(plan, keys, download).await.unwrap_err();
    assert!(matches!(&err, HealthError::Changed(_)), "{err:?}");
    assert_eq!(fs::read(f.path(&infos[0].0)).unwrap(), b"external-file");

    // R06 同长度同大小但内容变化
    let (f, infos) = missing_libs_fixture("r06", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let json_path = f.vdir().join("1.20.1.json");
    let mut bytes = fs::read(&json_path).unwrap();
    let needle = b"\"1.20.1\"";
    let pos = bytes.windows(needle.len()).position(|w| w == needle).unwrap();
    bytes[pos + 6] = b'2';
    fs::write(&json_path, &bytes).unwrap();
    let download = fake_download(Arc::new(Mutex::new(Vec::new())), writer_from_map(payload_map(&infos)));
    let err = run_fake(plan, keys, download).await.unwrap_err();
    assert!(matches!(&err, HealthError::Changed(_)), "{err:?}");
}

#[tokio::test]
async fn r08_r09_r10_download_anomalies_and_cancel() {
    // R08 下载后目标出现：保留外部文件
    let (f, infos) = missing_libs_fixture("r08", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let target_abs = f.path(&infos[0].0);
    let target_abs_in_hook = target_abs.clone();
    let map2 = payload_map(&infos);
    let recs = Arc::new(Mutex::new(Vec::new()));
    let download = fake_download(
        recs,
        Box::new(move |t: &StagedDl, _p: &Progress| {
            let data = map2
                .lock()
                .unwrap()
                .get(t.sha1.as_deref().unwrap_or(""))
                .cloned()
                .unwrap();
            t.write_staged_bytes(&data)?;
            if let Some(parent) = target_abs_in_hook.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&target_abs_in_hook, b"appeared-during-download").unwrap();
            Ok(())
        }),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert!(outcome.repaired.is_empty());
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.failed[0].0, keys[0]);
    assert_eq!(fs::read(&target_abs).unwrap(), b"appeared-during-download");

    // R09 下载结果 SHA1 错误：不发布
    let (f, infos) = missing_libs_fixture("r09", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let len = infos[0].1.len();
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        Box::new(move |t: &StagedDl, _p: &Progress| {
            t.write_staged_bytes(&vec![b'z'; len])
        }),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert!(outcome.repaired.is_empty());
    assert_eq!(outcome.failed.len(), 1);
    assert!(!f.path(&infos[0].0).exists());

    // R10 下载中取消
    let (f, infos) = missing_libs_fixture("r10", 2);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        Box::new(move |_t: &StagedDl, p: &Progress| {
            p.cancel.store(true, Ordering::Relaxed);
            Err("已取消".into())
        }),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert!(outcome.cancelled);
    assert!(outcome.repaired.is_empty());
    assert!(outcome.failed.is_empty());
    assert_eq!(outcome.skipped, keys);
    for (rel, _) in &infos {
        assert!(!f.path(rel).exists());
    }
    assert!(outcome.residual.is_none());
}

#[tokio::test]
async fn r11_r12_partial_publish_cancel_failure_and_parent_replacement() {
    // 发布一项后取消
    let (f, infos) = missing_libs_fixture("r11-cancel", 3);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let prog = Progress::default();
    let p2 = prog.clone();
    super::repair::PUBLISH_HOOK.with(|h| {
        let hook: Box<dyn FnMut(usize)> = Box::new(move |count: usize| {
            if count == 1 {
                p2.cancel.store(true, Ordering::Relaxed);
            }
        });
        *h.borrow_mut() = Some(hook);
    });
    let download = fake_download(Arc::new(Mutex::new(Vec::new())), writer_from_map(payload_map(&infos)));
    let outcome = super::repair::repair_selected_with_download(
        plan,
        keys.clone(),
        repair_options(),
        &prog,
        download,
    )
    .await
    .unwrap();
    super::repair::PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
    assert!(outcome.cancelled);
    assert_eq!(outcome.repaired.len(), 1);
    assert_eq!(outcome.skipped.len(), 2);
    assert_eq!(outcome.repaired[0], keys[0]);
    assert_eq!(outcome.skipped, vec![keys[1].clone(), keys[2].clone()]);
    let mut existing = 0;
    for (rel, _) in &infos {
        if f.path(rel).exists() {
            existing += 1;
        }
    }
    assert_eq!(existing, 1);

    // 第二项发布时目标已存在 -> 该项失败，其他项继续
    let (f, infos) = missing_libs_fixture("r11-fail", 2);
    let probe = super::scan(f.target(), &Progress::default()).unwrap();
    let probe_keys = missing_keys(&probe);
    let probe_rels = key_to_rel(&probe);
    for k in &probe_keys {
        if let Some(parent) = f.path(&probe_rels[k]).parent() {
            fs::create_dir_all(parent).unwrap();
        }
    }
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let rels = key_to_rel(&plan);
    let second_path = f.path(&rels[&keys[1]]);
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        writer_from_map(payload_map(&infos)),
    );
    let result = super::repair::repair_selected_with_download(
        plan,
        keys.clone(),
        repair_options(),
        &Progress::default(),
        Box::new(move |tasks, prog| {
            let fut = download(tasks, prog);
            Box::pin(async move {
                let r = fut.await;
                if let Some(parent) = second_path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&second_path, b"second-external").unwrap();
                r
            })
        }),
    )
    .await
    .unwrap();
    assert_eq!(result.repaired, vec![keys[0].clone()]);
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].0, keys[1]);
    assert_eq!(fs::read(f.path(&rels[&keys[1]])).unwrap(), b"second-external");
    assert!(f.path(&rels[&keys[0]]).is_file());

    // 父目录身份替换：停止发布，不写入替换后的目录
    let (f, infos) = missing_libs_fixture("r12", 2);
    let probe = super::scan(f.target(), &Progress::default()).unwrap();
    let probe_keys = missing_keys(&probe);
    let probe_rels = key_to_rel(&probe);
    let second_rel = probe_rels[&probe_keys[1]].clone();
    let second_abs = f.path(&second_rel);
    let second_parent = second_abs.parent().unwrap().to_path_buf();
    fs::create_dir_all(&second_parent).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    assert_eq!(keys, probe_keys);
    let backup = f.base.join("replaced-parent");
    let map2 = payload_map(&infos);
    let sp = second_parent.clone();
    let bk = backup.clone();
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        Box::new(move |t: &StagedDl, _p: &Progress| {
            let data = map2
                .lock()
                .unwrap()
                .get(t.sha1.as_deref().unwrap_or(""))
                .cloned()
                .unwrap();
            t.write_staged_bytes(&data)?;
            Ok(())
        }),
    );
    let result = super::repair::repair_selected_with_download(
        plan,
        keys.clone(),
        repair_options(),
        &Progress::default(),
        Box::new(move |tasks, prog| {
            let fut = download(tasks, prog);
            Box::pin(async move {
                let r = fut.await;
                fs::rename(&sp, &bk).unwrap();
                fs::create_dir_all(&sp).unwrap();
                r
            })
        }),
    )
    .await
    .unwrap();
    assert_eq!(result.repaired, vec![keys[0].clone()]);
    assert!(result.failed.iter().any(|(k, _)| k == &keys[1]));
    assert!(!second_parent.join(second_abs.file_name().unwrap()).exists());
    assert!(!backup.join(second_abs.file_name().unwrap()).exists());
}

#[tokio::test]
async fn r13_r14_stage_residual_and_existing_part_files() {
    // 暂存目录中出现非本事务目录：不误删，报告残留
    let (f, infos) = missing_libs_fixture("r13", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let map2 = payload_map(&infos);
    let recs = Arc::new(Mutex::new(Vec::new()));
    let download = fake_download(
        recs,
        Box::new(move |t: &StagedDl, _p: &Progress| {
            let data = map2
                .lock()
                .unwrap()
                .get(t.sha1.as_deref().unwrap_or(""))
                .cloned()
                .unwrap();
            t.write_staged_bytes(&data)?;
            let stage = t.path.parent().unwrap();
            let foreign = stage.join("foreign-dir");
            fs::create_dir_all(&foreign).unwrap();
            fs::write(foreign.join("keep.txt"), b"foreign").unwrap();
            Ok(())
        }),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, keys);
    let residual = outcome.residual.expect("应报告残留");
    let residual_path = PathBuf::from(&residual);
    assert!(residual_path.exists());
    assert_eq!(
        fs::read(residual_path.join("foreign-dir/keep.txt")).unwrap(),
        b"foreign"
    );

    // 暂存目录在创建即持锁：外部替换/删除尝试必须失败，边界外哨兵不动
    let (f, infos) = missing_libs_fixture("r13-replaced", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let moved = f.base.join("moved-stage");
    let moved2 = moved.clone();
    let sentinel = f.base.join("sentinel.txt");
    fs::write(&sentinel, b"boundary-sentinel").unwrap();
    let sentinel2 = sentinel.clone();
    let map2 = payload_map(&infos);
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        Box::new(move |t: &StagedDl, _p: &Progress| {
            let data = map2
                .lock()
                .unwrap()
                .get(t.sha1.as_deref().unwrap_or(""))
                .cloned()
                .unwrap();
            t.write_staged_bytes(&data)?;
            let stage = t.path.parent().unwrap().to_path_buf();
            assert!(
                fs::rename(&stage, &moved2).is_err(),
                "持有禁止删除共享句柄时暂存目录不得被替换"
            );
            assert!(
                fs::remove_dir(&stage).is_err(),
                "持有禁止删除共享句柄时暂存目录不得被删除"
            );
            // 哨兵内容不得被任何替换操作影响
            assert_eq!(fs::read(&sentinel2).unwrap(), b"boundary-sentinel");
            // 暂存根内制造外来条目：保留且应报告残留
            fs::write(stage.join("foreign.txt"), b"planted").map_err(|e| e.to_string())?;
            Ok(())
        }),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, keys);
    let residual = outcome.residual.expect("外来条目应报告残留");
    let residual_path = PathBuf::from(&residual);
    assert_eq!(fs::read(residual_path.join("foreign.txt")).unwrap(), b"planted");
    assert_eq!(fs::read(&sentinel).unwrap(), b"boundary-sentinel");
    assert!(!moved.exists(), "暂存目录不得被移走");
    assert!(f.path(&infos[0].0).is_file());

    // 正式目标旁预存断点文件保持原样（父链与断点文件在扫描前准备）
    let (f, infos) = missing_libs_fixture("r14", 1);
    let target_abs = f.path(&infos[0].0);
    let mut part = target_abs.as_os_str().to_os_string();
    part.push(".part");
    let part_path = PathBuf::from(part);
    if let Some(parent) = part_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&part_path, b"keep-existing-part").unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let download = fake_download(Arc::new(Mutex::new(Vec::new())), writer_from_map(payload_map(&infos)));
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, keys);
    assert_eq!(fs::read(&part_path).unwrap(), b"keep-existing-part");
    assert_eq!(fs::read(&target_abs).unwrap(), infos[0].1);
}

#[tokio::test]
async fn r15_index_repair_recheck_lists_new_object_issues() {
    let f = Fixture::new("r15", "1.20.1", true);
    let client = b"client".to_vec();
    let obj = b"new-asset-after-index".to_vec();
    let hash = bytes_sha1(&obj);
    let index = serde_json::to_vec(&json!({
        "objects": {"a/file.txt": {"hash": hash, "size": obj.len()}}
    }))
    .unwrap();
    let index_sha = bytes_sha1(&index);
    let v = base_version(
        vec![],
        json!({
            "assetIndex": {
                "id": "5",
                "url": format!("https://piston-meta.mojang.com/v1/packages/{index_sha}/5.json"),
                "sha1": index_sha,
                "size": index.len()
            },
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),
                "sha1": bytes_sha1(&client), "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    assert_eq!(keys.len(), 1);
    assert!(plan.report().issues.iter().any(|i| i.key == keys[0] && i.files[0] == "assets/indexes/5.json"));
    let mut map = HashMap::new();
    map.insert(index_sha.clone(), index.clone());
    map.insert(hash.clone(), obj.clone());
    let recs = Arc::new(Mutex::new(Vec::new()));
    let download = fake_download(recs.clone(), writer_from_map(Arc::new(Mutex::new(map))));
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, keys);
    assert_eq!(recs.lock().unwrap().len(), 1, "只应下载所选索引，不自动追加对象");
    assert!(!f.path(&format!("assets/objects/{}/{}", &hash[..2], hash)).exists());
    let new_plan = super::scan(f.target(), &Progress::default()).unwrap();
    let new_missing = issues_of(&new_plan, HealthKind::FileMissing);
    assert!(new_missing
        .iter()
        .any(|i| i.files.iter().any(|f| f.contains(hash.as_str()))));
    let err = super::preview_repair(&new_plan, &keys).unwrap_err();
    assert!(matches!(err, HealthError::InvalidSelection(_)));
}

#[tokio::test]
async fn r16_non_official_sources_and_invalid_mirrors_are_rejected() {
    let f = Fixture::new("r16", "1.20.1", true);
    let client = b"client".to_vec();
    let rel = crate::mc::model::Library::maven_path("com.example:badhost:1");
    let v = json!({
        "id":"1.20.1","mainClass":"net.minecraft.client.main.Main","clientVersion":"1.20.1",
        "downloads":{"client":{"url":format!("https://piston-data.mojang.com/v1/objects/{}/client.jar", bytes_sha1(&client)),"sha1":bytes_sha1(&client),"size":client.len()}},
        "libraries":[
            {"name":"com.example:badhost:1","downloads":{"artifact":{
                "path":rel,
                "url":format!("https://libraries.minecraft.net.evil.example/{rel}"),
                "sha1":bytes_sha1(b"x"),"size":1
            }}},
            {"name":"com.example:userinfo:1","downloads":{"artifact":{
                "path":crate::mc::model::Library::maven_path("com.example:userinfo:1"),
                "url":format!("https://libraries.minecraft.net@evil.example/{}", crate::mc::model::Library::maven_path("com.example:userinfo:1")),
                "sha1":bytes_sha1(b"y"),"size":1
            }}}
        ]
    });
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(missing_keys(&plan).is_empty());
    let bad_key = plan
        .report()
        .issues
        .iter()
        .find(|i| i.kind == HealthKind::FileMissing && i.action == HealthAction::None)
        .map(|i| i.key.clone())
        .unwrap();
    assert!(super::preview_repair(&plan, &[bad_key]).is_err());

    let (f, infos) = missing_libs_fixture("r16-mirror", 1);
    for bad_mirror in ["http://127.0.0.1:9", "https://user@mirror.example", "https://mirror.example/?q=1"] {
        let plan = super::scan(f.target(), &Progress::default()).unwrap();
        let keys = missing_keys(&plan);
        let recs = Arc::new(Mutex::new(Vec::new()));
        let download = fake_download(recs.clone(), writer_from_map(payload_map(&infos)));
        let mut opts = repair_options();
        opts.mirror = "custom".into();
        opts.custom_mirror = bad_mirror.into();
        let err = super::repair::repair_selected_with_download(
            plan,
            keys,
            opts,
            &Progress::default(),
            download,
        )
        .await
        .unwrap_err();
        assert!(matches!(&err, HealthError::Unsafe(_)), "{bad_mirror}: {err:?}");
        assert!(recs.lock().unwrap().is_empty(), "{bad_mirror}");
        assert!(!f.path(&infos[0].0).exists(), "{bad_mirror}");
    }
}

#[tokio::test]
async fn r18_engine_dispatch_v1_v2_loopback_only() {
    let f = Fixture::new("r18", "1.20.1", true);
    let data = b"loopback-dispatch-payload-".repeat(128);
    let sha = bytes_sha1(&data);
    for engine in ["v1", "v2"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_data = data.clone();
        let server_requests = requests.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _addr)) = listener.accept().await else { break };
                let data = server_data.clone();
                let requests = server_requests.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    requests.lock().unwrap().push(req.clone());
                    let lower = req.to_ascii_lowercase();
                    let range = lower
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("range: bytes="))
                        .map(|v| v.to_string());
                    let (head, body) = match range {
                        Some(r) => {
                            let first = r.split(',').next().unwrap_or("");
                            let (a, b) = first.split_once('-').unwrap_or((first, ""));
                            let start: usize = a.trim().parse().unwrap_or(0);
                            let end: usize = if b.trim().is_empty() {
                                data.len().saturating_sub(1)
                            } else {
                                b.trim().parse::<usize>().unwrap_or(data.len().saturating_sub(1)).min(data.len().saturating_sub(1))
                            };
                            if start > end || start >= data.len() {
                                (
                                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                                    Vec::new(),
                                )
                            } else {
                                let body = data[start..=end].to_vec();
                                (
                                    format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n", body.len(), data.len()),
                                    body,
                                )
                            }
                        }
                        None => (
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len()),
                            data.clone(),
                        ),
                    };
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.flush().await;
                });
            }
        });
        let target = f.base.join(format!("dispatch-{engine}.bin"));
        let task = DlTask {
            url: format!("http://127.0.0.1:{port}/file.jar"),
            alt_url: None,
            path: target.clone(),
            sha1: Some(sha.clone()),
            sha512: None,
            extra_urls: Vec::new(),
            size: data.len() as u64,
        };
        let prog = Progress::new("dispatch");
        crate::net::download_all_with_engine(None, vec![task], &prog, 2, engine)
            .await
            .unwrap_or_else(|e| panic!("{engine} 下载失败：{e}"));
        assert_eq!(fs::read(&target).unwrap(), data, "{engine}");
        assert!(!requests.lock().unwrap().is_empty(), "{engine} 应实际发起请求");
        server.abort();
    }
}

#[tokio::test]
async fn r02_same_directory_targets_share_created_parent() {
    let f = Fixture::new("r02-samedir", "1.20.1", true);
    let client = b"client-bytes".to_vec();
    let client_sha = bytes_sha1(&client);
    let names = ["com.example:pair:1.0", "com.example:pair:1.0:extra"];
    let mut libs = Vec::new();
    let mut infos: Vec<(String, Vec<u8>)> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let rel = crate::mc::model::Library::maven_path(name);
        let data = format!("pair-payload-{i}").into_bytes();
        libs.push(json!({
            "name": name,
            "downloads": {"artifact": {
                "path": rel,
                "url": format!("https://libraries.minecraft.net/{rel}"),
                "sha1": bytes_sha1(&data),
                "size": data.len()
            }}
        }));
        infos.push((format!("libraries/{rel}"), data));
    }
    let v = base_version(
        libs,
        json!({
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{client_sha}/client.jar"),
                "sha1": client_sha,
                "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    assert_eq!(keys.len(), 2);
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        writer_from_map(payload_map(&infos)),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, keys);
    assert!(outcome.failed.is_empty());
    assert!(outcome.residual.is_none());
    for (rel, data) in &infos {
        assert_eq!(&fs::read(f.path(rel)).unwrap(), data);
    }
}

#[tokio::test]
async fn r13_foreign_root_file_preserved_on_success_failure_and_cancel() {
    for mode in ["success", "failure", "cancel"] {
        let (f, infos) = missing_libs_fixture(&format!("r13-root-{mode}"), 1);
        let plan = super::scan(f.target(), &Progress::default()).unwrap();
        let keys = missing_keys(&plan);
        let map = payload_map(&infos);
        let download = fake_download(
            Arc::new(Mutex::new(Vec::new())),
            Box::new(move |t: &StagedDl, p: &Progress| {
                let stage = t.path.parent().unwrap().to_path_buf();
                fs::write(stage.join("keep.txt"), b"foreign-root").map_err(|e| e.to_string())?;
                match mode {
                    "success" => {
                        let data = map
                            .lock()
                            .unwrap()
                            .get(t.sha1.as_deref().unwrap_or(""))
                            .cloned()
                            .unwrap();
                        t.write_staged_bytes(&data)
                    }
                    "failure" => t.write_staged_bytes(b"wrong-payload"),
                    _ => {
                        p.cancel.store(true, Ordering::Relaxed);
                        Err("已取消".into())
                    }
                }
            }),
        );
        let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
        let residual = outcome.residual.expect("暂存根外来文件应报告残留");
        let rp = PathBuf::from(&residual);
        assert_eq!(fs::read(rp.join("keep.txt")).unwrap(), b"foreign-root");
        match mode {
            "success" => {
                assert_eq!(outcome.repaired, keys);
                assert!(f.path(&infos[0].0).is_file());
            }
            "failure" => {
                assert!(outcome.repaired.is_empty());
                assert_eq!(outcome.failed.len(), 1);
                assert!(!f.path(&infos[0].0).exists());
            }
            _ => {
                assert!(outcome.cancelled);
                assert_eq!(outcome.skipped, keys);
                assert!(!f.path(&infos[0].0).exists());
            }
        }
    }
}

#[tokio::test]
async fn r_link_preemption_and_stage_write_protection() {
    let (f, infos) = missing_libs_fixture("preempt-link", 1);
    let target_abs = f.path(&infos[0].0);
    fs::create_dir_all(target_abs.parent().unwrap()).unwrap();
    let outside = f.base.join("outside-sentinel.bin");
    fs::write(&outside, b"outside-sentinel").unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let map = payload_map(&infos);
    let target_hook = target_abs.clone();
    let outside_hook = outside.clone();
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        Box::new(move |t: &StagedDl, _p: &Progress| {
            let data = map
                .lock()
                .unwrap()
                .get(t.sha1.as_deref().unwrap_or(""))
                .cloned()
                .unwrap();
            t.write_staged_bytes(&data)?;
            assert!(
                fs::write(&t.path, b"tamper").is_err(),
                "只读共享句柄必须阻止按路径改写暂存文件"
            );
            fs::hard_link(&outside_hook, &target_hook).map_err(|e| e.to_string())?;
            Ok(())
        }),
    );
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    assert!(outcome.repaired.is_empty());
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.failed[0].0, keys[0]);
    assert_eq!(fs::read(&outside).unwrap(), b"outside-sentinel");
    assert_eq!(fs::read(&target_abs).unwrap(), b"outside-sentinel");
}

#[tokio::test]
async fn p16_metadata_drift_after_first_publish_stops_remaining() {
    let (f, infos) = missing_libs_fixture("p16-drift", 2);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let json_path = f.vdir().join("1.20.1.json");
    super::repair::PUBLISH_HOOK.with(|h| {
        let jp = json_path.clone();
        let hook: Box<dyn FnMut(usize)> = Box::new(move |count: usize| {
            if count == 1 {
                let mut bytes = fs::read(&jp).unwrap();
                let needle = b"\"1.20.1\"";
                if let Some(pos) = bytes.windows(needle.len()).position(|w| w == needle) {
                    bytes[pos + 6] = b'2';
                }
                fs::write(&jp, &bytes).unwrap();
            }
        });
        *h.borrow_mut() = Some(hook);
    });
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        writer_from_map(payload_map(&infos)),
    );
    let outcome = super::repair::repair_selected_with_download(
        plan,
        keys.clone(),
        repair_options(),
        &Progress::default(),
        download,
    )
    .await
    .unwrap();
    super::repair::PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
    assert_eq!(outcome.repaired, vec![keys[0].clone()]);
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.failed[0].0, keys[1]);
    assert!(
        outcome.failed[0].1.contains("变化"),
        "应提示计划失效：{}",
        outcome.failed[0].1
    );
    assert!(f.path(&infos[0].0).is_file());
    assert!(!f.path(&infos[1].0).exists());
}

#[tokio::test]
async fn p16_repaired_asset_index_is_accepted_by_next_item_recheck() {
    let f = Fixture::new("p16-index-own", "1.20.1", true);
    let client = b"client-bytes".to_vec();
    let client_sha = bytes_sha1(&client);
    let lib_name = "com.example:idxlib:1.0";
    let lib_rel = crate::mc::model::Library::maven_path(lib_name);
    let lib_data = b"idxlib-payload".to_vec();
    let obj = b"asset-payload".to_vec();
    let obj_hash = bytes_sha1(&obj);
    let index = serde_json::to_vec(&json!({
        "objects": {"a/file.txt": {"hash": obj_hash, "size": obj.len()}}
    }))
    .unwrap();
    let index_sha = bytes_sha1(&index);
    let v = base_version(
        vec![json!({
            "name": lib_name,
            "downloads": {"artifact": {
                "path": lib_rel,
                "url": format!("https://libraries.minecraft.net/{lib_rel}"),
                "sha1": bytes_sha1(&lib_data),
                "size": lib_data.len()
            }}
        })],
        json!({
            "assetIndex": {
                "id": "5",
                "url": format!("https://piston-meta.mojang.com/v1/packages/{index_sha}/5.json"),
                "sha1": index_sha,
                "size": index.len()
            },
            "downloads": {"client": {
                "url": format!("https://piston-data.mojang.com/v1/objects/{client_sha}/client.jar"),
                "sha1": client_sha,
                "size": client.len()
            }}
        }),
    );
    f.write_version("1.20.1", &v);
    f.write_rel("versions/1.20.1/1.20.1.jar", &client);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let rels = key_to_rel(&plan);
    assert_eq!(keys.len(), 2);
    let idx_key = keys
        .iter()
        .find(|k| rels.get(*k).map(String::as_str) == Some("assets/indexes/5.json"))
        .cloned()
        .expect("应有缺失索引项");
    let lib_key = keys
        .iter()
        .find(|k| *k != &idx_key)
        .cloned()
        .expect("应有缺失库项");
    let select = vec![idx_key.clone(), lib_key.clone()];
    let mut map = HashMap::new();
    map.insert(index_sha.clone(), index.clone());
    map.insert(bytes_sha1(&lib_data), lib_data.clone());
    let download = fake_download(
        Arc::new(Mutex::new(Vec::new())),
        writer_from_map(Arc::new(Mutex::new(map))),
    );
    let outcome = run_fake(plan, select.clone(), download).await.unwrap();
    assert_eq!(outcome.repaired, select);
    assert_eq!(fs::read(f.path("assets/indexes/5.json")).unwrap(), index);
    assert_eq!(
        fs::read(f.path(&format!("libraries/{lib_rel}"))).unwrap(),
        lib_data
    );
}

#[tokio::test]
async fn p15_cross_origin_redirect_is_rejected_offline() {
    let f = Fixture::new("p15-redirect", "1.20.1", true);
    let data = b"redirected-payload".to_vec();
    let sha = bytes_sha1(&data);

    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let b_conns = Arc::new(Mutex::new(0usize));
    let b_conns_srv = b_conns.clone();
    let server_b = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _addr)) = listener_b.accept().await else {
                break;
            };
            *b_conns_srv.lock().unwrap() += 1;
            use tokio::io::AsyncWriteExt;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let server_a = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _addr)) = listener_a.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port_b}/stolen.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let target = f.base.join("staged-redirect.bin");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&target)
        .unwrap();
    let task = DlTask {
        url: format!("http://127.0.0.1:{port_a}/file.bin"),
        alt_url: None,
        path: target.clone(),
        sha1: Some(sha.clone()),
        sha512: None,
        extra_urls: Vec::new(),
        size: data.len() as u64,
    };
    let item = StagedDl {
        task,
        file: Arc::new(Mutex::new(file)),
    };
    let err = crate::net::download_staged_all(vec![item], &Progress::default(), 1)
        .await
        .unwrap_err();
    assert!(err.contains("重定向"), "应拒绝重定向：{err}");
    assert_eq!(*b_conns.lock().unwrap(), 0, "不得请求重定向目标");
    assert_eq!(fs::read(&target).unwrap().len(), 0);
    server_a.abort();
    server_b.abort();
}





#[test]
fn config_scan_rejects_hardlink_oversize_and_unknown_schema() {
    let (f, _) = missing_libs_fixture("safe-config", 1);
    let config = f.path("versions/1.20.1/glaze/config.json");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let outside = f.base.join("external-config.json");
    let original = br#"{"schema":1,"width":900}"#;
    fs::write(&outside, original).unwrap();
    fs::hard_link(&outside, &config).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(matches!(plan.snap.instance_config.state, PathSnap::Unsafe));
    assert_eq!(fs::read(&outside).unwrap(), original);
    fs::remove_file(&config).unwrap();
    fs::write(&config, vec![b' '; 64 * 1024 + 1]).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(matches!(plan.snap.instance_config.state, PathSnap::Unsafe));
    fs::write(&config, br#"{"schema":99}"#).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(matches!(plan.snap.instance_config.state, PathSnap::Unsafe));
    fs::write(&config, original).unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    assert!(matches!(plan.snap.instance_config.state, PathSnap::Present(_)));
}

#[cfg(windows)]
#[tokio::test]
async fn root_ancestor_junction_rejected_and_parent_locked_during_publish() {
    let (f, infos) = missing_libs_fixture("root-junction", 1);
    let alias = f.base.join("alias");
    let status = std::process::Command::new("cmd.exe").args(["/D", "/C", "mklink", "/J"])
        .arg(&alias).arg(&f.base).output().unwrap();
    assert!(status.status.success(), "cannot create junction: {:?}", status.status);
    let mut t = f.target();
    t.game_root = alias.join("root");
    let result = super::scan(t, &Progress::default());
    fs::remove_dir(&alias).unwrap();
    assert!(matches!(result, Err(HealthError::Unsafe(_))));
    let other = f.base.join("other");
    fs::create_dir(&other).unwrap();
    let sentinel = other.join("sentinel");
    fs::write(&sentinel, b"other-root").unwrap();
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let parent = f.base.clone();
    let moved = f.base.with_extension("moved");
    super::repair::BEFORE_PUBLISH_HOOK.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_| {
            assert!(fs::rename(&parent, &moved).is_err());
        }));
    });
    let download = fake_download(Arc::new(Mutex::new(Vec::new())), writer_from_map(payload_map(&infos)));
    let outcome = run_fake(plan, keys.clone(), download).await.unwrap();
    super::repair::BEFORE_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
    assert_eq!(outcome.repaired, keys);
    assert_eq!(fs::read(&sentinel).unwrap(), b"other-root");
    assert_eq!(fs::read_dir(&other).unwrap().count(), 1);
}

#[tokio::test]
async fn metadata_changed_after_last_payload_hash_refuses_single_publish() {
    let (f, infos) = missing_libs_fixture("metadata-final-hash", 1);
    let plan = super::scan(f.target(), &Progress::default()).unwrap();
    let keys = missing_keys(&plan);
    let jp = f.vdir().join("1.20.1.json");
    super::repair::BEFORE_PUBLISH_HOOK.with(|h| {
        *h.borrow_mut() = Some(Box::new(move |_| {
            let bytes = fs::read(&jp).unwrap();
            let mut changed = bytes.clone();
            let needle = b"\"1.20.1\"";
            let pos = changed.windows(needle.len()).position(|b| b == needle).unwrap();
            changed[pos + 6] = b'2';
            assert_ne!(changed, bytes);
            assert_eq!(changed.len(), bytes.len());
            fs::write(&jp, changed).unwrap();
        }));
    });
    let download = fake_download(Arc::new(Mutex::new(Vec::new())), writer_from_map(payload_map(&infos)));
    let result = run_fake(plan, keys.clone(), download).await.unwrap();
    super::repair::BEFORE_PUBLISH_HOOK.with(|h| *h.borrow_mut() = None);
    assert!(result.repaired.is_empty());
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].0, keys[0]);
    assert!(!f.path(&infos[0].0).exists());
}
