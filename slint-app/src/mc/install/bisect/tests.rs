use super::*;
use crate::net::Progress;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs as stdfs;
use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};

type FileState = (u64, u64, u32, u64, String);

fn make_jar(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opt = zip::write::SimpleFileOptions::default();
    for (name, bytes) in entries {
        w.start_file(*name, opt).unwrap();
        w.write_all(bytes).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn fabric_json(id: &str, version: &str, extra: Value) -> Vec<u8> {
    let mut value = json!({
        "schemaVersion": 1,
        "id": id,
        "version": version,
        "name": id
    });
    if let (Some(obj), Some(extra_obj)) = (value.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }
    serde_json::to_vec(&value).unwrap()
}

struct Fixture {
    base: PathBuf,
    launcher: PathBuf,
    root: PathBuf,
    version: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        super::fs::set_test_journal_root(None);
        super::journal::reset_test_limits();
        super::test_take_cancel_after_first_applied();
        let _ = stdfs::remove_dir_all(&self.base);
    }
}

impl Fixture {
    fn new(tag: &str) -> Self {
        Self::with_loader(tag, "Fabric")
    }

    fn with_loader(tag: &str, loader: &str) -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Temp")
            .join(format!(
                "g12-core-{tag}-{}",
                uuid::Uuid::new_v4().simple()
            ));
        let launcher = base.join("launcher");
        stdfs::create_dir_all(&launcher).unwrap();
        let root = base.join("game");
        let version = "Inst".to_string();
        stdfs::create_dir_all(root.join("versions").join(&version).join("mods")).unwrap();
        let lib = match loader {
            "Forge" => "net.minecraftforge:forge:1.20.1-47.2.0",
            "Quilt" => "org.quiltmc:quilt-loader:0.20.0",
            _ => "net.fabricmc:fabric-loader:0.15.0",
        };
        let v = json!({
            "id": version,
            "mainClass": "net.minecraft.client.main.Main",
            "clientVersion": "1.20.1",
            "assets": "5",
            "javaVersion": {"majorVersion": 21},
            "libraries": [{"name": lib}]
        });
        stdfs::write(
            root.join("versions")
                .join(&version)
                .join(format!("{version}.json")),
            serde_json::to_vec_pretty(&v).unwrap(),
        )
        .unwrap();
        super::fs::set_test_journal_root(Some(launcher.clone()));
        Self {
            base,
            launcher,
            root,
            version,
        }
    }

    fn target(&self) -> Target {
        Target {
            game_root: self.root.clone(),
            version: self.version.clone(),
            isolated: true,
        }
    }

    fn target_shared(&self) -> Target {
        Target {
            game_root: self.root.clone(),
            version: self.version.clone(),
            isolated: false,
        }
    }

    fn mods(&self) -> PathBuf {
        self.root.join("versions").join(&self.version).join("mods")
    }

    fn add_bytes(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.mods().join(name);
        stdfs::create_dir_all(path.parent().unwrap()).unwrap();
        stdfs::write(&path, bytes).unwrap();
        path
    }

    fn add_jar(&self, name: &str, entries: &[(&str, Vec<u8>)]) -> PathBuf {
        self.add_bytes(name, &make_jar(entries))
    }

    fn add_fabric(&self, name: &str, id: &str, version: &str, extra: Value) -> PathBuf {
        self.add_jar(name, &[("fabric.mod.json", fabric_json(id, version, extra))])
    }

    fn byte_snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        let rd = stdfs::read_dir(self.mods()).unwrap();
        for entry in rd {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            out.insert(name, stdfs::read(entry.path()).unwrap());
        }
        out
    }

    fn enabled_jar_names(&self) -> Vec<String> {
        let mut names: Vec<String> = stdfs::read_dir(self.mods())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| {
                let l = n.to_ascii_lowercase();
                l.ends_with(".jar") && !l.ends_with(".disabled")
            })
            .collect();
        names.sort();
        names
    }

    fn state_snapshot(&self) -> BTreeMap<String, FileState> {
        let mut out = BTreeMap::new();
        let mut names: Vec<String> = stdfs::read_dir(self.mods())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        for name in names {
            let locked =
                super::fs::open_locked_file(&self.mods().join(&name), "测试文件", true).unwrap();
            out.insert(
                name,
                (
                    locked.identity.volume,
                    locked.identity.index,
                    locked.links,
                    locked.size,
                    locked.sha256,
                ),
            );
        }
        out
    }
}

fn drive_feedback(
    f: &Fixture,
    session: &mut Session,
    reproduces: impl Fn(&[String]) -> bool,
) -> View {
    for _ in 0..64 {
        let view = session.view();
        if view.phase == Phase::Finished {
            return view;
        }
        assert_eq!(view.phase, Phase::Ready);
        let round = next_round(session).unwrap();
        let rv = round.view();
        let _ = apply_round(session, round, &Progress::default()).unwrap();
        // 真实磁盘核对：实际启用的 JAR 集合必须完全等于预览 keep，
        // 并以此实际集合计算合成反馈，而不是直接信任 rv.keep。
        let actual = f.enabled_jar_names();
        let mut expected = rv.keep.clone();
        expected.sort();
        assert_eq!(
            actual, expected,
            "实际启用集合必须完全等于预览保留集"
        );
        let answer = if reproduces(&actual) {
            Feedback::Reproduced
        } else {
            Feedback::NotReproduced
        };
        let _ = feedback(session, rv.round_id, answer).unwrap();
    }
    panic!("二分轮次未在预期上限内结束");
}

