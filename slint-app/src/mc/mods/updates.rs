//! G06：Mod 更新检查与实例级锁定。
//!
//! 首版只认 Modrinth 精确 SHA-1 反查：只读 JAR 与元数据，不下载、不改动任何
//! Mod 文件。锁文件固定保存在 `versions/<id>/glaze/mod-locks.json`（schema 1），
//! 即使实例共享 mods 目录也各自持有锁。

use crate::mc::export;
use crate::modrinth;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::ModEntry;

const SCHEMA: u32 = 1;
const LOOKUP_BATCH: usize = 200;
const PROJECT_CONCURRENCY: usize = 4;
const LOCK_DIR: &str = "glaze";
const LOCK_FILE: &str = "mod-locks.json";
const UNKNOWN_NOT_FOUND: &str = "Modrinth未收录，来源未知";

/// 锁定项集合，元素为 `lock_key` 生成的键。
pub type Locks = BTreeSet<String>;

#[derive(Clone, Debug)]
pub struct Input {
    pub path: PathBuf,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub project_id: Option<String>,
    pub current: String,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Available { version_id: String, version: String },
    Current,
    NoCompatible,
    Unknown(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DateTime {
    secs: i64,
    nanos: u32,
}

#[derive(Clone, Debug)]
pub(super) struct Installed {
    project_id: String,
    version_id: String,
    label: String,
    hash: String,
    date: DateTime,
}

impl Installed {
    pub(super) fn project_id(&self) -> &str {
        &self.project_id
    }

    #[allow(dead_code)]
    pub(super) fn version_id(&self) -> &str {
        &self.version_id
    }
}

/// 检查更新：输入输出等长同序，重复哈希与重复项目只请求一次，项目查询限制并发。
/// 缺少 MC 版本或加载器时不发起任何宽松查询，全部返回 Unknown。
pub async fn check(ua: &str, mc: &str, loader: &str, files: Vec<Input>) -> Vec<Row> {
    if files.is_empty() {
        return Vec::new();
    }
    let mc = mc.trim();
    let loader = loader.trim();
    if mc.is_empty() || loader.is_empty() {
        let reason = match (mc.is_empty(), loader.is_empty()) {
            (true, true) => "缺少 Minecraft 版本和加载器，无法检查更新",
            (true, false) => "缺少 Minecraft 版本，无法检查更新",
            (false, true) => "缺少加载器，无法检查更新",
            (false, false) => unreachable!(),
        };
        return files
            .into_iter()
            .map(|_| Row {
                project_id: None,
                current: String::new(),
                status: Status::Unknown(reason.to_string()),
            })
            .collect();
    }

    let items: Vec<(String, PathBuf, u64)> = files
        .iter()
        .map(|f| {
            let name = f
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name, f.path.clone(), f.size)
        })
        .collect();
    let hashed = export::sha1_parallel(items).await;
    let hashes: Vec<String> = hashed
        .into_iter()
        .map(|(_, _, _, sha1)| sha1.trim().to_ascii_lowercase())
        .collect();

    let mut rows: Vec<Option<Row>> = vec![None; files.len()];
    let mut hash_indices: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, hash) in hashes.iter().enumerate() {
        if hash.is_empty() {
            rows[i] = Some(Row {
                project_id: None,
                current: String::new(),
                status: Status::Unknown("无法读取 Mod 文件计算 SHA1".to_string()),
            });
        } else {
            hash_indices.entry(hash.clone()).or_default().push(i);
        }
    }
    if hash_indices.is_empty() {
        return finish_rows(rows);
    }

    let unique: Vec<String> = hash_indices
        .keys()
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let mut found: HashMap<String, modrinth::Version> = HashMap::new();
    let mut lookup_errors: HashMap<String, String> = HashMap::new();
    for chunk in unique.chunks(LOOKUP_BATCH) {
        let result = export::lookup_batch(chunk, ua).await;
        merge_batch_result(chunk, result, &mut found, &mut lookup_errors);
    }

    let mut pending: Vec<(Vec<usize>, Installed)> = Vec::new();
    for hash in &unique {
        let indices = &hash_indices[hash];
        if let Some(err) = lookup_errors.get(hash) {
            let row = Row {
                project_id: None,
                current: String::new(),
                status: Status::Unknown(format!("Modrinth 查询失败：{err}")),
            };
            for &i in indices {
                rows[i] = Some(row.clone());
            }
            continue;
        }
        let Some(version) = found.get(hash) else {
            let row = Row {
                project_id: None,
                current: String::new(),
                status: Status::Unknown(UNKNOWN_NOT_FOUND.to_string()),
            };
            for &i in indices {
                rows[i] = Some(row.clone());
            }
            continue;
        };
        match inspect_installed(hash, version, mc, loader) {
            Ok(installed) => pending.push((indices.clone(), installed)),
            Err(row) => {
                for &i in indices {
                    rows[i] = Some(row.clone());
                }
            }
        }
    }

