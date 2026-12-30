use super::*;
use crate::settings::{GameRoot, Settings};
use base64::Engine;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const VERSION: &str = "我的 实例";

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    cfg: Settings,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let base = crate::util::temp_test_dir(&format!("shortcut-{tag}"));
        let root = base.join("游戏 根目录");
        let version_dir = root.join("versions").join(VERSION);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join(format!("{VERSION}.json")),
            br#"{"id":"fixture"}"#,
        )
        .unwrap();
        let cfg = Settings {
            game_roots: vec![GameRoot {
                id: "r1".into(),
                name: "测试根".into(),
                path: root.to_string_lossy().to_string(),
            }],
            active_root: "r1".into(),
            ..Settings::default()
        };
        Self { base, root, cfg }
    }

    fn version_dir(&self) -> PathBuf {
        self.root.join("versions").join(VERSION)
    }

    fn rename_instance(&self, from: &str, to: &str) {
        let versions = self.root.join("versions");
        std::fs::rename(versions.join(from), versions.join(to)).unwrap();
        let dir = versions.join(to);
        std::fs::rename(
            dir.join(format!("{from}.json")),
            dir.join(format!("{to}.json")),
        )
        .unwrap();
    }

    fn create_instance(&self, name: &str) {
        let dir = self.root.join("versions").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.json")), br#"{"id":"other"}"#).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn raw_token(json: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes())
}

#[test]
fn capture_resolve_and_verify_follow_unique_rename() {
    let fx = Fixture::new("rename");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let resolved = target.resolve(&fx.cfg).unwrap();
    assert_eq!(resolved.root_id, "r1");
    assert_eq!(resolved.version, VERSION);
    assert!(same_path(
        &std::fs::canonicalize(&resolved.root).unwrap(),
        &std::fs::canonicalize(&fx.root).unwrap()
    ));
    target.verify_selected(&fx.cfg, &fx.root, VERSION).unwrap();

    fx.rename_instance(VERSION, "重命名 之后");
    let resolved = target.resolve(&fx.cfg).unwrap();
    assert_eq!(resolved.version, "重命名 之后");
    target
        .verify_selected(&fx.cfg, &fx.root, "重命名 之后")
        .unwrap();
    assert!(target.verify_selected(&fx.cfg, &fx.root, VERSION).is_err());

    // 同名旧目录重新出现也不能被误认为原实例。
    fx.create_instance(VERSION);
    let resolved = target.resolve(&fx.cfg).unwrap();
    assert_eq!(resolved.version, "重命名 之后");
    assert!(target.verify_selected(&fx.cfg, &fx.root, VERSION).is_err());
}

#[test]
fn resolve_rejects_missing_and_replaced_instance() {
    let fx = Fixture::new("instance-state");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();

    std::fs::remove_dir_all(fx.version_dir()).unwrap();
    assert!(target.resolve(&fx.cfg).is_err());
    assert!(target.verify_selected(&fx.cfg, &fx.root, VERSION).is_err());

    // 同名重建但目录身份已变化，仍必须拒绝。
    fx.create_instance(VERSION);
    assert!(target.resolve(&fx.cfg).is_err());
    assert!(target.verify_selected(&fx.cfg, &fx.root, VERSION).is_err());
}

#[test]
fn resolve_follows_registered_root_relocation_by_identity() {
    let fx = Fixture::new("root-relocate");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let moved = fx.base.join("根目录 新位置");
    std::fs::rename(&fx.root, &moved).unwrap();
    let mut cfg = fx.cfg.clone();
    cfg.game_roots[0].path = moved.to_string_lossy().to_string();

    let resolved = target.resolve(&cfg).unwrap();
    assert_eq!(resolved.root_id, "r1");
    assert_eq!(resolved.version, VERSION);
    assert!(same_path(
        &std::fs::canonicalize(&resolved.root).unwrap(),
        &std::fs::canonicalize(&moved).unwrap()
    ));
    target.verify_selected(&cfg, &moved, VERSION).unwrap();
    assert!(target.verify_selected(&cfg, &fx.root, VERSION).is_err());
}