#[test]
fn grouping_dependency_components_and_disabled_files_stay_untouched() {
    let f = Fixture::new("grouping");
    f.add_fabric(
        "a.jar",
        "a",
        "1.0",
        json!({"depends": {"b": ">=1.0.0"}}),
    );
    f.add_fabric(
        "b.jar",
        "b",
        "1.0",
        json!({"depends": {"a": "*"}}),
    );
    f.add_fabric(
        "c.jar",
        "c",
        "1.0",
        json!({"depends": {"b": "[1.0,2.0)"}}),
    );
    // 声明冲突不强制合组，也不单独阻止执行（已知冲突由用户测试确认）。
    f.add_fabric("d.jar", "d", "1.0", json!({"breaks": {"a": "*"}}));
    // 原先已禁用文件与启用文件同 ID：不参与分组、不阻止执行、始终不动。
    f.add_fabric("old.jar.disabled", "a", "9.9", json!({}));
    // 不受支持的普通文件也被完整记录并校验。
    f.add_bytes("readme.txt", b"keep me");

    let before_bytes = f.byte_snapshot();
    let before_state = f.state_snapshot();
    let progress = Progress::default();
    let plan = preview(f.target(), &progress).unwrap();
    let view = plan.view();
    assert!(view.can_execute, "{:?}", view.warnings);
    assert_eq!(view.phase, Phase::Ready);
    assert_eq!(view.groups.len(), 2);
    let big = view
        .groups
        .iter()
        .find(|g| g.files.iter().any(|x| x.as_str() == "a.jar"))
        .unwrap();
    assert_eq!(
        big.files.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["a.jar", "b.jar", "c.jar"]
    );
    assert_eq!(big.label, "a + b + c");
    let small = view
        .groups
        .iter()
        .find(|g| g.files.iter().any(|x| x.as_str() == "d.jar"))
        .unwrap();
    assert_eq!(
        small.files.iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["d.jar"]
    );
    for g in &view.groups {
        assert!(!g.files.iter().any(|x| x.contains("disabled")));
        assert!(!g.files.iter().any(|x| x.as_str() == "readme.txt"));
    }
    let mut session = begin(plan, &progress).unwrap();
    let round = next_round(&session).unwrap();
    let rv = round.view();
    assert!(!rv.keep.is_empty() && !rv.disable.is_empty());
    let applied = apply_round(&mut session, round, &progress).unwrap();
    assert_eq!(applied.phase, Phase::AwaitingFeedback);
    let mut expected_keep = rv.keep.clone();
    expected_keep.sort();
    assert_eq!(f.enabled_jar_names(), expected_keep);
    // 原先禁用文件与普通文件在整个过程中保持原样。
    assert_eq!(
        stdfs::read(f.mods().join("old.jar.disabled")).unwrap(),
        before_bytes["old.jar.disabled"]
    );
    assert_eq!(
        stdfs::read(f.mods().join("readme.txt")).unwrap(),
        before_bytes["readme.txt"]
    );
    let _ = feedback(&mut session, rv.round_id, Feedback::Inconclusive).unwrap();
    let done = finish(&mut session).unwrap();
    assert_eq!(done.phase, Phase::Finished);
    assert_eq!(f.byte_snapshot(), before_bytes);
    assert_eq!(f.state_snapshot(), before_state);
}

#[test]
fn grouping_rejects_unknown_duplicate_nested_damaged_and_conditional() {
    // 重复 ID
    {
        let f = Fixture::new("dup");
        f.add_fabric("a.jar", "same", "1.0", json!({}));
        f.add_fabric("b.jar", "same", "2.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("重复 Mod ID")));
    }
    // 嵌套 JAR
    {
        let f = Fixture::new("nested");
        f.add_fabric(
            "a.jar",
            "a",
            "1.0",
            json!({"jars": [{"file": "inner.jar"}]}),
        );
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("嵌套 JAR")));
    }
    // 损坏元数据
    {
        let f = Fixture::new("damaged");
        f.add_bytes("bad.jar", b"not a zip");
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("无法可靠解析")));
    }
    // 未知版本范围
    {
        let f = Fixture::new("unknown-range");
        f.add_fabric(
            "a.jar",
            "a",
            "1.0",
            json!({"depends": {"b": ">=${version}"}}),
        );
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("版本范围无法判定")));
    }
    // 提供者版本未知
    {
        let f = Fixture::new("unknown-version");
        f.add_fabric("a.jar", "a", "1.0", json!({"depends": {"b": "*"}}));
        f.add_jar(
            "b.jar",
            &[(
                "fabric.mod.json",
                br#"{"schemaVersion":1,"id":"b","name":"b"}"#.to_vec(),
            )],
        );
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("缺少可靠版本证据")));
    }
    // 条件依赖
    {
        let f = Fixture::with_loader("quilt-cond", "Quilt");
        let quilt = json!({
            "quilt_loader": {
                "id": "q",
                "version": "1.0",
                "depends": [{"id": "r", "versions": "*", "unless": ["x"]}]
            }
        });
        f.add_jar(
            "q.jar",
            &[("quilt.mod.json", serde_json::to_vec(&quilt).unwrap())],
        );
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("条件依赖")));
    }
}

#[test]
fn grouping_provides_alias_requires_version_evidence() {
    {
        let f = Fixture::new("alias-ok");
        f.add_fabric(
            "a.jar",
            "a",
            "1.0",
            json!({"depends": {"alias": "[1.0,2.0)"}}),
        );
        f.add_fabric(
            "b.jar",
            "b",
            "2.0",
            json!({"provides": [{"id": "alias", "version": "1.5"}]}),
        );
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let view = plan.view();
        assert!(!view.can_execute);
        assert!(view.warnings.iter().any(|w| w.contains("单组")));
        assert_eq!(view.groups.len(), 1);
        assert_eq!(
            view.groups[0]
                .files
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["a.jar", "b.jar"]
        );
        assert!(matches!(
            begin(plan, &Progress::default()),
            Err(Error::InvalidState(_))
        ));
    }
    {
        let f = Fixture::new("alias-no-version");
        f.add_fabric("a.jar", "a", "1.0", json!({"depends": {"alias": "*"}}));
        f.add_fabric(
            "b.jar",
            "b",
            "2.0",
            json!({"provides": ["alias"]}),
        );
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(plan.view().warnings.iter().any(|w| w.contains("缺少可靠版本证据")));
    }
}