    let projects: BTreeSet<String> = pending
        .iter()
        .map(|(_, installed)| installed.project_id.clone())
        .collect();
    let mut project_results: HashMap<String, Result<Vec<modrinth::Version>, String>> = HashMap::new();
    if !projects.is_empty() {
        use futures_util::stream::StreamExt;
        let mut stream = futures_util::stream::iter(projects.into_iter().map(|project_id| {
            let ua = ua.to_string();
            let mc = mc.to_string();
            let loader = loader.to_string();
            async move {
                let result = modrinth::version_list(&ua, &project_id, &mc, &loader, 0).await;
                (project_id, result)
            }
        }))
        .buffer_unordered(PROJECT_CONCURRENCY);
        while let Some((project_id, result)) = stream.next().await {
            project_results.insert(project_id, result);
        }
    }

    for (indices, installed) in pending {
        let status = match project_results.get(&installed.project_id) {
            Some(Ok(list)) => pick_update(&installed, mc, loader, list),
            Some(Err(err)) => {
                Status::Unknown(format!("查询 Modrinth 项目版本失败：{err}"))
            }
            None => Status::Unknown("查询 Modrinth 项目版本失败：无结果".to_string()),
        };
        let row = Row {
            project_id: Some(installed.project_id.clone()),
            current: installed.label.clone(),
            status,
        };
        for i in indices {
            rows[i] = Some(row.clone());
        }
    }

    finish_rows(rows)
}

fn finish_rows(rows: Vec<Option<Row>>) -> Vec<Row> {
    rows.into_iter()
        .map(|row| {
            row.unwrap_or_else(|| Row {
                project_id: None,
                current: String::new(),
                status: Status::Unknown("未完成检查".to_string()),
            })
        })
        .collect()
}

fn merge_batch_result(
    chunk: &[String],
    result: Result<HashMap<String, modrinth::Version>, String>,
    found: &mut HashMap<String, modrinth::Version>,
    errors: &mut HashMap<String, String>,
) {
    match result {
        Ok(map) => {
            for (hash, version) in map {
                let hash = hash.trim().to_ascii_lowercase();
                if chunk.iter().any(|h| h == &hash) {
                    found.insert(hash, version);
                }
            }
        }
        Err(err) => {
            for hash in chunk {
                errors.insert(hash.clone(), err.clone());
            }
        }
    }
}

/// 锁键：有 Mod ID 时加类型前缀，否则退回去掉 `.disabled` 的文件名。
pub fn lock_key(entry: &ModEntry) -> String {
    let id = entry.id.trim();
    if !id.is_empty() {
        return format!("mod:{id}");
    }
    let file = entry.file.as_str();
    const SUFFIX: &str = ".disabled";
    if let Some(start) = file.len().checked_sub(SUFFIX.len()) {
        if let Some(tail) = file.get(start..) {
            if tail.eq_ignore_ascii_case(SUFFIX) {
                return file[..start].to_string();
            }
        }
    }
    file.to_string()
}

// ---------------------------------------------------------------- 来源识别与候选

fn version_label(v: &modrinth::Version) -> Option<String> {
    let number = v.version_number.trim();
    if !number.is_empty() {
        return Some(number.to_string());
    }
    let name = v.name.trim();
    if !name.is_empty() {
        return Some(name.to_string());
    }
    None
}

fn file_sha1(file: &modrinth::File) -> Option<String> {
    let raw = file.hashes.get("sha1")?.trim();
    if raw.len() != 40 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(raw.to_ascii_lowercase())
}

pub(super) fn primary_jar(v: &modrinth::Version) -> Option<&modrinth::File> {
    let file = v.files.iter().find(|f| f.primary)?;
    let name = file.filename.trim();
    if name.is_empty() || !name.to_ascii_lowercase().ends_with(".jar") {
        return None;
    }
    file_sha1(file)?;
    Some(file)
}

fn primary_jar_sha1(v: &modrinth::Version) -> Option<String> {
    let file = primary_jar(v)?;
    file_sha1(file)
}

enum HashMatch {
    Primary,
    NonPrimary,
    NoPrimaryInfo,
    NoMatch,
}

fn match_installed_hash(v: &modrinth::Version, hash_lower: &str) -> HashMatch {
    if v.files
        .iter()
        .any(|f| f.primary && file_sha1(f).as_deref() == Some(hash_lower))
    {
        return HashMatch::Primary;
    }
    if v.files
        .iter()
        .any(|f| !f.primary && file_sha1(f).as_deref() == Some(hash_lower))
    {
        return HashMatch::NonPrimary;
    }
    if !v.files.iter().any(|f| f.primary) {
        return HashMatch::NoPrimaryInfo;
    }
    HashMatch::NoMatch
}

fn supports(v: &modrinth::Version, mc: &str, loader: &str) -> bool {
    let mc = mc.trim();
    let loader = loader.trim();
    if mc.is_empty() || loader.is_empty() {
        return false;
    }
    v.game_versions.iter().any(|g| g.trim() == mc)
        && v.loaders
            .iter()
            .any(|l| l.trim().eq_ignore_ascii_case(loader))
}

