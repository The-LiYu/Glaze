//! G13：实例累计游玩时长（本地独立账本）。
//!
//! 账本固定在启动器根目录的 `playtime.json`，只记录
//! `<游戏根身份>/<版本目录身份>/<创建时间>` → 毫秒累计值。
//! 实例身份取自目录句柄的 Windows 卷序列号、文件索引与创建时间，
//! 因此同一实例共享/隔离启动统计一致，改名继承，克隆与同名重建独立。
//! 所有读写失败都只返回错误并保护已有账本，不影响游戏进程与退出事件。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, UNIX_EPOCH};

use super::cloning::{self, DirErr, FsErr};
use crate::paths;

const LEDGER_SCHEMA: u32 = 1;
const MAX_LEDGER_BYTES: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_KEY_BYTES: usize = 128;

#[derive(Serialize, Deserialize)]
struct Ledger {
    schema: u32,
    totals_ms: BTreeMap<String, u64>,
}

static LEDGER_LOCK: Mutex<()> = Mutex::new(());

fn lock_ledger() -> MutexGuard<'static, ()> {
    LEDGER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn ledger_path() -> PathBuf {
    paths::root().join("playtime.json")
}

fn map_dir_err(err: DirErr) -> String {
    match err {
        DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
    }
}

fn format_key(root_id: (u64, u64), version_id: (u64, u64), creation_ns: u128) -> String {
    let (root_volume, root_index) = root_id;
    let (version_volume, version_index) = version_id;
    format!("{root_volume:x}-{root_index:x}/{version_volume:x}-{version_index:x}/{creation_ns}")
}

fn valid_key(key: &str) -> bool {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return false;
    }
    let mut parts = key.split('/');
    let (Some(root), Some(version), Some(created), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [root, version, created].iter().all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
    })
}

fn creation_time_ns(handle: &File) -> Result<u128, String> {
    let meta = handle
        .metadata()
        .map_err(|e| format!("读取实例目录信息失败：{e}"))?;
    let created = meta
        .created()
        .map_err(|e| format!("读取实例目录创建时间失败：{e}"))?;
    created
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .map_err(|e| format!("实例目录创建时间无效：{e}"))
}

/// 版本目录必须位于 `<游戏根>/versions/<实例名>`；逐级核对并拒绝链接/联接点。
fn instance_key(version_dir: &Path) -> Result<String, String> {
    if version_dir.file_name().is_none() {
        return Err(format!("实例目录路径无效：{}", version_dir.display()));
    }
    let versions_dir = version_dir
        .parent()
        .ok_or_else(|| format!("实例目录缺少 versions 父目录：{}", version_dir.display()))?;
    let root_dir = versions_dir
        .parent()
        .ok_or_else(|| format!("实例目录缺少游戏根目录：{}", version_dir.display()))?;
    let is_versions = versions_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("versions"));
    if !is_versions {
        return Err(format!(
            "实例目录不在 versions 目录下：{}",
            version_dir.display()
        ));
    }
    let (version_handle, version_id, _) =
        cloning::open_plain_dir(version_dir, "实例目录").map_err(map_dir_err)?;
    // 显式打开中间两级，拒绝把 versions / 根目录做成链接或联接点。
    cloning::open_plain_dir(versions_dir, "版本目录").map_err(map_dir_err)?;
    let (_, root_id, _) = cloning::open_plain_dir(root_dir, "游戏根目录").map_err(map_dir_err)?;
    let creation_ns = creation_time_ns(&version_handle)?;
    Ok(format_key(root_id, version_id, creation_ns))
}

fn ensure_plain_parent_dir(ledger: &Path) -> Result<PathBuf, DirErr> {
    let parent = ledger
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| DirErr::Other("游玩时长账本路径无效：缺少所在目录".into()))?;
    cloning::open_plain_dir(parent, "游玩时长目录")?;
    Ok(parent.to_path_buf())
}

