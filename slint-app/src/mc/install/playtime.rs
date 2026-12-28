//! G13：实例累计游玩时长（本地独立账本）。
//!
//! 账本固定在启动器根目录的 `playtime.json`，只记录
//! `<游戏根身份>/<版本目录身份>/<创建时间>` → 毫秒累计值。
//! 实例身份取自目录句柄的 Windows 卷序列号、文件索引与创建时间，
//! 因此同一实例共享/隔离启动统计一致，改名继承，克隆与同名重建独立。
//! 所有读写失败都只返回错误并保护已有账本，不影响游戏进程与退出事件。

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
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

#[derive(Serialize)]
struct Ledger {
    schema: u32,
    totals_ms: BTreeMap<String, u64>,
}

/// 条目表：拒绝重复键，避免 `BTreeMap` 静默合并同名条目。
struct TotalsMap(BTreeMap<String, u64>);

impl<'de> Deserialize<'de> for TotalsMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct TotalsVisitor;

        impl<'de> Visitor<'de> for TotalsVisitor {
            type Value = TotalsMap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("游玩时长账本条目对象")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut totals = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, u64>()? {
                    if !valid_key(&key) {
                        return Err(de::Error::custom("游玩时长账本包含无效条目标识"));
                    }
                    if totals.insert(key, value).is_some() {
                        return Err(de::Error::custom("游玩时长账本包含重复条目标识"));
                    }
                }
                Ok(TotalsMap(totals))
            }
        }

        deserializer.deserialize_map(TotalsVisitor)
    }
}

/// 账本对象：严格解析，拒绝重复字段与未知字段。
impl<'de> Deserialize<'de> for Ledger {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LedgerVisitor;

        impl<'de> Visitor<'de> for LedgerVisitor {
            type Value = Ledger;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("游玩时长账本对象")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut schema: Option<u32> = None;
                let mut totals_ms: Option<BTreeMap<String, u64>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "schema" => {
                            if schema.is_some() {
                                return Err(de::Error::duplicate_field("schema"));
                            }
                            schema = Some(map.next_value()?);
                        }
                        "totals_ms" => {
                            if totals_ms.is_some() {
                                return Err(de::Error::duplicate_field("totals_ms"));
                            }
                            totals_ms = Some(map.next_value::<TotalsMap>()?.0);
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["schema", "totals_ms"],
                            ));
                        }
                    }
                }
                let schema = schema.ok_or_else(|| de::Error::missing_field("schema"))?;
                let totals_ms = totals_ms.ok_or_else(|| de::Error::missing_field("totals_ms"))?;
                Ok(Ledger { schema, totals_ms })
            }
        }

        deserializer.deserialize_struct("Ledger", &["schema", "totals_ms"], LedgerVisitor)
    }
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

fn parse_hex_u64(part: &str) -> Option<u64> {
    if part.is_empty()
        || part.len() > 16
        || (part.len() > 1 && part.starts_with('0'))
        || !part
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return None;
    }
    let value = u64::from_str_radix(part, 16).ok()?;
    (format!("{value:x}") == part).then_some(value)
}

fn parse_dir_id(part: &str) -> Option<(u64, u64)> {
    let (volume, index) = part.split_once('-')?;
    Some((parse_hex_u64(volume)?, parse_hex_u64(index)?))
}

fn parse_creation_ns(part: &str) -> Option<u128> {
    if part.is_empty()
        || (part.len() > 1 && part.starts_with('0'))
        || !part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let value = part.parse::<u128>().ok()?;
    (value.to_string() == part).then_some(value)
}

/// 只接受 `format_key` 能生成的规范身份字符串：小写无前导零十六进制与十进制创建时间。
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
    parse_dir_id(root).is_some()
        && parse_dir_id(version).is_some()
        && parse_creation_ns(created).is_some()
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