#[test]
fn resolve_rejects_replaced_versions_or_root_directory() {
    let fx = Fixture::new("versions-replaced");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let versions = fx.root.join("versions");
    let moved = fx.root.join("versions-old");
    std::fs::rename(&versions, &moved).unwrap();
    std::fs::create_dir_all(&versions).unwrap();
    fx.create_instance(VERSION);
    assert!(target.resolve(&fx.cfg).is_err());
    assert!(target.verify_selected(&fx.cfg, &fx.root, VERSION).is_err());

    let fx = Fixture::new("root-replaced");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let moved_root = fx.base.join("moved-root");
    std::fs::rename(&fx.root, &moved_root).unwrap();
    std::fs::create_dir_all(fx.root.join("versions").join(VERSION)).unwrap();
    std::fs::write(
        fx.root
            .join("versions")
            .join(VERSION)
            .join(format!("{VERSION}.json")),
        br#"{"id":"new-root"}"#,
    )
    .unwrap();
    assert!(target.resolve(&fx.cfg).is_err());
    assert!(target.verify_selected(&fx.cfg, &fx.root, VERSION).is_err());
}

#[test]
fn resolve_rejects_unknown_or_duplicate_root_and_inactive_selection() {
    let fx = Fixture::new("root-state");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();

    let mut unknown = fx.cfg.clone();
    unknown.game_roots[0].id = "other".into();
    unknown.active_root = "other".into();
    assert!(target.resolve(&unknown).is_err());

    let mut duplicate_id = fx.cfg.clone();
    duplicate_id.game_roots.push(GameRoot {
        id: "r1".into(),
        name: "重复".into(),
        path: fx.root.to_string_lossy().to_string(),
    });
    assert!(target.resolve(&duplicate_id).is_err());
    assert!(ShortcutTarget::capture(&duplicate_id, &fx.root, VERSION).is_err());

    let mut duplicate_path = fx.cfg.clone();
    duplicate_path.game_roots.push(GameRoot {
        id: "r2".into(),
        name: "重复路径".into(),
        path: fx.root.to_string_lossy().to_string(),
    });
    assert!(ShortcutTarget::capture(&duplicate_path, &fx.root, VERSION).is_err());

    let mut inactive = fx.cfg.clone();
    inactive.game_roots.push(GameRoot {
        id: "r2".into(),
        name: "另一个根".into(),
        path: fx.base.join("other-root").to_string_lossy().to_string(),
    });
    inactive.active_root = "r2".into();
    assert!(target.verify_selected(&inactive, &fx.root, VERSION).is_err());

    let outside = fx.base.join("unregistered");
    std::fs::create_dir_all(outside.join("versions").join(VERSION)).unwrap();
    std::fs::write(
        outside
            .join("versions")
            .join(VERSION)
            .join(format!("{VERSION}.json")),
        b"{}",
    )
    .unwrap();
    assert!(ShortcutTarget::capture(&fx.cfg, &outside, VERSION).is_err());
}

#[test]
fn capture_and_verify_reject_wrong_root_or_invalid_names() {
    let fx = Fixture::new("arguments");
    assert!(ShortcutTarget::capture(&fx.cfg, &fx.root, "").is_err());
    assert!(ShortcutTarget::capture(&fx.cfg, &fx.root, "不存在的实例").is_err());
    assert!(ShortcutTarget::capture(&fx.cfg, &fx.root, "坏/名字").is_err());

    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let other_root = fx.base.join("另一个根");
    std::fs::create_dir_all(other_root.join("versions").join(VERSION)).unwrap();
    std::fs::write(
        other_root
            .join("versions")
            .join(VERSION)
            .join(format!("{VERSION}.json")),
        b"{}",
    )
    .unwrap();
    assert!(target.verify_selected(&fx.cfg, &other_root, VERSION).is_err());
}

#[test]
fn duplicate_identity_matches_are_rejected() {
    assert!(select_unique_match(Vec::new()).is_err());
    assert_eq!(select_unique_match(vec!["one".into()]).unwrap(), "one");
    let err = select_unique_match(vec!["one".into(), "two".into()]).unwrap_err();
    assert!(err.contains("不唯一"), "{err}");
}