#[test]
fn grouping_shared_dir_is_preview_only_and_multi_id_same_jar() {
    {
        let f = Fixture::new("shared");
        stdfs::create_dir_all(f.root.join("mods")).unwrap();
        let bytes = make_jar(&[("fabric.mod.json", fabric_json("a", "1.0", json!({})))]);
        stdfs::write(f.root.join("mods").join("a.jar"), bytes).unwrap();
        let plan = preview(f.target_shared(), &Progress::default()).unwrap();
        let view = plan.view();
        assert!(!view.can_execute);
        assert!(view.warnings.iter().any(|w| w.contains("共享目录")));
        let prog = Progress::default();
        assert!(matches!(
            begin(plan, &prog),
            Err(Error::InvalidState(_))
        ));
        assert!(discover().unwrap().is_empty());
        prog.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            preview(f.target_shared(), &prog),
            Err(Error::Cancelled)
        ));
    }
    {
        let f = Fixture::with_loader("multi-id", "Forge");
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
        f.add_jar("multi.jar", &[("META-INF/mods.toml", toml.to_vec())]);
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let view = plan.view();
        assert!(!view.can_execute);
        assert!(view.warnings.iter().any(|w| w.contains("单组")));
        assert_eq!(view.groups.len(), 1);
        assert_eq!(
            view.groups[0]
                .files
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["multi.jar"]
        );
        assert!(view.groups[0].label.contains("one") && view.groups[0].label.contains("two"));
        assert!(matches!(
            begin(plan, &Progress::default()),
            Err(Error::InvalidState(_))
        ));
        assert_eq!(f.state_snapshot(), before);
    }
}

#[test]
fn file_safety_rejects_hardlink() {
    let f = Fixture::new("hardlink");
    let src = f.base.join("outside.jar");
    let bytes = make_jar(&[("fabric.mod.json", fabric_json("h", "1.0", json!({})))]);
    stdfs::write(&src, &bytes).unwrap();
    stdfs::hard_link(&src, f.mods().join("h.jar")).unwrap();
    let err = preview(f.target(), &Progress::default()).unwrap_err();
    assert!(matches!(err, Error::UnsafePath(_)), "{err:?}");
}

#[cfg(windows)]
#[test]
fn file_safety_rejects_junction() {
    let f = Fixture::new("junction");
    let outside = f.base.join("outside_mods");
    stdfs::create_dir_all(&outside).unwrap();
    let bytes = make_jar(&[("fabric.mod.json", fabric_json("j", "1.0", json!({})))]);
    stdfs::write(outside.join("j.jar"), bytes).unwrap();
    let mods = f.mods();
    stdfs::remove_dir(&mods).unwrap();
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&mods)
        .arg(&outside)
        .status()
        .unwrap();
    if status.success() {
        let err = preview(f.target(), &Progress::default()).unwrap_err();
        assert!(matches!(err, Error::UnsafePath(_)), "{err:?}");
        let _ = stdfs::remove_dir(&mods);
    }
}

#[test]
fn search_single_fault_and_cross_half_conflict() {
    // 单故障：4 个独立组，问题仅由 a 触发。
    {
        let f = Fixture::new("single-fault");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let done = drive_feedback(&f, &mut session, |keep| {
            keep.iter().any(|x| x.as_str() == "a.jar")
        });
        assert_eq!(done.phase, Phase::Finished);
        assert_eq!(done.candidates, vec!["a".to_string()]);
        assert!(!done.history.is_empty());
        assert!(!done.can_execute);
        assert_eq!(f.state_snapshot(), before);
    }
    // 跨半区双 Mod 冲突：a+b 同时启用才复现，两半均不复现时保留两组。
    {
        let f = Fixture::new("cross-half");
        f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let done = drive_feedback(&f, &mut session, |keep| {
            keep.iter().any(|x| x.as_str() == "a.jar")
                && keep.iter().any(|x| x.as_str() == "b.jar")
        });
        assert_eq!(done.phase, Phase::Finished);
        assert_eq!(done.candidates.len(), 2);
        assert!(done.candidates.iter().any(|c| c.as_str() == "a"));
        assert!(done.candidates.iter().any(|c| c.as_str() == "b"));
        assert_eq!(f.state_snapshot(), before);
    }
}