fn read_ledger_at(ledger: &Path) -> Result<BTreeMap<String, u64>, String> {
    match ensure_plain_parent_dir(ledger) {
        Ok(_) => {}
        // 父目录不存在等价于账本不存在
        Err(DirErr::Gone(_)) => return Ok(BTreeMap::new()),
        Err(err) => return Err(map_dir_err(err)),
    }
    let (file, len) = match cloning::open_plain_file(ledger, "游玩时长账本") {
        Ok(v) => v,
        Err(FsErr::Missing(_)) => return Ok(BTreeMap::new()),
        Err(FsErr::Link(m)) | Err(FsErr::Other(m)) => return Err(m),
        Err(FsErr::Cancelled) => return Err("读取游玩时长账本已取消".into()),
    };
    if len > MAX_LEDGER_BYTES as u64 {
        return Err(format!("游玩时长账本过大：{len} 字节"));
    }
    let mut buf = Vec::new();
    let mut limited = file.take((MAX_LEDGER_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取游玩时长账本失败：{e}"))?;
    if buf.len() > MAX_LEDGER_BYTES {
        return Err("游玩时长账本过大".into());
    }
    let ledger: Ledger =
        serde_json::from_slice(&buf).map_err(|e| format!("游玩时长账本损坏：{e}"))?;
    if ledger.schema != LEDGER_SCHEMA {
        return Err(format!("不支持的游玩时长账本 schema：{}", ledger.schema));
    }
    if ledger.totals_ms.len() > MAX_ENTRIES {
        return Err("游玩时长账本条目过多".into());
    }
    for key in ledger.totals_ms.keys() {
        if !valid_key(key) {
            return Err("游玩时长账本包含无效条目标识".into());
        }
    }
    Ok(ledger.totals_ms)
}

fn check_ledger_destination(ledger: &Path) -> Result<(), String> {
    match fs::symlink_metadata(ledger) {
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                return Err("游玩时长账本是符号链接或联接点，已拒绝".into());
            }
            if !meta.file_type().is_file() {
                return Err("游玩时长账本路径不是普通文件，已拒绝".into());
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("检查游玩时长账本失败：{e}")),
    }
}

fn default_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

fn write_ledger_at(
    ledger: &Path,
    totals: &BTreeMap<String, u64>,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let parent = ensure_plain_parent_dir(ledger).map_err(map_dir_err)?;
    check_ledger_destination(ledger)?;
    let body = Ledger {
        schema: LEDGER_SCHEMA,
        totals_ms: totals.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&body)
        .map_err(|e| format!("序列化游玩时长账本失败：{e}"))?;
    if bytes.len() > MAX_LEDGER_BYTES {
        return Err("游玩时长账本过大".into());
    }
    let file_name = ledger
        .file_name()
        .ok_or_else(|| "游玩时长账本路径无效".to_string())?;
    let mut tmp_name = OsString::from(file_name);
    tmp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let tmp = parent.join(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("创建游玩时长账本临时文件失败：{e}"))?;
    let write_result = match file.write_all(&bytes) {
        Ok(()) => file.sync_all(),
        Err(e) => Err(e),
    };
    drop(file);
    let check = if write_result.is_ok() {
        check_ledger_destination(ledger)
    } else {
        Ok(())
    };
    let result = match (write_result, check) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(msg)) => {
            let _ = fs::remove_file(&tmp);
            return Err(msg);
        }
        (Ok(()), Ok(())) => rename(&tmp, ledger),
    };
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("写入游玩时长账本失败：{e}"))
}

fn record_ms_unlocked(
    ledger: &Path,
    key: &str,
    delta_ms: u64,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    if !valid_key(key) {
        return Err("游玩时长条目标识无效".into());
    }
    let mut totals = read_ledger_at(ledger)?;
    if !totals.contains_key(key) && totals.len() >= MAX_ENTRIES {
        return Err("游玩时长账本条目已达上限".into());
    }
    let next = totals
        .get(key)
        .copied()
        .unwrap_or(0)
        .saturating_add(delta_ms);
    totals.insert(key.to_string(), next);
    write_ledger_at(ledger, &totals, rename)
}

#[allow(dead_code)]
fn total_ms_at(ledger: &Path, version_dir: &Path) -> Result<u64, String> {
    let key = instance_key(version_dir)?;
    let _guard = lock_ledger();
    let totals = read_ledger_at(ledger)?;
    Ok(totals.get(&key).copied().unwrap_or(0))
}