pub(super) fn inspect_installed(
    hash: &str,
    v: &modrinth::Version,
    mc: &str,
    loader: &str,
) -> Result<Installed, Row> {
    let err_row = |project_id: Option<String>, current: String, reason: &str| Row {
        project_id,
        current,
        status: Status::Unknown(reason.to_string()),
    };
    let hash = hash.trim().to_ascii_lowercase();
    match match_installed_hash(v, &hash) {
        HashMatch::Primary => {}
        HashMatch::NonPrimary => {
            let project_id = v.project_id.trim();
            let pid = (!project_id.is_empty()).then(|| project_id.to_string());
            let current = version_label(v).unwrap_or_default();
            return Err(Row {
                project_id: pid,
                current,
                status: Status::Unknown("Modrinth 命中的不是该版本的主文件".to_string()),
            });
        }
        HashMatch::NoPrimaryInfo => {
            return Err(err_row(None, String::new(), "Modrinth 元数据缺少主文件信息"));
        }
        HashMatch::NoMatch => {
            return Err(err_row(None, String::new(), "Modrinth 元数据与已装文件不匹配"));
        }
    }
    let project_id = v.project_id.trim();
    if project_id.is_empty() {
        return Err(err_row(None, String::new(), "Modrinth 元数据缺少项目 ID"));
    }
    let pid = project_id.to_string();
    let version_id = v.id.trim();
    if version_id.is_empty() {
        return Err(err_row(Some(pid), String::new(), "Modrinth 元数据缺少版本 ID"));
    }
    let Some(label) = version_label(v) else {
        return Err(err_row(Some(pid), String::new(), "Modrinth 元数据缺少版本号"));
    };
    let date_text = v.date_published.trim();
    if date_text.is_empty() {
        return Err(err_row(Some(pid), label, "Modrinth 元数据缺少发布时间"));
    }
    let Some(date) = parse_rfc3339(date_text) else {
        return Err(err_row(Some(pid), label, "Modrinth 元数据的发布时间格式无效"));
    };
    if v.game_versions.is_empty() || v.loaders.is_empty() {
        return Err(err_row(
            Some(pid),
            label,
            "Modrinth 元数据缺少游戏版本或加载器信息",
        ));
    }
    if !supports(v, mc, loader) {
        return Err(Row {
            project_id: Some(pid),
            current: label,
            status: Status::NoCompatible,
        });
    }
    Ok(Installed {
        project_id: pid,
        version_id: version_id.to_string(),
        label,
        hash,
        date,
    })
}

pub(super) fn pick_update(
    installed: &Installed,
    mc: &str,
    loader: &str,
    list: &[modrinth::Version],
) -> Status {
    let mut best: Option<(DateTime, String, String)> = None;
    let mut saw_comparable = false;
    let mut uncertain: Option<String> = None;
    for v in list {
        if v.project_id.trim() != installed.project_id {
            continue;
        }
        if !v.version_type.trim().eq_ignore_ascii_case("release") {
            continue;
        }
        if !supports(v, mc, loader) {
            continue;
        }
        let version_id = v.id.trim();
        if version_id.is_empty() {
            uncertain.get_or_insert_with(|| "兼容正式版缺少版本 ID".to_string());
            continue;
        }
        let Some(label) = version_label(v) else {
            uncertain.get_or_insert_with(|| "兼容正式版缺少版本号".to_string());
            continue;
        };
        let date_text = v.date_published.trim();
        if date_text.is_empty() {
            uncertain.get_or_insert_with(|| "兼容正式版缺少发布时间".to_string());
            continue;
        }
        let Some(date) = parse_rfc3339(date_text) else {
            uncertain.get_or_insert_with(|| "兼容正式版的发布时间格式无效".to_string());
            continue;
        };
        if version_id == installed.version_id {
            saw_comparable = true;
            continue;
        }
        if date <= installed.date {
            saw_comparable = true;
            continue;
        }
        let Some(sha1) = primary_jar_sha1(v) else {
            uncertain.get_or_insert_with(|| "兼容正式版缺少有效的 JAR 主文件".to_string());
            continue;
        };
        saw_comparable = true;
        if sha1 == installed.hash {
            continue;
        }
        let better = match &best {
            None => true,
            Some((best_date, best_id, _)) => {
                date > *best_date || (date == *best_date && version_id > best_id.as_str())
            }
        };
        if better {
            best = Some((date, version_id.to_string(), label));
        }
    }
    if let Some((_, version_id, version)) = best {
        return Status::Available { version_id, version };
    }
    if let Some(reason) = uncertain {
        return Status::Unknown(reason);
    }
    if saw_comparable {
        Status::Current
    } else {
        Status::NoCompatible
    }
}

// ---------------------------------------------------------------- 时间格式