#[test]
fn token_roundtrip_is_urlsafe_and_contains_only_frozen_fields() {
    let mut cfg = Settings::default();
    let base = crate::util::temp_test_dir("shortcut-token");
    let root = base.join("root");
    let version_dir = root.join("versions").join(VERSION);
    std::fs::create_dir_all(&version_dir).unwrap();
    std::fs::write(
        version_dir.join(format!("{VERSION}.json")),
        br#"{"id":"fixture"}"#,
    )
    .unwrap();
    cfg.game_roots = vec![GameRoot {
        id: "r1".into(),
        name: "根".into(),
        path: root.to_string_lossy().to_string(),
    }];
    cfg.active_root = "r1".into();
    cfg.accounts.push(crate::settings::Account {
        kind: "microsoft".into(),
        name: "player".into(),
        access_token: "SECRET_ACCESS_TOKEN".into(),
        refresh_token: "SECRET_REFRESH_TOKEN".into(),
        ..crate::settings::Account::offline("player")
    });

    let target = ShortcutTarget::capture(&cfg, &root, VERSION).unwrap();
    let token = target.encode_token().unwrap();
    assert!(!token.is_empty());
    assert!(token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    assert!(!token.contains('='));
    assert!(!token.contains('/'));
    assert!(!token.contains('+'));

    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.as_bytes())
        .unwrap();
    let text = String::from_utf8(json).unwrap();
    assert!(!text.contains("SECRET_ACCESS_TOKEN"));
    assert!(!text.contains("SECRET_REFRESH_TOKEN"));
    assert!(!text.contains("player"));
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "created_at",
            "root_dir",
            "root_id",
            "schema",
            "version",
            "version_dir",
            "versions_dir"
        ]
    );

    let decoded = ShortcutTarget::decode_token(&token).unwrap();
    assert_eq!(decoded, target);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn token_validation_rejects_malformed_tampered_and_unbounded_values() {
    let fx = Fixture::new("token-strict");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let token = target.encode_token().unwrap();
    let plain: String = String::from_utf8(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.as_bytes())
            .unwrap(),
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&plain).unwrap();

    assert!(ShortcutTarget::decode_token("").is_err());
    assert!(ShortcutTarget::decode_token(&format!("{token}=")).is_err());
    assert!(ShortcutTarget::decode_token("not+url/safe").is_err());
    assert!(ShortcutTarget::decode_token(&"A".repeat(MAX_TOKEN_CHARS + 1)).is_err());

    let mut extra = value.clone();
    extra["account"] = serde_json::json!("player");
    assert!(ShortcutTarget::decode_token(&raw_token(&extra.to_string())).is_err());

    let mut missing = value.clone();
    missing.as_object_mut().unwrap().remove("created_at");
    assert!(ShortcutTarget::decode_token(&raw_token(&missing.to_string())).is_err());

    let mut schema = value.clone();
    schema["schema"] = serde_json::json!(2);
    assert!(ShortcutTarget::decode_token(&raw_token(&schema.to_string())).is_err());

    let mut bad_version = value.clone();
    bad_version["version"] = serde_json::json!("坏/名字");
    assert!(ShortcutTarget::decode_token(&raw_token(&bad_version.to_string())).is_err());

    let mut bad_root = value.clone();
    bad_root["root_id"] = serde_json::json!("");
    assert!(ShortcutTarget::decode_token(&raw_token(&bad_root.to_string())).is_err());

    let mut bad_time = value.clone();
    bad_time["created_at"] = serde_json::json!("2026-13-99T99:99:99Z");
    assert!(ShortcutTarget::decode_token(&raw_token(&bad_time.to_string())).is_err());

    let mut unknown_identity = value.clone();
    unknown_identity["root_dir"]["path"] = serde_json::json!("C:/fallback");
    assert!(ShortcutTarget::decode_token(&raw_token(&unknown_identity.to_string())).is_err());

    let mut truncated = value.clone();
    truncated["version_dir"]["index"] = serde_json::json!(0);
    truncated["version_dir"]["volume"] = serde_json::json!(0);
    assert!(ShortcutTarget::decode_token(&raw_token(&truncated.to_string())).is_err());

    let mut missing_created = value.clone();
    missing_created["root_dir"]
        .as_object_mut()
        .unwrap()
        .remove("creation_time");
    assert!(ShortcutTarget::decode_token(&raw_token(&missing_created.to_string())).is_err());

    let mut zero_created = value.clone();
    zero_created["version_dir"]["creation_time"] = serde_json::json!(0);
    assert!(ShortcutTarget::decode_token(&raw_token(&zero_created.to_string())).is_err());

    let trailing = raw_token(&format!("{value}{{}}"));
    assert!(ShortcutTarget::decode_token(&trailing).is_err());
}