/// 启动前固定实例身份与账本路径；失败只应跳过统计，不能影响启动。
pub(crate) struct Pinned {
    ledger: PathBuf,
    key: String,
}

impl Pinned {
    pub(crate) fn start(self, started: Instant) -> Session {
        Session {
            ledger: self.ledger,
            key: self.key,
            started,
        }
    }
}

fn pin_at(ledger: &Path, version_dir: &Path) -> Result<Pinned, String> {
    Ok(Pinned {
        ledger: ledger.to_path_buf(),
        key: instance_key(version_dir)?,
    })
}

/// 在启动前固定 `<游戏根>/versions/<版本名>` 的身份，与版本隔离开关无关。
pub(crate) fn pin(version_dir: &Path) -> Result<Pinned, String> {
    pin_at(&ledger_path(), version_dir)
}

/// 某实例已保存的累计游玩毫秒数；账本不存在视为 0。
#[allow(dead_code)] // 冻结接口，由首页只读展示接入
pub(crate) fn total_ms(version_dir: &Path) -> Result<u64, String> {
    total_ms_at(&ledger_path(), version_dir)
}

/// 一次游戏进程会话；不实现 Clone，只能在成功 wait 后消费一次。
pub(crate) struct Session {
    ledger: PathBuf,
    key: String,
    started: Instant,
}

impl Session {
    #[allow(dead_code)] // 冻结接口；launch 走启动前 pin + start 以固定身份
    pub(crate) fn begin(version_dir: &Path, started: Instant) -> Result<Self, String> {
        Ok(pin(version_dir)?.start(started))
    }

    pub(crate) fn finish(self, ended: Instant) -> Result<(), String> {
        let elapsed_ms = u64::try_from(ended.saturating_duration_since(self.started).as_millis())
            .unwrap_or(u64::MAX);
        let _guard = lock_ledger();
        let mut rename = default_rename;
        record_ms_unlocked(&self.ledger, &self.key, elapsed_ms, &mut rename)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Fixture {
        base: PathBuf,
        game_root: PathBuf,
        ledger: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let base = crate::util::temp_test_dir(&format!("playtime-{tag}"));
            let game_root = base.join("game");
            fs::create_dir_all(game_root.join("versions")).unwrap();
            let ledger_dir = base.join("state");
            fs::create_dir_all(&ledger_dir).unwrap();
            Self {
                ledger: ledger_dir.join("playtime.json"),
                base,
                game_root,
            }
        }

        fn instance(&self, name: &str) -> PathBuf {
            let dir = self.game_root.join("versions").join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn other_root_instance(&self, root_name: &str, name: &str) -> PathBuf {
            let dir = self.base.join(root_name).join("versions").join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn begin_at(ledger: &Path, version_dir: &Path, started: Instant) -> Result<Session, String> {
        Ok(pin_at(ledger, version_dir)?.start(started))
    }

    fn settle(ledger: &Path, version_dir: &Path, ms: u64) {
        let t0 = Instant::now();
        let session = begin_at(ledger, version_dir, t0).unwrap();
        session.finish(t0 + Duration::from_millis(ms)).unwrap();
    }

    #[test]
    fn missing_ledger_is_zero_and_sessions_accumulate_injected_time() {
        let fx = Fixture::new("accumulate");
        let version = fx.instance("demo");
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), 0);

        settle(&fx.ledger, &version, 1234);
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), 1234);