fn parse_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value * 10 + (b - b'0') as u32;
    }
    Some(value)
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 严格解析 RFC3339 时间（要求日期、时间、时区齐全，小数秒 1～9 位）。
fn parse_rfc3339(input: &str) -> Option<DateTime> {
    let s = input.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_digits(&bytes[0..4])? as i32;
    let month = parse_digits(&bytes[5..7])?;
    let day = parse_digits(&bytes[8..10])?;
    let hour = parse_digits(&bytes[11..13])?;
    let minute = parse_digits(&bytes[14..16])?;
    let second = parse_digits(&bytes[17..19])?;
    if year < 1 || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut pos = 19;
    let mut nanos = 0u32;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let digits = pos - start;
        if digits == 0 || digits > 9 {
            return None;
        }
        let mut frac = 0u32;
        for &b in &bytes[start..pos] {
            frac = frac * 10 + (b - b'0') as u32;
        }
        for _ in digits..9 {
            frac *= 10;
        }
        nanos = frac;
    }
    if pos >= bytes.len() {
        return None;
    }
    let offset_secs: i64 = match bytes[pos] {
        b'Z' | b'z' => {
            pos += 1;
            0
        }
        b'+' | b'-' => {
            let sign: i64 = if bytes[pos] == b'-' { -1 } else { 1 };
            if pos + 6 > bytes.len() || bytes[pos + 3] != b':' {
                return None;
            }
            let oh = parse_digits(&bytes[pos + 1..pos + 3])? as i64;
            let om = parse_digits(&bytes[pos + 4..pos + 6])? as i64;
            if oh > 23 || om > 59 {
                return None;
            }
            pos += 6;
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    if pos != bytes.len() {
        return None;
    }
    let days = days_from_civil(year as i64, month as i64, day as i64);
    let local = days * 86_400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64;
    Some(DateTime {
        secs: local - offset_secs,
        nanos,
    })
}

// ---------------------------------------------------------------- 锁文件

#[derive(Serialize, Deserialize)]
struct LockDoc {
    schema: u32,
    locks: Vec<String>,
}

fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn check_no_link_components(path: &Path) -> Result<(), String> {
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let mut cur = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(prefix) => {
                cur.push(prefix.as_os_str());
                continue;
            }
            std::path::Component::RootDir => {
                let mut raw = cur.as_os_str().to_os_string();
                raw.push(sep);
                cur = PathBuf::from(raw);
            }
            _ => cur.push(comp.as_os_str()),
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_link(&meta) {
                    return Err("锁定路径包含链接或联接点".to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("检查锁定路径失败：{e}")),
        }
    }
    Ok(())
}

fn checked_lock_paths(instance: &Path) -> Result<Option<(PathBuf, PathBuf)>, String> {
    match fs::symlink_metadata(instance) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Err("实例目录不是普通目录或包含链接".to_string());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("检查实例目录失败：{e}")),
    }
    check_no_link_components(instance)?;
    let dir = instance.join(LOCK_DIR);
    let file = dir.join(LOCK_FILE);
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Err("锁定目录不是普通目录或包含链接".to_string());
            }
            match fs::symlink_metadata(&file) {
                Ok(meta) => {
                    if is_link(&meta) || !meta.is_file() {
                        return Err("锁定文件不是普通文件或包含链接".to_string());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("检查锁定文件失败：{e}")),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("检查锁定目录失败：{e}")),
    }
    Ok(Some((dir, file)))
}

fn parse_locks(text: &str) -> Result<Locks, String> {
    let doc: LockDoc = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if doc.schema != SCHEMA {
        return Err(format!("不支持的 schema：{}", doc.schema));
    }
    let mut locks = Locks::new();
    for key in doc.locks {
        if key.trim().is_empty() {
            return Err("锁定项为空".to_string());
        }
        locks.insert(key);
    }
    Ok(locks)
}