#[test]
fn search_multiple_faults_inconclusive_contradiction_and_cancel() {
    // 多故障：a 与 c 都能触发问题，仍应收敛并恢复。
    {
        let f = Fixture::new("multi-fault");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let done = drive_feedback(&f, &mut session, |keep| {
            keep.iter().any(|x| x.as_str() == "a.jar")
                || keep.iter().any(|x| x.as_str() == "c.jar")
        });
        assert_eq!(done.phase, Phase::Finished);
        assert!(!done.candidates.is_empty());
        assert_eq!(f.state_snapshot(), before);
    }
    // 不确定反馈不缩小候选且恢复原始状态。
    {
        let f = Fixture::new("inconclusive");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let before_candidates = session.view().candidates;
        let round = next_round(&session).unwrap();
        let rv = round.view();
        let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
        let after = feedback(&mut session, rv.round_id, Feedback::Inconclusive).unwrap();
        assert_eq!(after.phase, Phase::Ready);
        assert_eq!(after.candidates, before_candidates);
        assert!(after.history.iter().any(|h| h.contains("不确定")));
        assert_eq!(f.state_snapshot(), before);
        let done = finish(&mut session).unwrap();
        assert_eq!(done.phase, Phase::Finished);
        assert_eq!(f.state_snapshot(), before);
    }
    // 矛盾反馈：与先前同一测试结果相反时不缩小候选并停止。
    {
        let f = Fixture::new("contradiction");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let before_candidates = session.view().candidates;
        let round = next_round(&session).unwrap();
        let rv = round.view();
        let key = round
            .round
            .keep_groups
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        session
            .record
            .algo
            .tested
            .push(super::journal::JournalTestResult {
                key,
                outcome: "reproduced".into(),
            });
        let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
        let after = feedback(&mut session, rv.round_id, Feedback::NotReproduced).unwrap();
        assert_eq!(after.phase, Phase::Finished);
        assert_eq!(after.candidates, before_candidates);
        assert!(after.history.iter().any(|h| h.contains("矛盾")));
        assert_eq!(f.state_snapshot(), before);
    }
    // 取消：开始前取消、应用前取消、应用中途取消。
    {
        let f = Fixture::new("cancel");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let cancelled = Progress::default();
        cancelled
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            preview(f.target(), &cancelled),
            Err(Error::Cancelled)
        ));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(matches!(begin(plan, &cancelled), Err(Error::Cancelled)));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        assert!(matches!(
            apply_round(&mut session, round, &cancelled),
            Err(Error::Cancelled)
        ));
        assert_eq!(session.view().phase, Phase::Ready);
        assert_eq!(f.state_snapshot(), before);
        // 中途取消（首个文件已应用后）
        let round = next_round(&session).unwrap();
        super::test_arm_cancel_after_first_applied();
        let prog = Progress::default();
        let err = apply_round(&mut session, round, &prog).unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err:?}");
        assert_eq!(session.view().phase, Phase::RecoveryRequired);
        let done = finish(&mut session).unwrap();
        assert_eq!(done.phase, Phase::Finished);
        assert_eq!(f.state_snapshot(), before);
    }
}

#[test]
fn chinese_names_mixed_suffixes_and_original_order_restored() {
    let f = Fixture::new("chinese");
    f.add_fabric("中文Mod.jar", "zh", "1.0", json!({}));
    f.add_fabric("b.jar", "b", "1.0", json!({}));
    f.add_fabric("测试.jar.disabled", "old", "1.0", json!({}));
    f.add_bytes("说明.txt", b"notes");
    let before_bytes = f.byte_snapshot();
    let before_state = f.state_snapshot();
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let view = plan.view();
    assert!(view.can_execute, "{:?}", view.warnings);
    assert!(view
        .groups
        .iter()
        .flat_map(|g| g.files.iter())
        .any(|f| f == "中文Mod.jar"));
    let mut session = begin(plan, &Progress::default()).unwrap();
    let done = drive_feedback(&f, &mut session, |keep| {
        keep.iter().any(|x| x.as_str() == "中文Mod.jar")
    });
    assert_eq!(done.phase, Phase::Finished);
    assert_eq!(f.byte_snapshot(), before_bytes);
    assert_eq!(f.state_snapshot(), before_state);
}

