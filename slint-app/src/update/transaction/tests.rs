use super::*;
use std::fs;

fn fixture(tag: &str) -> (PathBuf, Staged) {
    let dir = crate::util::temp_test_dir(tag);
    let cur = dir.join("Glaze.exe");
    fs::write(&cur, b"original").unwrap();
    let staged = Staged::write(&dir.join("staged"), &mut &b"verified"[..]).unwrap();
    (cur, staged)
}

fn successful_update(tag: &str) -> (PathBuf, String, PathBuf) {
    let (cur, staged) = fixture(tag);
    fs::write(cur.with_extension("exe.old"), b"user").unwrap();
    let mut raw = None;
    replace(&cur, staged, |exe, value| {
        assert_eq!(fs::read(exe).unwrap(), b"verified");
        raw = Some(value);
        Ok(())
    })
    .unwrap();
    let raw = raw.unwrap();
    let receipt: Receipt = serde_json::from_str(&raw).unwrap();
    let backup = backup_path(&cur, &receipt.nonce);
    assert_eq!(fs::read(&backup).unwrap(), b"original");
    (cur, raw, backup)
}

#[test]
fn confirmed_update_only_removes_its_own_backup() {
    let (cur, raw, backup) = successful_update("update-confirm");
    assert!(cleanup(&cur, "{").is_err());
    assert!(backup.exists());
    cleanup(&cur, &raw).unwrap();
    assert!(!backup.exists());
    assert_eq!(fs::read(cur.with_extension("exe.old")).unwrap(), b"user");
    assert_eq!(fs::read(&cur).unwrap(), b"verified");
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}

#[test]
fn unconfirmed_or_replaced_files_preserve_backup() {
    let (cur, raw, backup) = successful_update("update-replaced");
    fs::write(&cur, b"changed").unwrap();
    assert!(cleanup(&cur, &raw).is_err());
    fs::write(&cur, b"verified").unwrap();
    fs::rename(&backup, backup.with_extension("saved")).unwrap();
    fs::write(&backup, b"original").unwrap();
    assert!(cleanup(&cur, &raw).is_err());
    assert_eq!(fs::read(&backup).unwrap(), b"original");
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}

#[test]
fn restart_failure_restores_original() {
    let (cur, staged) = fixture("update-restart");
    let result = replace(&cur, staged, |_, _| Err("重启失败".into())).unwrap_err();
    assert!(result.contains("已还原旧版本"), "{result}");
    assert_eq!(fs::read(&cur).unwrap(), b"original");
    assert_eq!(fs::read_dir(cur.parent().unwrap()).unwrap().count(), 1);
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}

#[test]
fn rollback_failure_reports_backup_and_preserves_other_files() {
    let (cur, staged) = fixture("update-rollback");
    let path = staged.path.clone();
    let mut backup = PathBuf::new();
    let error = replace(&cur, staged, |exe, raw| {
        backup = backup_path(exe, &serde_json::from_str::<Receipt>(&raw).unwrap().nonce);
        fs::write(&path, b"other").unwrap();
        Err("重启失败".into())
    })
    .unwrap_err();
    assert!(
        error.contains("还原失败") && !error.contains("已还原"),
        "{error}"
    );
    assert!(error.contains(&backup.display().to_string()));
    assert_eq!(fs::read(&backup).unwrap(), b"original");
    assert_eq!(fs::read(&path).unwrap(), b"other");
    assert_eq!(fs::read(&cur).unwrap(), b"verified");
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}

#[test]
fn invalid_stage_fails_before_moving_current_exe() {
    let (cur, staged) = fixture("update-invalid");
    let path = staged.path.clone();
    assert!(Staged::write(&path, &mut &b"other"[..]).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"verified");
    fs::write(&path, b"modified").unwrap();
    assert!(replace(&cur, staged, |_, _| panic!("不可启动")).is_err());
    assert!(!path.exists());
    assert!(Staged::write(&path, &mut std::io::empty()).is_err());
    assert!(!path.exists());
    assert_eq!(fs::read(&cur).unwrap(), b"original");
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}

#[cfg(windows)]
#[test]
fn running_test_copy_can_roll_back() {
    let exe = std::env::current_exe().unwrap();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Temp");
    if let Some(copy) = std::env::var_os("GLAZE_TEST_RUNNING_COPY") {
        assert_eq!(exe.canonicalize().unwrap(), PathBuf::from(copy));
        assert!(exe
            .canonicalize()
            .unwrap()
            .starts_with(dir.canonicalize().unwrap()));
        assert_eq!(exe.file_name().unwrap(), "r1-running-copy.exe");
        let staged = Staged::write(&exe.with_extension("new"), &mut &b"fixture"[..]).unwrap();
        let error = replace(&exe, staged, |_, _| Err("模拟重启失败".into())).unwrap_err();
        assert!(error.contains("已还原旧版本"), "{error}");
        return;
    }
    let root = crate::util::temp_test_dir("update-running");
    let copy = root.join("r1-running-copy.exe");
    fs::copy(&exe, &copy).unwrap();
    let copy = copy.canonicalize().unwrap();
    let status = std::process::Command::new(&copy)
        .args([
            "--exact",
            "update::transaction::tests::running_test_copy_can_roll_back",
        ])
        .env("GLAZE_TEST_RUNNING_COPY", &copy)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        sha256_of_file(&exe).unwrap(),
        sha256_of_file(&copy).unwrap()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn staging_checks_exact_size_and_cleans_partial_files() {
    let dir = crate::util::temp_test_dir("update-length");
    let path = dir.join("stage");
    for size in [0, 2, 4, MAX_UPDATE_EXE + 1] {
        assert!(Staged::write_exact(&path, &mut &b"abc"[..], size).is_err());
        assert!(!path.exists());
    }
    let staged = Staged::write_exact(&path, &mut &b"abc"[..], 3).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"abc");
    drop(staged);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn interrupted_staging_keeps_original() {
    let (cur, staged) = fixture("update-interrupted");
    let path = staged.path.clone();
    drop(staged);
    struct Interrupted;
    impl Read for Interrupted {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("模拟暂存中断"))
        }
    }
    let mut source = (&b"partial"[..]).chain(Interrupted);
    assert!(Staged::write(&path, &mut source).is_err());
    assert!(!path.exists());
    assert_eq!(fs::read(&cur).unwrap(), b"original");
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}

#[cfg(windows)]
#[test]
fn locked_executable_is_never_overwritten() {
    use std::os::windows::fs::OpenOptionsExt;
    let (cur, staged) = fixture("update-locked");
    let lock = File::options().read(true).share_mode(1).open(&cur).unwrap();
    assert!(replace(&cur, staged, |_, _| panic!("不可启动")).is_err());
    drop(lock);
    assert_eq!(fs::read(&cur).unwrap(), b"original");
    fs::remove_dir_all(cur.parent().unwrap()).unwrap();
}