        settle(&fx.ledger, &version, 500);
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), 1734);

        let raw = fs::read_to_string(&fx.ledger).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["schema"], 1);
        let key = instance_key(&version).unwrap();
        assert_eq!(
            value["totals_ms"].get(key.as_str()).and_then(|v| v.as_u64()),
            Some(1734)
        );
    }

    #[test]
    fn abandoned_or_failed_session_does_not_change_totals() {
        let fx = Fixture::new("abandoned");
        let version = fx.instance("demo");

        let missing = fx.game_root.join("versions").join("missing");
        assert!(begin_at(&fx.ledger, &missing, Instant::now()).is_err());
        assert!(!fx.ledger.exists());

        let t0 = Instant::now();
        {
            let _abandoned = begin_at(&fx.ledger, &version, t0).unwrap();
        }
        assert!(!fx.ledger.exists());
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), 0);
    }

    #[test]
    fn rename_inherits_clone_is_independent_and_new_same_name_does_not_inherit() {
        let fx = Fixture::new("identity");
        let orig = fx.instance("orig");
        settle(&fx.ledger, &orig, 1000);
        assert_eq!(total_ms_at(&fx.ledger, &orig).unwrap(), 1000);

        let renamed = fx.game_root.join("versions").join("renamed");
        fs::rename(&orig, &renamed).unwrap();
        assert_eq!(total_ms_at(&fx.ledger, &renamed).unwrap(), 1000);
        settle(&fx.ledger, &renamed, 500);
        assert_eq!(total_ms_at(&fx.ledger, &renamed).unwrap(), 1500);

        let recreated = fx.instance("orig");
        assert_eq!(total_ms_at(&fx.ledger, &recreated).unwrap(), 0);
        settle(&fx.ledger, &recreated, 200);
        assert_eq!(total_ms_at(&fx.ledger, &recreated).unwrap(), 200);
        assert_eq!(total_ms_at(&fx.ledger, &renamed).unwrap(), 1500);

        let clone = fx.instance("clone");
        assert_eq!(total_ms_at(&fx.ledger, &clone).unwrap(), 0);
        settle(&fx.ledger, &clone, 300);
        assert_eq!(total_ms_at(&fx.ledger, &clone).unwrap(), 300);
        assert_eq!(total_ms_at(&fx.ledger, &recreated).unwrap(), 200);

        // 删除后路径不可再解析，但账本中旧记录仍保留
        let clone_key = instance_key(&clone).unwrap();
        fs::remove_dir_all(&clone).unwrap();
        assert!(total_ms_at(&fx.ledger, &clone).is_err());
        let raw = fs::read_to_string(&fx.ledger).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            value["totals_ms"]
                .get(clone_key.as_str())
                .and_then(|v| v.as_u64()),
            Some(300)
        );

        // 删除后用同名目录重建：不继承旧累计
        let reuse = fx.instance("reuse");
        settle(&fx.ledger, &reuse, 100);
        let old_key = instance_key(&reuse).unwrap();
        fs::remove_dir_all(&reuse).unwrap();
        // 跨过文件系统创建时间时钟粒度
        std::thread::sleep(Duration::from_millis(50));
        let rebuilt = fx.instance("reuse");
        assert_ne!(instance_key(&rebuilt).unwrap(), old_key);
        assert_eq!(total_ms_at(&fx.ledger, &rebuilt).unwrap(), 0);
    }

    #[test]
    fn different_roots_with_same_instance_name_are_separate() {
        let fx = Fixture::new("roots");
        let first = fx.instance("same");
        let second = fx.other_root_instance("second-root", "same");
        settle(&fx.ledger, &first, 400);
        settle(&fx.ledger, &second, 900);
        assert_eq!(total_ms_at(&fx.ledger, &first).unwrap(), 400);
        assert_eq!(total_ms_at(&fx.ledger, &second).unwrap(), 900);
    }

    #[test]
    fn unsafe_instance_paths_are_rejected() {
        let fx = Fixture::new("unsafe-paths");
        let not_versions = fx.game_root.join("not-versions").join("demo");
        fs::create_dir_all(&not_versions).unwrap();
        assert!(total_ms_at(&fx.ledger, &not_versions).is_err());
        assert!(begin_at(&fx.ledger, &not_versions, Instant::now()).is_err());

        let file_instead = fx.game_root.join("versions").join("plain-file");
        fs::write(&file_instead, b"x").unwrap();
        assert!(total_ms_at(&fx.ledger, &file_instead).is_err());

        // 账本路径是目录：拒绝读写且保留目录
        let version = fx.instance("demo");
        fs::create_dir_all(&fx.ledger).unwrap();
        assert!(total_ms_at(&fx.ledger, &version).is_err());
        let t0 = Instant::now();
        let session = begin_at(&fx.ledger, &version, t0).unwrap();
        assert!(session.finish(t0 + Duration::from_millis(10)).is_err());
        assert!(fx.ledger.is_dir());
    }

    #[test]
    fn corrupt_or_unknown_schema_ledger_is_not_overwritten() {
        let fx = Fixture::new("corrupt");
        let version = fx.instance("demo");

        for body in [
            "broken json".to_string(),
            r#"{"schema":2,"totals_ms":{}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"bad key":1}}"#.to_string(),
        ] {
            fs::write(&fx.ledger, body.as_bytes()).unwrap();
            assert!(total_ms_at(&fx.ledger, &version).is_err());
            let t0 = Instant::now();
            let session = begin_at(&fx.ledger, &version, t0).unwrap();
            assert!(session.finish(t0 + Duration::from_millis(100)).is_err());
            assert_eq!(fs::read(&fx.ledger).unwrap(), body.as_bytes());
            let leftovers: Vec<_> = fs::read_dir(fx.ledger.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(leftovers.len(), 1, "不应残留临时文件");
        }
    }

    #[test]
    fn oversized_ledger_and_entry_limit_are_enforced() {
        let fx = Fixture::new("limits");
        let version = fx.instance("demo");

        let oversized = vec![b' '; MAX_LEDGER_BYTES + 1];
        fs::write(&fx.ledger, &oversized).unwrap();
        assert!(total_ms_at(&fx.ledger, &version).is_err());
        let t0 = Instant::now();
        let session = begin_at(&fx.ledger, &version, t0).unwrap();
        assert!(session.finish(t0 + Duration::from_millis(1)).is_err());
        assert_eq!(fs::read(&fx.ledger).unwrap(), oversized);

        let mut totals = BTreeMap::new();
        for i in 1..=MAX_ENTRIES {
            totals.insert(format!("{i:x}-0/1-0/{i}"), i as u64);
        }
        let full = Ledger {
            schema: LEDGER_SCHEMA,
            totals_ms: totals,
        };
        fs::write(&fx.ledger, serde_json::to_vec(&full).unwrap()).unwrap();
        let before = fs::read(&fx.ledger).unwrap();
        let key = instance_key(&version).unwrap();
        assert!(!full.totals_ms.contains_key(&key));
        let _guard = lock_ledger();
        let mut rename = default_rename;
        assert!(record_ms_unlocked(&fx.ledger, &key, 10, &mut rename).is_err());
        drop(_guard);
        assert_eq!(fs::read(&fx.ledger).unwrap(), before);
    }

    #[test]
    fn saturation_and_atomic_replace_failure_preserve_old_ledger() {
        let fx = Fixture::new("saturate");
        let version = fx.instance("demo");
        let key = instance_key(&version).unwrap();
        let mut totals = BTreeMap::new();
        totals.insert(key.clone(), u64::MAX - 5);
        fs::write(
            &fx.ledger,
            serde_json::to_vec(&Ledger {
                schema: LEDGER_SCHEMA,
                totals_ms: totals,
            })
            .unwrap(),
        )
        .unwrap();
        settle(&fx.ledger, &version, 100);
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), u64::MAX);

        let before = fs::read(&fx.ledger).unwrap();
        let mut fail_rename = |_from: &Path, _to: &Path| -> std::io::Result<()> {
            Err(std::io::Error::other("simulated rename failure"))
        };
        let _guard = lock_ledger();
        let result = record_ms_unlocked(&fx.ledger, &key, 500, &mut fail_rename);
        assert!(result.is_err());
        drop(_guard);
        assert_eq!(fs::read(&fx.ledger).unwrap(), before);
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), u64::MAX);
        let entries: Vec<_> = fs::read_dir(fx.ledger.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "失败替换后应清理临时文件");
    }

    #[test]
    fn concurrent_settlements_are_serialized_without_lost_updates() {
        let fx = Fixture::new("concurrent");
        let version = fx.instance("demo");
        let mut handles = Vec::new();
        for _ in 0..8 {
            let ledger = fx.ledger.clone();
            let version = version.clone();
            handles.push(std::thread::spawn(move || {
                let t0 = Instant::now();
                let session = begin_at(&ledger, &version, t0).unwrap();
                session.finish(t0 + Duration::from_millis(250)).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), 2000);
    }
}