#[test]
fn resolve_rejects_mismatched_directory_creation_time() {
    let fx = Fixture::new("creation-time");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let token = target.encode_token().unwrap();
    let plain = String::from_utf8(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.as_bytes())
            .unwrap(),
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&plain).unwrap();
    for key in ["root_dir", "versions_dir", "version_dir"] {
        let mut tampered = value.clone();
        let creation_time = tampered[key]["creation_time"].as_u64().unwrap();
        tampered[key]["creation_time"] =
            serde_json::json!(creation_time.wrapping_add(1).max(1));
        let decoded =
            ShortcutTarget::decode_token(&raw_token(&tampered.to_string())).unwrap();
        assert_ne!(decoded, target, "{key}");
        assert!(decoded.resolve(&fx.cfg).is_err(), "{key}");
        assert!(
            decoded
                .verify_selected(&fx.cfg, &fx.root, VERSION)
                .is_err(),
            "{key}"
        );
    }
}

#[test]
fn parse_args_is_strict_and_never_falls_back() {
    let fx = Fixture::new("parse-args");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let token = target.encode_token().unwrap();

    let exe = OsString::from("Glaze.exe");
    assert_eq!(parse_args(Vec::<OsString>::new()).unwrap(), None);
    assert_eq!(parse_args(vec![exe.clone()]).unwrap(), None);
    assert_eq!(
        parse_args(vec![
            exe.clone(),
            OsString::from("--launch-instance"),
            OsString::from(&token),
        ])
        .unwrap(),
        Some(target.clone())
    );

    assert!(parse_args(vec![
        exe.clone(),
        OsString::from("--launch-instance"),
    ])
    .is_err());
    assert!(parse_args(vec![
        exe.clone(),
        OsString::from("--launch-instance"),
        OsString::from(&token),
        OsString::from("--extra"),
    ])
    .is_err());
    assert!(parse_args(vec![
        exe.clone(),
        OsString::from("--launch-instance"),
        OsString::from(&token),
        OsString::from("--launch-instance"),
        OsString::from(&token),
    ])
    .is_err());
    assert!(parse_args(vec![
        exe.clone(),
        OsString::from(format!("--launch-instance={token}")),
    ])
    .is_err());
    assert!(parse_args(vec![
        exe.clone(),
        OsString::from("--other-flag"),
        OsString::from(&token),
    ])
    .is_err());
    assert!(parse_args(vec![
        exe.clone(),
        OsString::from("--launch-instance"),
        OsString::from("not-a-token"),
    ])
    .is_err());
    assert!(parse_args(vec![
        exe.clone(),
        OsString::from("--launch-instance"),
        OsString::from(&token),
        OsString::from("--launch-instance"),
    ])
    .is_err());

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let bad = OsString::from_wide(&[0xD800]);
        assert!(parse_args(vec![
            exe,
            OsString::from("--launch-instance"),
            bad,
        ])
        .is_err());
    }
}

#[cfg(windows)]
fn run_powershell(script: &str, envs: &[(&str, &std::ffi::OsStr)]) -> bool {
    run_powershell_script(script, envs, "测试 PowerShell").is_ok()
}