/// 在已打开的同一句柄上确认是普通单链接文件，拒绝 reparse 与硬链接。
fn verify_ledger_handle(file: &File, what: &str) -> Result<(u64, u64), String> {
    let meta = file
        .metadata()
        .map_err(|e| format!("读取{what}信息失败：{e}"))?;
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(format!("{what}是符号链接或联接点，已拒绝"));
    }
    if !meta.file_type().is_file() {
        return Err(format!("{what}路径不是普通文件，已拒绝"));
    }
    let (id, links) =
        cloning::file_identity_links(file).map_err(|e| format!("读取{what}身份失败：{e}"))?;
    if links != 1 {
        return Err(format!("{what}存在硬链接（链接数 {links}），已拒绝"));
    }
    Ok((id.volume, id.index))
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
    verify_ledger_handle(&file, "游玩时长账本")?;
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

/// 替换前在目标句柄上核对 reparse / 单链接，返回目标身份（不存在为 None）。
fn check_ledger_destination(ledger: &Path) -> Result<Option<(u64, u64)>, String> {
    match cloning::open_plain_file(ledger, "游玩时长账本") {
        Ok((file, _)) => verify_ledger_handle(&file, "游玩时长账本").map(Some),
        Err(FsErr::Missing(_)) => Ok(None),
        Err(FsErr::Link(m)) | Err(FsErr::Other(m)) => Err(m),
        Err(FsErr::Cancelled) => Err("检查游玩时长账本已取消".into()),
    }
}

fn default_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

fn write_and_sync_ledger_temp(file: &mut File, bytes: &[u8]) -> Result<(), String> {
    file.write_all(bytes)
        .map_err(|e| format!("写入游玩时长账本临时文件失败：{e}"))?;
    file.sync_all()
        .map_err(|e| format!("同步游玩时长账本临时文件失败：{e}"))?;
    verify_ledger_handle(file, "游玩时长账本临时文件").map(|_| ())
}