fn read_locks_file(path: &Path) -> Result<Option<Locks>, String> {
    match fs::read_to_string(path) {
        Ok(text) => parse_locks(&text)
            .map(Some)
            .map_err(|e| format!("锁定文件损坏：{e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("读取锁定文件失败：{e}")),
    }
}

/// 读取实例锁及锁定文件原始内容，供批量更新比较锁定状态是否在预览后被改写。
pub(super) fn lock_snapshot(instance: &Path) -> Result<(Locks, Option<Vec<u8>>), String> {
    let Some((_, file)) = checked_lock_paths(instance)? else {
        return Ok((Locks::new(), None));
    };
    match fs::read(&file) {
        Ok(raw) => {
            let text = std::str::from_utf8(&raw).map_err(|e| format!("读取锁定文件失败：{e}"))?;
            let locks = parse_locks(text).map_err(|e| format!("锁定文件损坏：{e}"))?;
            Ok((locks, Some(raw)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Locks::new(), None)),
        Err(e) => Err(format!("读取锁定文件失败：{e}")),
    }
}

/// 读取实例锁。锁定文件不存在时返回空集合，不创建任何目录或文件。
pub fn load_locks(instance: &Path) -> Result<Locks, String> {
    let Some((_, file)) = checked_lock_paths(instance)? else {
        return Ok(Locks::new());
    };
    Ok(read_locks_file(&file)?.unwrap_or_default())
}

/// 显式保存实例锁：先写临时文件再原子替换；损坏的现有记录不会被覆盖，
/// 任一步失败都保留原记录并清理临时文件。
pub fn save_locks(instance: &Path, locks: &Locks) -> Result<(), String> {
    let Some((dir, file)) = checked_lock_paths(instance)? else {
        return Err("实例目录不存在".to_string());
    };
    let _ = read_locks_file(&file)?;
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("创建锁定目录失败：{e}")),
    }
    let Some((_, current_file)) = checked_lock_paths(instance)? else {
        return Err("实例目录不存在".to_string());
    };
    if current_file != file {
        return Err("锁定文件路径异常".to_string());
    }
    let doc = LockDoc {
        schema: SCHEMA,
        locks: locks.iter().cloned().collect(),
    };
    let text =
        serde_json::to_string_pretty(&doc).map_err(|e| format!("序列化锁定文件失败：{e}"))?;
    let tmp = dir.join(format!(".{LOCK_FILE}.tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("创建临时文件失败：{e}"))?;
        f.write_all(text.as_bytes())
            .map_err(|e| format!("写入临时文件失败：{e}"))?;
        f.sync_all()
            .map_err(|e| format!("同步临时文件失败：{e}"))?;
        drop(f);
        let Some((_, recheck)) = checked_lock_paths(instance)? else {
            return Err("实例目录不存在".to_string());
        };
        if recheck != file {
            return Err("锁定文件路径异常".to_string());
        }
        let _ = read_locks_file(&file)?;
        fs::rename(&tmp, &file).map_err(|e| format!("替换锁定文件失败：{e}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modrinth as mr;
    use crate::net;

    fn sha(tag: &str) -> String {
        format!("{:040x}", tag.as_bytes().iter().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(*b as u64)))
    }

    fn file(name: &str, hash: &str, primary: bool) -> mr::File {
        let mut hashes = HashMap::new();
        hashes.insert("sha1".to_string(), hash.to_string());
        mr::File {
            url: format!("https://cdn.modrinth.com/{name}"),
            filename: name.to_string(),
            size: 1024,
            hashes,
            primary,
        }
    }

    // Test fixture mirrors independent upstream version fields.
    #[allow(clippy::too_many_arguments)]
    fn version(
        project: &str,
        id: &str,
        number: &str,
        vtype: &str,
        date: &str,
        mc: &[&str],
        loaders: &[&str],
        files: Vec<mr::File>,
    ) -> mr::Version {
        mr::Version {
            id: id.to_string(),
            project_id: project.to_string(),
            name: number.to_string(),
            version_number: number.to_string(),
            version_type: vtype.to_string(),
            date_published: date.to_string(),
            game_versions: mc.iter().map(|s| s.to_string()).collect(),
            loaders: loaders.iter().map(|s| s.to_string()).collect(),
            files,
            dependencies: Vec::new(),
        }
    }

    fn installed_version(hash: &str) -> mr::Version {
        version(
            "P",
            "v1",
            "1.0.0",
            "release",
            "2025-01-01T00:00:00Z",
            &["1.21.1"],
            &["fabric"],
            vec![file("mod-1.jar", hash, true)],
        )
    }

    #[test]
    fn parse_rfc3339_is_strict_and_orders_time() {
        let a = parse_rfc3339("2025-01-01T00:00:00Z").unwrap();
        let b = parse_rfc3339("2025-01-01T00:00:00.5Z").unwrap();
        let c = parse_rfc3339("2025-01-01T08:00:00+08:00").unwrap();
        assert_eq!(a, c);
        assert!(b > a);
        assert!(parse_rfc3339("2025-01-01T00:00:00").is_none());
        assert!(parse_rfc3339("2025-13-01T00:00:00Z").is_none());
        assert!(parse_rfc3339("2024-02-30T00:00:00Z").is_none());
        assert!(parse_rfc3339("2025-01-01T00:00:00.Z").is_none());
        assert!(parse_rfc3339("2025-01-01T00:00:00Z extra").is_none());
        assert!(parse_rfc3339("").is_none());
    }

    #[test]
    fn inspect_distinguishes_missing_metadata_non_primary_and_incompatible() {
        let h = sha("installed");
        let good = installed_version(&h);
        let inst = inspect_installed(&h, &good, "1.21.1", "fabric").unwrap();
        assert_eq!(inst.project_id, "P");
        assert_eq!(inst.label, "1.0.0");

        let wrong_mc = inspect_installed(&h, &good, "1.20.1", "fabric").unwrap_err();
        assert_eq!(wrong_mc.status, Status::NoCompatible);
        let wrong_loader = inspect_installed(&h, &good, "1.21.1", "forge").unwrap_err();
        assert_eq!(wrong_loader.status, Status::NoCompatible);

        let mut bad = good.clone();
        bad.project_id.clear();
        assert!(matches!(
            inspect_installed(&h, &bad, "1.21.1", "fabric").unwrap_err().status,
            Status::Unknown(_)
        ));

        let mut bad = good.clone();
        bad.date_published.clear();
        let row = inspect_installed(&h, &bad, "1.21.1", "fabric").unwrap_err();
        assert!(matches!(row.status, Status::Unknown(ref r) if r.contains("发布时间")));

        let mut bad = good.clone();
        bad.date_published = "not-a-date".into();
        let row = inspect_installed(&h, &bad, "1.21.1", "fabric").unwrap_err();
        assert!(matches!(row.status, Status::Unknown(ref r) if r.contains("格式")));

        // 命中非主文件：拒绝把该版本当作已装主文件
        let mut bad = good.clone();
        bad.files = vec![file("mod-1.jar", &h, false), file("other.jar", &sha("other"), true)];
        let row = inspect_installed(&h, &bad, "1.21.1", "fabric").unwrap_err();
        assert!(matches!(row.status, Status::Unknown(ref r) if r.contains("主文件")));

        // 版本里没有匹配哈希的文件：不得回传远端项目与版本
        let mut bad = good.clone();
        bad.files = vec![file("mod-1.jar", &sha("other"), true)];
        let row = inspect_installed(&h, &bad, "1.21.1", "fabric").unwrap_err();
        assert!(row.project_id.is_none());
        assert!(row.current.is_empty());
        assert!(matches!(row.status, Status::Unknown(ref r) if r.contains("不匹配")));

        let mut bad = good.clone();
        bad.files.clear();
        let row = inspect_installed(&h, &bad, "1.21.1", "fabric").unwrap_err();
        assert!(row.project_id.is_none());
        assert!(row.current.is_empty());
        assert!(matches!(row.status, Status::Unknown(ref r) if r.contains("主文件")));
    }

    #[test]
    fn pick_update_filters_and_picks_newest_valid_release() {
        let h = sha("installed");
        let installed = inspect_installed(&h, &installed_version(&h), "1.21.1", "fabric").unwrap();
        let candidates = vec![
            // 乱序：真正最新放中间
            version("P", "v3", "3.0.0", "release", "2025-03-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-3.jar", &sha("h3"), true)]),
            version("P", "v4", "4.0.0", "release", "2025-04-01T00:00:00.500Z", &["1.21.1"], &["fabric"],
                vec![file("mod-4.jar", &sha("h4"), true)]),
            version("P", "v4b", "4.0.1", "release", "2025-04-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-4b.jar", &sha("h4b"), true)]),
            // 必须全部被过滤
            version("Other", "v9", "9.0.0", "release", "2025-09-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-9.jar", &sha("h9"), true)]),
            version("P", "v8", "8.0.0", "release", "2025-08-01T00:00:00Z", &["1.20.1"], &["fabric"],
                vec![file("mod-8.jar", &sha("h8"), true)]),
            version("P", "v7", "7.0.0", "release", "2025-07-01T00:00:00Z", &["1.21.1"], &["forge"],
                vec![file("mod-7.jar", &sha("h7"), true)]),
            version("P", "v6", "6.0.0", "beta", "2025-06-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-6.jar", &sha("h6"), true)]),
            version("P", "v1", "1.1.0", "release", "2025-05-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-1b.jar", &sha("h1b"), true)]),
            version("P", "v5", "5.0.0", "release", "2025-05-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-5.jar", &h, true)]),
            version("P", "v2", "2.0.0", "release", "2024-12-31T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-2.jar", &sha("h2"), true)]),
            version("P", "v2b", "2.0.1", "release", "2025-01-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-2b.jar", &sha("h2b"), true)]),
            version("P", "v2c", "2.0.2", "release", "", &["1.21.1"], &["fabric"],
                vec![file("mod-2c.jar", &sha("h2c"), true)]),
            version("P", "v2d", "2.0.3", "release", "2025-13-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-2d.jar", &sha("h2d"), true)]),
            version("P", "v2e", "2.0.4", "release", "2025-02-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-2e.zip", &sha("h2e"), true)]),
            version("P", "v2f", "2.0.5", "release", "2025-02-02T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-2f.jar", &sha("h2f"), false)]),
        ];
        let status = pick_update(&installed, "1.21.1", "fabric", &candidates);
        assert_eq!(
            status,
            Status::Available {
                version_id: "v4".to_string(),
                version: "4.0.0".to_string()
            }
        );

        // 空列表与只有不兼容/非正式版：没有兼容正式候选
        assert_eq!(
            pick_update(&installed, "1.21.1", "fabric", &[]),
            Status::NoCompatible
        );
        let only_bad = vec![
            version("P", "v8", "8.0.0", "release", "2025-08-01T00:00:00Z", &["1.20.1"], &["fabric"],
                vec![file("mod-8.jar", &sha("h8"), true)]),
            version("P", "v7", "7.0.0", "beta", "2025-07-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-7.jar", &sha("h7"), true)]),
        ];
        assert_eq!(
            pick_update(&installed, "1.21.1", "fabric", &only_bad),
            Status::NoCompatible
        );

        // 有兼容正式版但发布时间缺失/无效：无法比较，不能误报 Current
        let missing_date = vec![
            version("P", "v5", "5.0.0", "release", "", &["1.21.1"], &["fabric"],
                vec![file("mod-5.jar", &sha("h5"), true)]),
        ];
        let status = pick_update(&installed, "1.21.1", "fabric", &missing_date);
        assert!(matches!(status, Status::Unknown(ref r) if r.contains("发布时间")));
        let bad_date = vec![
            version("P", "v5", "5.0.0", "release", "2025-99-01T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-5.jar", &sha("h5"), true)]),
        ];
        let status = pick_update(&installed, "1.21.1", "fabric", &bad_date);
        assert!(matches!(status, Status::Unknown(ref r) if r.contains("格式")));

        // 有可比较的兼容正式版（同版或更旧）且无新版才是 Current，不降级
        let same_or_older = vec![
            installed_version(&h),
            version("P", "v2", "2.0.0", "release", "2024-12-31T00:00:00Z", &["1.21.1"], &["fabric"],
                vec![file("mod-2.jar", &sha("h2"), true)]),
        ];
        assert_eq!(
            pick_update(&installed, "1.21.1", "fabric", &same_or_older),
            Status::Current
        );
    }

    #[test]
    fn merge_batch_result_isolates_failed_batches_and_filters_unknown_hashes() {
        let mut found = HashMap::new();
        let mut errors = HashMap::new();
        let mut ok = HashMap::new();
        ok.insert("HASH_A".to_string(), installed_version(&sha("a")));
        ok.insert("unexpected".to_string(), installed_version(&sha("x")));
        merge_batch_result(
            &["hash_a".to_string(), "hash_b".to_string()],
            Ok(ok),
            &mut found,
            &mut errors,
        );
        assert!(found.contains_key("hash_a"));
        assert!(!found.contains_key("hash_b"));
        assert!(!found.contains_key("unexpected"));

        merge_batch_result(
            &["hash_b".to_string(), "hash_c".to_string()],
            Err("network down".to_string()),
            &mut found,
            &mut errors,
        );
        assert!(!found.contains_key("hash_b"));
        assert!(errors.get("hash_b").is_some_and(|e| e == "network down"));
        assert!(errors.get("hash_c").is_some_and(|e| e == "network down"));
        assert!(!errors.contains_key("hash_a"));
    }

    #[test]
    fn lock_key_uses_id_prefix_or_disabled_stripped_filename() {
        let entry = ModEntry {
            id: "sodium".into(),
            file: "sodium-fabric-0.6.jar.disabled".into(),
            ..Default::default()
        };
        assert_eq!(lock_key(&entry), "mod:sodium");
        let renamed = ModEntry {
            id: "sodium".into(),
            file: "renamed.jar".into(),
            ..Default::default()
        };
        assert_eq!(lock_key(&entry), lock_key(&renamed));

        let fallback = ModEntry {
            id: "  ".into(),
            file: "手工 Mod.jar.disabled".into(),
            ..Default::default()
        };
        assert_eq!(lock_key(&fallback), "手工 Mod.jar");
        let enabled = ModEntry {
            id: String::new(),
            file: "手工 Mod.jar".into(),
            ..Default::default()
        };
        assert_eq!(lock_key(&fallback), lock_key(&enabled));
    }

    #[test]
    fn locks_roundtrip_damaged_and_isolated_per_instance() {
        let root = crate::util::temp_test_dir("mods-updates-locks");
        let a = root.join("versions/A");
        let b = root.join("versions/B");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();

        assert!(load_locks(&a).unwrap().is_empty());
        assert!(!a.join("glaze/mod-locks.json").exists(), "读取不应创建锁文件");

        let mut ta = Locks::new();
        ta.insert("mod:sodium".to_string());
        ta.insert("manual.jar".to_string());
        save_locks(&a, &ta).unwrap();
        assert_eq!(load_locks(&a).unwrap(), ta);
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(a.join("glaze/mod-locks.json")).unwrap()).unwrap();
        assert_eq!(raw["schema"], 1);
        assert_eq!(raw["locks"][0], "manual.jar");

        let mut tb = Locks::new();
        tb.insert("mod:lithium".to_string());
        save_locks(&b, &tb).unwrap();
        assert_eq!(load_locks(&a).unwrap(), ta);
        assert_eq!(load_locks(&b).unwrap(), tb);

        // 覆盖为新的锁定集合
        let mut ta2 = Locks::new();
        ta2.insert("mod:iris".to_string());
        save_locks(&a, &ta2).unwrap();
        assert_eq!(load_locks(&a).unwrap(), ta2);

        // 损坏文件不得被静默读取或覆盖
        let damaged = a.join("glaze/mod-locks.json");
        let bad = b"{not json";
        fs::write(&damaged, bad).unwrap();
        assert!(load_locks(&a).is_err());
        assert!(save_locks(&a, &ta).is_err());
        assert_eq!(fs::read(&damaged).unwrap(), bad);
        assert_eq!(load_locks(&b).unwrap(), tb);

        fs::write(&damaged, br#"{"schema":2,"locks":[]}"#).unwrap();
        assert!(load_locks(&a).is_err());
        assert!(save_locks(&a, &ta).is_err());
        assert!(fs::read_to_string(&damaged).unwrap().contains("\"schema\":2"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn locks_reject_links() {
        let root = crate::util::temp_test_dir("mods-updates-links");
        let instance = root.join("instance");
        let outside = root.join("outside");
        fs::create_dir_all(&instance).unwrap();
        fs::create_dir_all(&outside).unwrap();

        #[cfg(windows)]
        {
            let link = instance.join("glaze");
            let status = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:GLAZE_TEST_LINK -Target $env:GLAZE_TEST_TARGET | Out-Null",
                ])
                .env("GLAZE_TEST_LINK", &link)
                .env("GLAZE_TEST_TARGET", &outside)
                .status()
                .expect("创建测试联接点");
            assert!(status.success(), "创建测试联接点失败：{link:?}");
            assert!(load_locks(&instance).is_err());
            let mut locks = Locks::new();
            locks.insert("mod:x".to_string());
            assert!(save_locks(&instance, &locks).is_err());
            assert!(!outside.join("mod-locks.json").exists());
            fs::remove_dir(&link).unwrap();
        }
        #[cfg(unix)]
        {
            let link = instance.join("glaze");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(load_locks(&instance).is_err());
            let mut locks = Locks::new();
            locks.insert("mod:x".to_string());
            assert!(save_locks(&instance, &locks).is_err());
            assert!(!outside.join("mod-locks.json").exists());
            fs::remove_file(&link).unwrap();
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sha1_parallel_preserves_order_and_isolates_unreadable_files() {
        let root = crate::util::temp_test_dir("mods-updates-sha1");
        let a = root.join("a.jar");
        let b = root.join("b.jar");
        let missing = root.join("missing.jar");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"beta").unwrap();
        let modified = fs::metadata(&a).unwrap().modified().unwrap();
        let items = vec![
            ("b.jar".to_string(), b.clone(), 4),
            ("missing.jar".to_string(), missing, 0),
            ("a.jar".to_string(), a.clone(), 5),
        ];
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = rt.block_on(export::sha1_parallel(items));
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].0, "b.jar");
        assert_eq!(out[1].0, "missing.jar");
        assert_eq!(out[2].0, "a.jar");
        assert_eq!(out[0].3, net::sha1_of(&b).unwrap());
        assert!(out[1].3.is_empty());
        assert_eq!(out[2].3, net::sha1_of(&a).unwrap());
        // 只读：文件名、内容与 mtime 不变
        assert_eq!(fs::read(&a).unwrap(), b"alpha");
        assert_eq!(fs::metadata(&a).unwrap().modified().unwrap(), modified);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn check_missing_meta_or_all_unreadable_is_offline_and_read_only() {
        let root = crate::util::temp_test_dir("mods-updates-check-offline");
        let instance = root.join("versions/Pack");
        let mods = instance.join("mods");
        fs::create_dir_all(&mods).unwrap();
        let jar = mods.join("a.jar");
        fs::write(&jar, b"payload").unwrap();
        let before = fs::metadata(&jar).unwrap().modified().unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let files = vec![Input {
            path: jar.clone(),
            size: 7,
        }];
        let rows = rt.block_on(check("ua", "", "fabric", files.clone()));
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].status, Status::Unknown(_)));
        assert!(rows[0].project_id.is_none());
        let rows = rt.block_on(check("ua", "1.21.1", " ", files));
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].status, Status::Unknown(_)));

        // 全部无法计算哈希时不发起网络请求，逐项返回失败且保持输入顺序
        let rows = rt.block_on(check(
            "ua",
            "1.21.1",
            "fabric",
            vec![
                Input {
                    path: root.join("missing-1.jar"),
                    size: 0,
                },
                Input {
                    path: root.join("missing-2.jar"),
                    size: 0,
                },
            ],
        ));
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| matches!(r.status, Status::Unknown(_))));

        assert_eq!(fs::read(&jar).unwrap(), b"payload");
        assert_eq!(fs::metadata(&jar).unwrap().modified().unwrap(), before);
        assert_eq!(fs::read_dir(&mods).unwrap().count(), 1);
        assert!(!instance.join("glaze/mod-locks.json").exists());
        assert!(rt.block_on(check("ua", "1.21.1", "fabric", Vec::new())).is_empty());
        let _ = fs::remove_dir_all(root);
    }
}