#[test]
fn tamper_and_preemption_fail_closed() {
    // 预览后同内容新身份替换 -> begin 拒绝。
    {
        let f = Fixture::new("replace-same-sha");
        let p = f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let bytes = stdfs::read(&p).unwrap();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        let other = f.mods().join("replacement.tmp");
        stdfs::write(&other, &bytes).unwrap();
        stdfs::remove_file(&p).unwrap();
        stdfs::rename(&other, &p).unwrap();
        assert!(matches!(
            begin(plan, &Progress::default()),
            Err(Error::PlanStale(_)) | Err(Error::UnsafePath(_))
        ));
        assert!(discover().unwrap().is_empty());
    }
    // 预览后内容篡改 -> begin 拒绝。
    {
        let f = Fixture::new("replace-content");
        let p = f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let mut bytes = stdfs::read(&p).unwrap();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        bytes[0] ^= 0xff;
        stdfs::write(&p, &bytes).unwrap();
        assert!(begin(plan, &Progress::default()).is_err());
    }
    // 同名不同 Mod ID 替换 -> plan stale，拒绝执行。
    {
        let f = Fixture::new("same-name-different-id");
        let p = f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        let replacement = make_jar(&[(
            "fabric.mod.json",
            fabric_json("other-id", "2.0", json!({})),
        )]);
        stdfs::write(&p, replacement).unwrap();
        assert!(matches!(
            begin(plan, &Progress::default()),
            Err(Error::PlanStale(_)) | Err(Error::UnsafePath(_))
        ));
    }
    // 实例配置快照变化 -> begin 拒绝。
    {
        let f = Fixture::new("config-change");
        f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let glaze = f.root.join("versions").join(&f.version).join("glaze");
        stdfs::create_dir_all(&glaze).unwrap();
        stdfs::write(glaze.join("config.json"), br#"{"schema":1,"width":900}"#).unwrap();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        stdfs::write(glaze.join("config.json"), br#"{"schema":1,"width":901}"#).unwrap();
        assert!(matches!(
            begin(plan, &Progress::default()),
            Err(Error::PlanStale(_))
        ));
    }
    // 应用前目标抢占：拒绝且保留外来文件。
    {
        let f = Fixture::new("preempt-target");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        let victim = round.view().disable[0].clone();
        let foreign = f.mods().join(format!("{victim}.disabled"));
        stdfs::write(&foreign, b"foreign").unwrap();
        assert!(apply_round(&mut session, round, &Progress::default()).is_err());
        assert_eq!(session.view().phase, Phase::Ready);
        assert_eq!(stdfs::read(&foreign).unwrap(), b"foreign");
        assert_eq!(f.state_snapshot()[&victim], before[&victim]);
    }
    // 等待反馈期间篡改已禁用文件：反馈/结束均 fail-closed，保留异常文件。
    {
        let f = Fixture::new("tamper-feedback");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        let rv = round.view();
        let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
        let victim = rv.disable[0].clone();
        let disabled = f.mods().join(format!("{victim}.disabled"));
        let mut bytes = stdfs::read(&disabled).unwrap();
        bytes[0] ^= 0xff;
        stdfs::write(&disabled, &bytes).unwrap();
        let err = feedback(&mut session, rv.round_id, Feedback::Reproduced).unwrap_err();
        assert!(matches!(err, Error::RecoveryRequired(_)), "{err:?}");
        assert_eq!(session.view().phase, Phase::RecoveryRequired);
        assert!(finish(&mut session).is_err());
        assert_eq!(session.view().phase, Phase::RecoveryRequired);
        assert_eq!(stdfs::read(&disabled).unwrap(), bytes);
        assert!(!f.mods().join(&victim).exists());
    }
    // 恢复原位置被外来文件抢占：保留双方并停止。
    {
        let f = Fixture::new("preempt-restore");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        let rv = round.view();
        let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
        let victim = rv.disable[0].clone();
        let foreign = f.mods().join(&victim);
        stdfs::write(&foreign, b"foreign").unwrap();
        let err = feedback(&mut session, rv.round_id, Feedback::Reproduced).unwrap_err();
        assert!(matches!(err, Error::RecoveryRequired(_)), "{err:?}");
        assert!(finish(&mut session).is_err());
        assert_eq!(stdfs::read(&foreign).unwrap(), b"foreign");
        assert!(f.mods().join(format!("{victim}.disabled")).exists());
    }
}

#[test]
fn corrupted_journal_and_replaced_origin_fail_closed() {
    // 日志损坏：discover fail-closed。
    {
        let f = Fixture::new("journal-corrupt");
        f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let session = begin(plan, &Progress::default()).unwrap();
        let txn_path = session.chain.txn.path.clone();
        drop(session);
        stdfs::write(txn_path.join("00000001.json"), b"not-json").unwrap();
        assert!(matches!(discover(), Err(Error::UnsafePath(_))));
    }
    // 目录替换：discover 显示 RecoveryRequired，recover 拒绝且不动原文件。
    {
        let f = Fixture::new("origin-replaced");
        f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let session = begin(plan, &Progress::default()).unwrap();
        drop(session);
        let mods = f.mods();
        let old = mods.parent().unwrap().join("mods_old");
        stdfs::rename(&mods, &old).unwrap();
        stdfs::create_dir(&mods).unwrap();
        let infos = discover().unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].view.phase, Phase::RecoveryRequired);
        assert!(matches!(recover(&infos[0].id), Err(Error::RecoveryRequired(_))));
        assert!(old.join("a.jar").exists());
        assert!(old.join("b.jar").exists());
    }
}

#[test]
fn crash_interruptions_recover_on_restart() {
    let stages = [
        "before_publish:00000001.json",
        "after_publish:00000001.json",
        "after_intent_persist",
        "before_publish:00000002.json",
        "after_publish:00000002.json",
        "after_rename_before_applied",
        "after_applied_journal",
        "after_feedback_persist",
        "after_restore_intent_persist",
        "after_restore_rename_before_applied",
    ];
    let exe = std::env::current_exe().unwrap();
    for stage in stages {
        let f = Fixture::new(&format!("crash-{}", stage.replace(':', "-")));
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before_bytes = f.byte_snapshot();
        let before_state = f.state_snapshot();
        let status = std::process::Command::new(&exe)
            .arg("crash_child_worker")
            .arg("--nocapture")
            .env("G12_CRASH_AT", stage)
            .env("G12_CHILD_GAME_ROOT", f.root.as_os_str())
            .env("G12_CHILD_VERSION", f.version.as_str())
            .env("GLAZE_BISECT_TEST_ROOT", f.launcher.as_os_str())
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(86),
            "stage {stage} 未在预期崩溃点退出：{status:?}"
        );
        if stage == "before_publish:00000001.json" {
            assert!(discover().unwrap().is_empty());
            assert_eq!(f.byte_snapshot(), before_bytes);
            assert_eq!(f.state_snapshot(), before_state);
            // 空事务目录不应永久阻塞新会话。
            let plan = preview(f.target(), &Progress::default()).unwrap();
            let mut session = begin(plan, &Progress::default()).unwrap();
            let done = finish(&mut session).unwrap();
            assert_eq!(done.phase, Phase::Finished);
            assert_eq!(f.state_snapshot(), before_state);
            continue;
        }
        let infos = discover().unwrap();
        assert_eq!(infos.len(), 1, "stage {stage} 应发现遗留事务");
        let view = recover(&infos[0].id).unwrap();
        assert_eq!(view.phase, Phase::Finished, "stage {stage}");
        assert_eq!(f.byte_snapshot(), before_bytes, "stage {stage}");
        assert_eq!(f.state_snapshot(), before_state, "stage {stage}");
        assert!(discover().unwrap().is_empty(), "stage {stage}");
    }
}

fn journal_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = stdfs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".json"))
        })
        .collect();
    files.sort();
    files
}

fn add_forge_mod(f: &Fixture, name: &str, id: &str) {
    let toml = format!(
        "modLoader=\"javafml\"\nloaderVersion=\"[47,)\"\nlicense=\"MIT\"\n[[mods]]\nmodId=\"{id}\"\nversion=\"1.0\"\n"
    );
    f.add_jar(name, &[("META-INF/mods.toml", toml.into_bytes())]);
}