// Independent MS-SHLLINK StringData check: not the writer's COM reader.
#[cfg(windows)]
fn assert_link_payload(bytes: &[u8], expected_args: &str, expected_workdir: &Path) {
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let u16_at = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
    let flags = u32_at(0x14);
    assert_eq!(u32_at(0x3c), 1, "Shell link must use SW_SHOWNORMAL");
    assert_eq!(flags & 0xb0, 0xb0, "Unicode, working directory and arguments required");
    let mut at = 76;
    if flags & 1 != 0 {
        at += 2 + usize::from(u16_at(at)); // LinkTargetIDList
    }
    if flags & 2 != 0 {
        let size = u32_at(at) as usize; // LinkInfoSize includes this field.
        assert!(size >= 0x1c);
        at += size;
    }
    for flag in [4, 8, 16, 32, 64] {
        if flags & flag == 0 {
            continue;
        }
        let len = usize::from(u16_at(at)) * 2;
        at += 2;
        let (pairs, remainder) = bytes[at..at + len].as_chunks::<2>();
        assert!(remainder.is_empty());
        let units: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        let value = String::from_utf16(&units).unwrap();
        if flag == 16 {
            assert!(same_path(Path::new(&value), expected_workdir));
        } else if flag == 32 {
            assert_eq!(value, expected_args);
        }
        at += len;
    }
}

#[cfg(windows)]
#[test]
fn shortcut_creation_retries_only_one_clean_timeout() {
    let fx = Fixture::new("retry-lnk");
    let staged = fx.base.join("stage.lnk");
    let dest = fx.base.join("dest.lnk");
    for succeeds in [true, false] {
        let mut calls = 0;
        let result = create_with_retry(
            || {
                calls += 1;
                if calls == 2 && succeeds {
                    Ok(ScriptOutcome::Completed)
                } else {
                    Ok(ScriptOutcome::TimedOut)
                }
            },
            || Ok(()),
            &staged,
            &dest,
        );
        assert_eq!(calls, 2);
        assert_eq!(result.is_ok(), succeeds);
    }
    let failed = create_with_retry(
        || Err("启动失败".into()),
        || panic!("非超时错误不应重试"),
        &staged,
        &dest,
    );
    assert_eq!(failed.unwrap_err(), "启动失败");
}

