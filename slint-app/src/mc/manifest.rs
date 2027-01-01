//! 安装清单：记录一个实例是怎么来的、装了哪些文件
//!
//! 只登记 libraries 与客户端 jar（`files[]`），assets 只记索引名与数量。
//! 路径一律相对游戏根保存，换目录/换根都不影响。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::paths;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ManifestFile {
    /// 相对游戏根的路径，统一用 /
    pub path: String,
    pub sha1: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct LoaderInfo {
    /// forge / neoforge / fabric / quilt / optifine
    pub kind: String,
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct InstallManifest {
    pub schema: u32,
    /// vanilla | loader | modpack | unknown
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderInfo>,
    /// 版本 json 里的原始 id（自定义命名时与目录名不同）
    pub base_id: String,
    pub mc_version: String,
    /// UTC，形如 2026-11-30T14:06:04Z
    pub installed_at: String,
    pub asset_index: String,
    pub asset_count: usize,
    /// source = modpack 时记下包名与包版本
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pack_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pack_version: String,
    pub files: Vec<ManifestFile>,
}

pub fn path(id: &str) -> PathBuf {
    paths::versions_dir().join(id).join("glaze").join("install.json")
}

pub fn load(id: &str) -> Option<InstallManifest> {
    load_checked(id).ok().flatten()
}

/// 只允许确实缺失的清单使用旧实例的默认值。
pub(crate) fn load_checked(id: &str) -> Result<Option<InstallManifest>, String> {
    crate::mc::install::validate_name(id).map_err(|e| format!("版本 {id}：{e}"))?;
    read_manifest(&path(id))
}

fn read_manifest(file: &Path) -> Result<Option<InstallManifest>, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("读取安装清单失败 {}：{e}", file.display())),
    };
    serde_json::from_str(&text).map(Some)
        .map_err(|e| format!("解析安装清单失败 {}：{e}", file.display()))
}

pub fn write(id: &str, m: &InstallManifest) -> Result<(), String> {
    crate::mc::install::validate_name(id).map_err(|e| format!("版本 {id}：{e}"))?;
    let file = path(id);
    let glaze = file
        .parent()
        .ok_or_else(|| "安装清单路径无效".to_string())?;
    match std::fs::symlink_metadata(glaze) {
        Ok(meta)
            if super::install::resource_target::is_reparse(&meta) || !meta.is_dir() =>
        {
            return Err("实例清单目录不是普通目录，已拒绝写入".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(glaze).map_err(|e| e.to_string())?;
        }
        Err(e) => return Err(e.to_string()),
    }
    let text = serde_json::to_string_pretty(m).map_err(|e| e.to_string())?;
    super::install::safe_fs::write_atomic(&file, text.as_bytes())
        .map_err(|e| format!("写入安装清单失败 {}：{e}", file.display()))
}

/// 绝对路径 → 相对游戏根、带 / 的路径
pub fn rel_path(p: &Path) -> String {
    p.strip_prefix(paths::game_dir())
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| p.to_string_lossy().replace('\\', "/"))
}

pub fn now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant 的 days → (y, m, d)
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_manifest_distinguishes_missing_unreadable_and_invalid() {
        let dir = crate::util::temp_test_dir("checked-manifest");
        let file = dir.join("install.json");
        assert!(read_manifest(&file).unwrap().is_none());
        assert!(read_manifest(&dir).is_err());
        std::fs::write(&file, b"{").unwrap();
        assert!(read_manifest(&file).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"{");
        std::fs::write(&file, br#"{"schema":1,"pack_name":"demo"}"#).unwrap();
        assert_eq!(read_manifest(&file).unwrap().unwrap().pack_name, "demo");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn atomic_replace_failure_keeps_manifest_and_cleans_temp() {
        use std::os::windows::fs::OpenOptionsExt;
        use crate::mc::install::safe_fs::write_atomic;
        let dir = crate::util::temp_test_dir("locked-manifest");
        let file = dir.join("install.json");
        write_atomic(&file, b"old").unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        assert!(write_atomic(&file, b"new").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(lock);
        write_atomic(&file, b"new").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn epoch_converts_to_iso() {
        // 2026-11-30T00:00:00Z
        let days = 20787i64;
        let (y, m, d) = civil_from_days(days);
        assert_eq!((y, m, d), (2026, 11, 30));
    }

    #[test]
    fn manifest_roundtrip_json() {
        let m = InstallManifest {
            schema: 1,
            source: "vanilla".into(),
            base_id: "1.20.1".into(),
            mc_version: "1.20.1".into(),
            installed_at: "2026-11-30T14:06:04Z".into(),
            asset_index: "5".into(),
            asset_count: 3631,
            files: vec![ManifestFile {
                path: "libraries/a/b/1/b-1.jar".into(),
                sha1: "abc".into(),
                size: 1024,
            }],
            ..Default::default()
        };
        let text = serde_json::to_string(&m).unwrap();
        assert!(!text.contains("\"loader\""));
        let back: InstallManifest = serde_json::from_str(&text).unwrap();
        assert_eq!(back.files.len(), 1);
        assert_eq!(back.asset_count, 3631);
    }
}