#[test]
fn tampered_last_record_identity_and_forged_finished_fail_closed() {
    // 篡改末条记录伪造 Finished 并抹掉待恢复状态 -> discover fail-closed。
    {
        let f = Fixture::new("tamper-forged-finished");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
        let txn = session.chain.txn.path.clone();
        drop(session);
        let last = journal_files(&txn).pop().unwrap();
        let mut value: Value = serde_json::from_slice(&stdfs::read(&last).unwrap()).unwrap();
        value["phase"] = json!("Finished");
        for file in value["files"].as_array_mut().unwrap() {
            let orig = file["original_name"].clone();
            file["current_name"] = orig;
        }
        value["pending_restore"] = json!([]);
        value["current_round"] = Value::Null;
        value["pending_feedback"] = Value::Null;
        stdfs::write(&last, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(discover(), Err(Error::UnsafePath(_))));
    }
    // 篡改末条记录的 identity/摘要 -> 不可变快照校验失败。
    {
        let f = Fixture::new("tamper-identity-last");
        f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        f.add_fabric("c.jar", "c", "1.0", json!({}));
        f.add_fabric("d.jar", "d", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let session = begin(plan, &Progress::default()).unwrap();
        let txn = session.chain.txn.path.clone();
        drop(session);
        let last = journal_files(&txn).pop().unwrap();
        let mut value: Value = serde_json::from_slice(&stdfs::read(&last).unwrap()).unwrap();
        let idx = value["files"][0]["index"].as_u64().unwrap();
        value["files"][0]["index"] = json!(idx + 1);
        stdfs::write(&last, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(discover(), Err(Error::UnsafePath(_))));
    }
    // 篡改首条记录的原始身份且不更新计划摘要 -> 原始计划摘要重算失败。
    {
        let f = Fixture::new("tamper-first");
        f.add_fabric("a.jar", "a", "1.0", json!({}));
        f.add_fabric("b.jar", "b", "1.0", json!({}));
        f.add_fabric("c.jar", "c", "1.0", json!({}));
        f.add_fabric("d.jar", "d", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let session = begin(plan, &Progress::default()).unwrap();
        let txn = session.chain.txn.path.clone();
        drop(session);
        let first = txn.join("00000001.json");
        let mut value: Value = serde_json::from_slice(&stdfs::read(&first).unwrap()).unwrap();
        value["files"][0]["sha256"] = json!("0".repeat(64));
        stdfs::write(&first, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(matches!(discover(), Err(Error::UnsafePath(_))));
    }
}

#[test]
fn journal_chain_interruption_and_active_directory_locks() {
    let f = Fixture::new("journal-interrupt");
    for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
        f.add_fabric(file, id, "1.0", json!({}));
    }
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let mut session = begin(plan, &Progress::default()).unwrap();
    let round = next_round(&session).unwrap();
    let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
    let txn = session.chain.txn.path.clone();
    #[cfg(windows)]
    {
        assert!(stdfs::remove_file(txn.join("00000001.json")).is_err());
        let moved = txn.parent().unwrap().join("moved-txn");
        assert!(stdfs::rename(&txn, &moved).is_err());
    }
    drop(session);
    stdfs::remove_file(txn.join("00000001.json")).unwrap();
    assert!(matches!(discover(), Err(Error::UnsafePath(_))));
}

#[test]
fn foreign_file_preempts_apply_and_keeps_untouched() {
    let f = Fixture::new("foreign-file");
    for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
        f.add_fabric(file, id, "1.0", json!({}));
    }
    let before = f.state_snapshot();
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let mut session = begin(plan, &Progress::default()).unwrap();
    let round = next_round(&session).unwrap();
    let foreign = f.mods().join("foreign.jar");
    stdfs::write(&foreign, b"foreign").unwrap();
    assert!(apply_round(&mut session, round, &Progress::default()).is_err());
    assert_eq!(session.view().phase, Phase::Ready);
    assert_eq!(stdfs::read(&foreign).unwrap(), b"foreign");
    stdfs::remove_file(&foreign).unwrap();
    assert_eq!(f.state_snapshot(), before);
}

#[test]
fn capacity_and_first_version_limits_reject_start_safely() {
    // 40 个启用候选 + 88 个其他文件（总 128 个）配合长文件名，最坏日志预算超限。
    let f = Fixture::new("capacity");
    let long = "x".repeat(90);
    for i in 0..40 {
        let name = format!("m{i:02}{long}.jar");
        f.add_fabric(
            &name,
            &format!("m{i}"),
            "1.0",
            json!({}),
        );
    }
    for i in 0..88 {
        let name = format!("o{i:02}{long}.txt");
        f.add_bytes(&name, b"other");
    }
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let view = plan.view();
    assert!(!view.can_execute);
    assert!(
        view.warnings
            .iter()
            .any(|w| w.contains("无法保证事务日志容量")),
        "{:?}",
        view.warnings
    );
    assert!(matches!(
        begin(plan, &Progress::default()),
        Err(Error::InvalidState(_))
    ));
}

#[test]
fn strict_lineage_rejects_legacy_loader_conflict_and_window_uncertainty() {
    // 仅 mcmod.info（legacy）拒绝执行。
    {
        let f = Fixture::with_loader("legacy-mcmod", "Forge");
        let mcmod = |id: &str| {
            serde_json::to_vec(&json!({"modList": [{"modid": id, "version": "1.0"}]}))
                .unwrap()
        };
        f.add_jar("a.jar", &[("mcmod.info", mcmod("a"))]);
        f.add_jar("b.jar", &[("mcmod.info", mcmod("b"))]);
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let view = plan.view();
        assert!(!view.can_execute);
        assert!(
            view.warnings.iter().any(|w| w.contains("mcmod.info")),
            "{:?}",
            view.warnings
        );
    }
    // 加载器版本证据矛盾（同一加载器多个版本库坐标）拒绝执行。
    {
        let f = Fixture::with_loader("loader-version-conflict", "Forge");
        let v = json!({
            "id": f.version,
            "mainClass": "net.minecraft.client.main.Main",
            "clientVersion": "1.20.1",
            "assets": "5",
            "javaVersion": {"majorVersion": 21},
            "libraries": [
                {"name": "net.minecraftforge:forge:1.20.1-47.2.0"},
                {"name": "net.minecraftforge:forge:1.20.1-47.1.0"}
            ]
        });
        stdfs::write(
            f.root
                .join("versions")
                .join(&f.version)
                .join(format!("{}.json", f.version)),
            serde_json::to_vec_pretty(&v).unwrap(),
        )
        .unwrap();
        add_forge_mod(&f, "a.jar", "a");
        add_forge_mod(&f, "b.jar", "b");
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let view = plan.view();
        assert!(!view.can_execute);
        assert!(
            view.warnings.iter().any(|w| w.contains("加载器无法可靠确认")),
            "{:?}",
            view.warnings
        );
    }
    // 窗口条件使用严格配置实际值：fullscreen 覆盖后 has_custom_resolution=false，
    // 带该条件的加载器库不生效，加载器不可靠并拒绝执行。
    {
        let f = Fixture::with_loader("window-cond", "Forge");
        let v = json!({
            "id": f.version,
            "mainClass": "net.minecraft.client.main.Main",
            "clientVersion": "1.20.1",
            "assets": "5",
            "javaVersion": {"majorVersion": 21},
            "libraries": [{
                "name": "net.minecraftforge:forge:1.20.1-47.2.0",
                "rules": [{
                    "action": "allow",
                    "features": {"has_custom_resolution": true}
                }]
            }]
        });
        stdfs::write(
            f.root
                .join("versions")
                .join(&f.version)
                .join(format!("{}.json", f.version)),
            serde_json::to_vec_pretty(&v).unwrap(),
        )
        .unwrap();
        add_forge_mod(&f, "a.jar", "a");
        add_forge_mod(&f, "b.jar", "b");
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute, "{:?}", plan.view().warnings);
        let glaze = f.root.join("versions").join(&f.version).join("glaze");
        stdfs::create_dir_all(&glaze).unwrap();
        stdfs::write(
            glaze.join("config.json"),
            br#"{"schema":1,"fullscreen":true}"#,
        )
        .unwrap();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan.view().can_execute);
        assert!(
            plan.view()
                .warnings
                .iter()
                .any(|w| w.contains("加载器无法可靠确认")),
            "{:?}",
            plan.view().warnings
        );
        // 配置损坏无法严格确定窗口条件 -> 直接拒绝预览。
        stdfs::write(glaze.join("config.json"), b"{bad json").unwrap();
        assert!(matches!(
            preview(f.target(), &Progress::default()),
            Err(Error::MetadataUnknown(_))
        ));
    }
}