#[cfg(windows)]
#[test]
fn shortcut_timeout_preserves_partial_output_and_rejects_changed_dirs() {
    let fx = Fixture::new("retry-guard");
    let staged = fx.base.join("stage.lnk");
    let dest = fx.base.join("dest.lnk");
    for output in [None, Some(&staged), Some(&dest)] {
        let mut calls = 0;
        let result = create_with_retry(
            || {
                calls += 1;
                if let Some(path) = output {
                    std::fs::write(path, b"partial").unwrap();
                }
                Ok(ScriptOutcome::TimedOut)
            },
            || output.map(|_| ()).ok_or_else(|| "目录已替换".to_string()),
            &staged,
            &dest,
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);
        if let Some(path) = output {
            assert_eq!(std::fs::read(path).unwrap(), b"partial");
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[cfg(windows)]
#[test]
fn write_shortcut_creates_unicode_lnk_reads_back_and_never_overwrites() {
    let mut fx = Fixture::new("write-lnk");
    fx.cfg.accounts.push(crate::settings::Account {
        kind: "microsoft".into(),
        name: "fixture".into(),
        access_token: "SECRET_ACCESS_TOKEN".into(),
        refresh_token: "SECRET_REFRESH_TOKEN".into(),
        ..crate::settings::Account::offline("fixture")
    });
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let token = target.encode_token().unwrap();
    let expected_args = format!("--launch-instance {token}");
    // Exercise all native Save/Load and JSON paths with a Unicode parent, not
    // only the final filename on an English-locale CI runner.
    let parent = fx.base.join("快捷方式 目录");
    std::fs::create_dir(&parent).unwrap();
    let dest = parent.join("快捷方式 测试.lnk");

    write_shortcut(&target, &dest).unwrap();
    assert!(dest.is_file());
    let leftovers: Vec<String> = std::fs::read_dir(&parent)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".glaze-g15-"))
        .collect();
    assert!(leftovers.is_empty(), "不应遗留临时快捷方式：{leftovers:?}");

    let bytes = std::fs::read(&dest).unwrap();
    assert_eq!(bytes.get(0..4), Some(&[0x4C, 0, 0, 0][..]));
    assert_eq!(bytes.get(4..20), Some(&LNK_CLSID[..]));
    for secret in ["SECRET_ACCESS_TOKEN", "SECRET_REFRESH_TOKEN"] {
        assert!(!bytes.windows(secret.len()).any(|part| part == secret.as_bytes()));
        let utf16: Vec<u8> = secret.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(!bytes.windows(utf16.len()).any(|part| part == utf16.as_slice()));
    }
    let exe = std::env::current_exe().unwrap();
    assert_link_payload(&bytes, &expected_args, exe.parent().unwrap());

    // Read the final published file explicitly using native Unicode COM, in
    // addition to the independent binary payload/ShowCommand assertions above.
    let dest = normalize_abs_lexical(&dest).unwrap();
    assert!(dest.is_file());
    let out = normalize_abs_lexical(&parent.join("回读结果.json")).unwrap();
    let envs = [
        ("GLAZE_G15_SHORTCUT_OP", std::ffi::OsStr::new("read")),
        ("GLAZE_G15_SHORTCUT_READ_LNK", dest.as_os_str()),
        ("GLAZE_G15_SHORTCUT_READ_OUT", out.as_os_str()),
    ];
    assert!(
        run_powershell(SHORTCUT_SCRIPT, &envs),
        "读取已发布 .lnk 失败"
    );
    let text = std::fs::read_to_string(&out).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let target_path = Path::new(value["target"].as_str().unwrap());
    assert!(same_path(target_path, &exe), "{}", value["target"]);
    assert_eq!(value["arguments"].as_str(), Some(expected_args.as_str()));
    let workdir = Path::new(value["workdir"].as_str().unwrap());
    assert!(same_path(workdir, exe.parent().unwrap()), "{}", value["workdir"]);

    let parsed = parse_args(vec![
        OsString::from("Glaze.exe"),
        OsString::from("--launch-instance"),
        OsString::from(token),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(parsed, target);

    // 已存在的目标绝不能被覆盖或改写。
    let before = std::fs::read(&dest).unwrap();
    assert!(write_shortcut(&target, &dest).is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), before);

    let existing = parent.join("已有快捷方式.lnk");
    std::fs::write(&existing, b"keep-me").unwrap();
    assert!(write_shortcut(&target, &existing).is_err());
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
}

#[cfg(windows)]
#[test]
fn write_shortcut_rejects_invalid_destinations() {
    let fx = Fixture::new("write-invalid");
    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();

    assert!(write_shortcut(&target, &fx.base.join("not-a-shortcut.txt")).is_err());
    assert!(write_shortcut(&target, Path::new("relative.lnk")).is_err());
    assert!(write_shortcut(&target, &fx.base.join("missing").join("x.lnk")).is_err());
    assert!(write_shortcut(&target, &fx.base.join(".lnk")).is_err());

    let dir_dest = fx.base.join("folder.lnk");
    std::fs::create_dir(&dir_dest).unwrap();
    assert!(write_shortcut(&target, &dir_dest).is_err());
    assert!(dir_dest.is_dir());
}

#[test]
fn registered_relative_root_uses_launcher_base_and_bad_config_fails_closed() {
    let fx = Fixture::new("registered-relative");
    assert_eq!(registered_game_root_at(&fx.base, " 游戏 根目录 "), fx.root);
    assert_eq!(registered_game_root_at(&fx.base, &fx.root.to_string_lossy()), fx.root);

    let target = ShortcutTarget::capture(&fx.cfg, &fx.root, VERSION).unwrap();
    let mut cfg = fx.cfg.clone();
    cfg.load_error = Some("synthetic invalid configuration".into());
    assert!(ShortcutTarget::capture(&cfg, &fx.root, VERSION).is_err());
    assert!(target.resolve(&cfg).is_err());
    assert!(target.verify_selected(&cfg, &fx.root, VERSION).is_err());
}