fn write_ledger_at(
    ledger: &Path,
    totals: &BTreeMap<String, u64>,
    rename: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let parent = ensure_plain_parent_dir(ledger).map_err(map_dir_err)?;
    let dest_id = check_ledger_destination(ledger)?;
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
    let write_result = write_and_sync_ledger_temp(&mut file, &bytes);
    drop(file);
    if let Err(msg) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(msg);
    }
    let check = check_ledger_destination(ledger).and_then(|id| {
        if id != dest_id {
            Err("游玩时长账本在写入期间被替换，已拒绝覆盖".to_string())
        } else {
            Ok(())
        }
    });
    if let Err(msg) = check {
        let _ = fs::remove_file(&tmp);
        return Err(msg);
    }
    let result = rename(&tmp, ledger);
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
    fn strict_identity_format_rejects_non_canonical_keys() {
        assert!(valid_key("a-0/1-0/10"));
        assert!(valid_key("0-0/0-0/0"));
        assert!(valid_key("ffffffffffffffff-1/2-3/340282366920938463463374607431768211455"));

        for key in [
            "",
            "a/b/c",
            "1-2/3-4",
            "1-2/3-4/5/6",
            "1-2/3/5",
            "-2/3-4/5",
            "1-/3-4/5",
            "1--2/3-4/5",
            "01-2/3-4/5",
            "A-2/3-4/5",
            "1-2/3-4/05",
            "1-2/3-4/-5",
            "1-2/3-4/+5",
            "1-2/3-4/5.0",
            "1-2/3-4/abc",
            "g-2/3-4/5",
            "1-2/3-4/340282366920938463463374607431768211456",
        ] {
            assert!(!valid_key(key), "非法身份不应通过：{key}");
        }
    }

    #[test]
    fn malformed_or_duplicate_ledger_is_rejected_and_old_file_kept() {
        let fx = Fixture::new("strict-json");
        let version = fx.instance("demo");
        let bodies = [
            "broken json".to_string(),
            r#"{"schema":2,"totals_ms":{}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"bad key":1}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"a/b/c":1}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/05":1}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"A-2/3-4/5":1}}"#.to_string(),
            r#"{"schema":1,"schema":1,"totals_ms":{}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{},"totals_ms":{}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/5":1,"1-2/3-4/5":2}}"#.to_string(),
            "{\"schema\":1,\"totals_ms\":{\"1-2/3-4/5\":1,\"\\u0031-2/3-4/5\":2}}".to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/5":-1}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/5":1.5}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/5":"1"}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/5":null}}"#.to_string(),
            r#"{"schema":1,"totals_ms":{"1-2/3-4/5":18446744073709551616}}"#.to_string(),
            r#"{"schema":1,"totals_ms":[]}"#.to_string(),
            r#"{"schema":1,"totals_ms":null}"#.to_string(),
            r#"{"schema":1}"#.to_string(),
            r#"{"schema":1,"totals_ms":{},"extra":1}"#.to_string(),
            r#"{"schema":1,"totals_ms":{}} {}"#.to_string(),
            r#"{"schema":"1","totals_ms":{}}"#.to_string(),
        ];
        for body in bodies {
            fs::write(&fx.ledger, body.as_bytes()).unwrap();
            assert!(total_ms_at(&fx.ledger, &version).is_err(), "应拒绝：{body}");
            let t0 = Instant::now();
            let session = begin_at(&fx.ledger, &version, t0).unwrap();
            assert!(
                session.finish(t0 + Duration::from_millis(100)).is_err(),
                "应拒绝写入：{body}"
            );
            assert_eq!(fs::read(&fx.ledger).unwrap(), body.as_bytes());
            let leftovers: Vec<_> = fs::read_dir(fx.ledger.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(leftovers.len(), 1, "不应残留临时文件：{body}");
        }
    }

    #[test]
    fn hardlinked_ledger_is_rejected_for_read_and_replacement() {
        let fx = Fixture::new("hardlink");
        let version = fx.instance("demo");
        settle(&fx.ledger, &version, 500);
        let before = fs::read(&fx.ledger).unwrap();
        let alias = fx.base.join("alias.json");
        fs::hard_link(&fx.ledger, &alias).unwrap();

        assert!(total_ms_at(&fx.ledger, &version).is_err());
        let t0 = Instant::now();
        let session = begin_at(&fx.ledger, &version, t0).unwrap();
        assert!(session.finish(t0 + Duration::from_millis(100)).is_err());
        let mut rename = default_rename;
        assert!(write_ledger_at(&fx.ledger, &BTreeMap::new(), &mut rename).is_err());
        assert_eq!(fs::read(&fx.ledger).unwrap(), before);
        assert_eq!(fs::read(&alias).unwrap(), before);
        let leftovers: Vec<_> = fs::read_dir(fx.ledger.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "不应残留临时文件");

        fs::remove_file(&alias).unwrap();
        settle(&fx.ledger, &version, 100);
        assert_eq!(total_ms_at(&fx.ledger, &version).unwrap(), 600);
    }

    #[cfg(windows)]
    #[test]
    fn reparse_ledger_is_rejected_without_touching_outside_target() {
        let fx = Fixture::new("reparse");
        let version = fx.instance("demo");
        let outside = fx.base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&fx.ledger)
            .arg(&outside)
            .output()
            .expect("创建目录联接");
        assert!(
            output.status.success(),
            "创建目录联接失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let read_rejected = total_ms_at(&fx.ledger, &version).is_err();
        let t0 = Instant::now();
        let session = begin_at(&fx.ledger, &version, t0).unwrap();
        let write_rejected = session.finish(t0 + Duration::from_millis(10)).is_err();
        let mut rename = default_rename;
        let direct_rejected = write_ledger_at(&fx.ledger, &BTreeMap::new(), &mut rename).is_err();
        let outside_empty = fs::read_dir(&outside).unwrap().next().is_none();
        let _ = fs::remove_dir(&fx.ledger);

        assert!(read_rejected);
        assert!(write_rejected);
        assert!(direct_rejected);
        assert!(outside_empty, "外部目录不应被写入");
    }

    #[cfg(not(windows))]
    #[test]
    fn symlink_ledger_is_rejected_without_touching_target() {
        let fx = Fixture::new("symlink");
        let version = fx.instance("demo");
        let target = fx.base.join("target.json");
        fs::write(&target, b"untouched").unwrap();
        std::os::unix::fs::symlink(&target, &fx.ledger).unwrap();

        assert!(total_ms_at(&fx.ledger, &version).is_err());
        let t0 = Instant::now();
        let session = begin_at(&fx.ledger, &version, t0).unwrap();
        assert!(session.finish(t0 + Duration::from_millis(10)).is_err());
        let mut rename = default_rename;
        assert!(write_ledger_at(&fx.ledger, &BTreeMap::new(), &mut rename).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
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