#[test]
fn unfinished_g07_transaction_blocks_preview_begin_and_apply() {
    let make_g07 = |f: &Fixture| {
        let instance = f.root.join("versions").join(&f.version);
        let instance_key = stdfs::canonicalize(&instance)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mods_key = stdfs::canonicalize(f.mods())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let tx_id = uuid::Uuid::new_v4().to_string();
        let dir = instance.join("glaze").join("mod-batches").join(&tx_id);
        stdfs::create_dir_all(&dir).unwrap();
        let manifest = json!({
            "schema": 1,
            "tx_id": tx_id,
            "instance": instance_key,
            "mods_dir": mods_key,
            "mc": "1.20.1",
            "loader": "Fabric",
            "status": "applying",
            "created_at": 1,
            "locks": [],
            "items": [],
            "after": []
        });
        stdfs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        dir
    };
    // preview 与 begin 拒绝。
    {
        let f = Fixture::new("g07-begin");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let plan = preview(f.target(), &Progress::default()).unwrap();
        assert!(plan.view().can_execute);
        let g07 = make_g07(&f);
        let plan2 = preview(f.target(), &Progress::default()).unwrap();
        assert!(!plan2.view().can_execute);
        assert!(
            plan2
                .view()
                .warnings
                .iter()
                .any(|w| w.contains("G07") || w.contains("批量事务")),
            "{:?}",
            plan2.view().warnings
        );
        assert!(matches!(
            begin(plan, &Progress::default()),
            Err(Error::Busy(_))
        ));
        stdfs::remove_dir_all(g07).unwrap();
    }
    // apply_round 拒绝且不修改文件。
    {
        let f = Fixture::new("g07-apply");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let before = f.state_snapshot();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        let g07 = make_g07(&f);
        let err = apply_round(&mut session, round, &Progress::default()).unwrap_err();
        assert!(matches!(err, Error::Busy(_)), "{err:?}");
        assert_eq!(session.view().phase, Phase::Ready);
        assert_eq!(f.state_snapshot(), before);
        stdfs::remove_dir_all(g07).unwrap();
    }
}

#[test]
fn stale_recovery_id_is_rejected_after_log_changes() {
    let f = Fixture::new("stale-recovery-id");
    f.add_fabric("a.jar", "a", "1.0", json!({}));
    f.add_fabric("b.jar", "b", "1.0", json!({}));
    f.add_fabric("c.jar", "c", "1.0", json!({}));
    f.add_fabric("d.jar", "d", "1.0", json!({}));
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let session = begin(plan, &Progress::default()).unwrap();
    drop(session);
    let infos = discover().unwrap();
    assert_eq!(infos.len(), 1);
    let id = infos[0].id.clone();
    let view = recover(&id).unwrap();
    assert_eq!(view.phase, Phase::Finished);
    assert!(matches!(recover(&id), Err(Error::PlanStale(_))));
}

