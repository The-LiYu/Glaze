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

fn drive_feedback(session: &mut Session, reproduces: impl Fn(&[String]) -> bool) -> View {
    for _ in 0..64 {
        let view = session.view();
        if view.phase == Phase::Finished {
            return view;
        }
        assert_eq!(view.phase, Phase::Ready);
        let round = next_round(session).unwrap();
        let rv = round.view();
        let keep = rv.keep.clone();
        let _ = apply_round(session, round, &Progress::default()).unwrap();
        let answer = if reproduces(&keep) {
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
        assert!(view.can_execute, "{:?}", view.warnings);
        assert_eq!(view.groups.len(), 1);
        assert_eq!(
            view.groups[0]
                .files
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["a.jar", "b.jar"]
        );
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
        let mut prog = Progress::default();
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
        assert!(view.can_execute, "{:?}", view.warnings);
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
        let mut session = begin(plan, &Progress::default()).unwrap();
        let done = finish(&mut session).unwrap();
        assert_eq!(done.phase, Phase::Finished);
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
        let done = drive_feedback(&mut session, |keep| {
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
        let done = drive_feedback(&mut session, |keep| {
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
        let done = drive_feedback(&mut session, |keep| {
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
        let mut cancelled = Progress::default();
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
    let done = drive_feedback(&mut session, |keep| {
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
        let bytes = stdfs::read(&p).unwrap();
        let plan = preview(f.target(), &Progress::default()).unwrap();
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
        let mut bytes = stdfs::read(&p).unwrap();
        let plan = preview(f.target(), &Progress::default()).unwrap();
        bytes[0] ^= 0xff;
        stdfs::write(&p, &bytes).unwrap();
        assert!(begin(plan, &Progress::default()).is_err());
    }
    // 同名不同 Mod ID 替换 -> plan stale，拒绝执行。
    {
        let f = Fixture::new("same-name-different-id");
        let p = f.add_fabric("a.jar", "a", "1.0", json!({}));
        let plan = preview(f.target(), &Progress::default()).unwrap();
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
        let mut session = begin(plan, &Progress::default()).unwrap();
        let round = next_round(&session).unwrap();
        let victim = round.view().disable[0].clone();
        let foreign = f.mods().join(format!("{victim}.disabled"));
        stdfs::write(&foreign, b"foreign").unwrap();
        assert!(apply_round(&mut session, round, &Progress::default()).is_err());
        assert_eq!(session.view().phase, Phase::Ready);
        assert_eq!(stdfs::read(&foreign).unwrap(), b"foreign");
        assert_eq!(stdfs::read(f.mods().join(&victim)).unwrap(), before[&victim]);
    }
    // 等待反馈期间篡改已禁用文件：反馈/结束均 fail-closed，保留异常文件。
    {
        let f = Fixture::new("tamper-feedback");
        for (file, id) in [("a.jar", "a"), ("b.jar", "b"), ("c.jar", "c"), ("d.jar", "d")] {
            f.add_fabric(file, id, "1.0", json!({}));
        }
        let plan = preview(f.target(), &Progress::default()).unwrap();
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