#[test]
fn tmp_file_name_rejected_by_preview_and_first_record_validation() {
    let f = Fixture::new("tmp-name");
    f.add_fabric("a.jar", "a", "1.0", json!({}));
    f.add_fabric("b.jar", "b", "1.0", json!({}));
    let tmp = f.add_bytes(".tmp", b"other");
    let err = preview(f.target(), &Progress::default()).unwrap_err();
    assert!(matches!(err, Error::UnsafePath(_)), "{err:?}");
    assert!(tmp.exists());
    stdfs::remove_file(&tmp).unwrap();

    // 合成：绕过预览直接尝试发布含 .tmp 的首条正式记录，必须被完整首条记录校验拒绝，
    // 不发布任何记录也不修改 Mod 文件。
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let before = f.state_snapshot();
    let base = super::fs::ensure_journal_base().unwrap();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let txn = super::fs::create_txn_dir(&base, &id).unwrap();
    let mut chain = super::journal::JournalChain {
        txn,
        last_seq: 0,
        last_hash: super::journal::GENESIS_HASH.to_string(),
        total_bytes: 0,
        held: Vec::new(),
    };
    let mut record = plan.record.clone();
    record.id = id;
    record.phase = "Ready".into();
    let mut extra = record.files[0].clone();
    extra.original_name = ".tmp".into();
    extra.original_enabled = false;
    extra.modifiable = false;
    extra.current_name = ".tmp".into();
    record.files.push(extra);
    record.plan_digest = super::journal::compute_plan_digest(&record).unwrap();
    let err = super::journal::write_new(&mut chain, &mut record, &Progress::default())
        .unwrap_err();
    assert!(matches!(err, Error::UnsafePath(_)), "{err:?}");
    assert!(journal_files(&chain.txn.path).is_empty());
    assert_eq!(f.state_snapshot(), before);
}

#[test]
fn repeated_restore_failures_do_not_consume_budget_and_same_intent_resumes() {
    let f = Fixture::new("retry-budget");
    for (file, id) in [("a.jar", "a"), ("b.jar", "b")] {
        f.add_fabric(file, id, "1.0", json!({}));
    }
    let before = f.state_snapshot();
    let plan = preview(f.target(), &Progress::default()).unwrap();
    let mut session = begin(plan, &Progress::default()).unwrap();
    let round = next_round(&session).unwrap();
    let _ = apply_round(&mut session, round, &Progress::default()).unwrap();
    assert_eq!(session.record.pending_restore.len(), 1);
    let orig = session.record.pending_restore.last().unwrap().clone();
    let file = session
        .record
        .files
        .iter()
        .find(|f| f.original_name == orig)
        .unwrap()
        .clone();
    assert_eq!(file.current_name, file.disabled_name());
    let op = super::journal::JournalOp {
        from: file.disabled_name(),
        to: orig.clone(),
        volume: file.volume,
        index: file.index,
        size: file.size,
        sha256: file.sha256.clone(),
        kind: "restore".into(),
    };
    let mut with_intent = session.record.clone();
    with_intent.phase = "Restoring".into();
    with_intent.pending_intent = Some(op);
    with_intent.status = "正在恢复原始状态".into();
    super::journal::write_new(
        &mut session.chain,
        &mut with_intent,
        &Progress::default(),
    )
    .unwrap();
    session.record = with_intent;
    let txn_path = session.chain.txn.path.clone();
    let records_before = journal_files(&txn_path).len();
    drop(session);

    // 原位置被外来文件占用：反复恢复失败，不追加无进展的 Restoring/RecoveryRequired 记录。
    let foreign = f.mods().join(&orig);
    stdfs::write(&foreign, b"foreign").unwrap();
    let infos = discover().unwrap();
    assert_eq!(infos.len(), 1);
    let id = infos[0].id.clone();
    for _ in 0..5 {
        let err = recover(&id).unwrap_err();
        assert!(matches!(err, Error::RecoveryRequired(_)), "{err:?}");
    }
    assert_eq!(journal_files(&txn_path).len(), records_before);
    let again = discover().unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, id);

    // 仅剩当前状态已预留的恢复额度（restore intent n=1 -> 3 条）时解除占用，
    // 仍能在同一意图下完成无覆盖改名并写入实际结果与终态。
    super::journal::set_test_limits(
        records_before as u64 + 3,
        super::fs::MAX_JOURNAL_TOTAL_BYTES,
    );
    stdfs::remove_file(&foreign).unwrap();
    let view = recover(&id).unwrap();
    assert_eq!(view.phase, Phase::Finished);
    assert_eq!(f.state_snapshot(), before);
    assert_eq!(journal_files(&txn_path).len(), records_before + 2);
    assert!(discover().unwrap().is_empty());
    super::journal::reset_test_limits();
}

#[test]
fn crash_child_worker() {
    let Ok(game_root) = std::env::var("G12_CHILD_GAME_ROOT") else {
        return;
    };
    let version =
        std::env::var("G12_CHILD_VERSION").unwrap_or_else(|_| "Inst".to_string());
    let stage = std::env::var("G12_CRASH_AT").unwrap_or_default();
    let target = Target {
        game_root: PathBuf::from(game_root),
        version,
        isolated: true,
    };
    let progress = Progress::default();
    let plan = preview(target, &progress).unwrap();
    let mut session = begin(plan, &progress).unwrap();
    let round = next_round(&session).unwrap();
    let rv = round.view();
    let _ = apply_round(&mut session, round, &progress).unwrap();
    if stage.starts_with("after_feedback") || stage.starts_with("after_restore") {
        let _ = feedback(&mut session, rv.round_id, Feedback::Reproduced).unwrap();
    }
    std::process::exit(0);
}
