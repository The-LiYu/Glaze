//! 实例级配置：每个版本可以覆盖全局的启动设置，未覆盖的项一律跟随全局

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::paths;
use crate::settings::Settings;

/// 只记录“被覆盖”的字段；字段为 None 表示跟随全局
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct InstanceSettings {
    pub schema: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_memory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub optimize_jvm: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jvm_args: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fullscreen: Option<bool>,
}

impl InstanceSettings {
    fn is_empty(&self) -> bool {
        self.memory_mb.is_none()
            && self.auto_memory.is_none()
            && self.optimize_jvm.is_none()
            && self.jvm_args.is_none()
            && self.java_path.is_none()
            && self.width.is_none()
            && self.height.is_none()
            && self.fullscreen.is_none()
    }
}

pub fn config_path(id: &str) -> PathBuf {
    paths::versions_dir().join(id).join("glaze").join("config.json")
}

fn is_reparse(meta: &std::fs::Metadata) -> bool {
    crate::mc::install::resource_target::is_reparse(meta)
}

pub fn load(id: &str) -> InstanceSettings {
    if crate::mc::install::validate_name(id).is_err() {
        return InstanceSettings::default();
    }
    let path = config_path(id);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return InstanceSettings::default();
    };
    if is_reparse(&meta) || !meta.is_file() {
        return InstanceSettings::default();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<InstanceSettings>(&t).ok())
        .unwrap_or_default()
}

/// 保存覆盖项；全部清空时删掉配置文件，回到“完全跟随全局”
pub fn save(id: &str, s: &InstanceSettings) -> Result<(), String> {
    crate::mc::install::validate_name(id).map_err(|e| format!("版本 {id}：{e}"))?;
    let dir = paths::versions_dir().join(id);
    if !dir.is_dir() {
        return Err(format!("找不到版本目录：{id}"));
    }
    let mut s = s.clone();
    s.schema = 1;
    let glaze_dir = dir.join("glaze");
    if s.is_empty() {
        let p = config_path(id);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| !is_reparse(&m) && m.is_file()) {
            std::fs::remove_file(&p).map_err(|e| e.to_string())?;
        }
        if std::fs::symlink_metadata(&glaze_dir)
            .is_ok_and(|m| !is_reparse(&m) && m.is_dir())
        {
            let _ = std::fs::remove_dir(&glaze_dir);
        }
        return Ok(());
    }
    match std::fs::symlink_metadata(&glaze_dir) {
        Ok(meta) if is_reparse(&meta) || !meta.is_dir() => {
            return Err("实例配置目录不是普通目录，已拒绝写入".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(&glaze_dir).map_err(|e| e.to_string())?;
        }
        Err(e) => return Err(e.to_string()),
    }
    let text = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
    crate::mc::install::safe_fs::write_atomic(&glaze_dir.join("config.json"), text.as_bytes())
        .map_err(|e| e.to_string())
}

/// 全局设置 + 实例覆盖 = 这次启动真正使用的设置
pub fn effective(base: &Settings, id: &str) -> Settings {
    merge(base, &load(id))
}

/// 纯合并逻辑，便于测试
pub fn merge(base: &Settings, ins: &InstanceSettings) -> Settings {
    let mut s = base.clone();
    if let Some(v) = ins.memory_mb {
        if v > 0 {
            s.memory_mb = v;
        }
    }
    if let Some(v) = ins.auto_memory {
        s.auto_memory = v;
    }
    if let Some(v) = ins.optimize_jvm {
        s.optimize_jvm = v;
    }
    if let Some(v) = &ins.jvm_args {
        s.jvm_args = v.clone();
    }
    if let Some(v) = &ins.java_path {
        s.java_path = v.clone();
    }
    if let Some(v) = ins.width {
        s.width = v;
    }
    if let Some(v) = ins.height {
        s.height = v;
    }
    if let Some(v) = ins.fullscreen {
        s.fullscreen = v;
        // 实例里开了“全屏启动”就直接压过全局的窗口模式
        if v {
            s.window_mode = "fullscreen".into();
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_when_all_none() {
        assert!(InstanceSettings::default().is_empty());
    }

    #[test]
    fn merge_keeps_global_for_missing_fields() {
        let base = Settings {
            memory_mb: 4096,
            auto_memory: true,
            width: 1280,
            height: 720,
            ..Default::default()
        };

        let ins = InstanceSettings {
            memory_mb: Some(8192),
            auto_memory: Some(false),
            ..Default::default()
        };

        let merged = merge(&base, &ins);
        assert_eq!(merged.memory_mb, 8192);
        assert!(!merged.auto_memory);
        // 没覆盖的仍跟随全局
        assert_eq!(merged.width, 1280);
        assert_eq!(merged.height, 720);
    }

    #[test]
    fn empty_override_changes_nothing() {
        let base = Settings {
            width: 1600,
            fullscreen: true,
            ..Default::default()
        };
        let merged = merge(&base, &InstanceSettings::default());
        assert_eq!(merged.width, 1600);
        assert!(merged.fullscreen);
    }

    #[test]
    fn invalid_instance_ids_are_rejected_before_disk_access() {
        assert!(save("..", &InstanceSettings::default()).is_err());
        assert!(save("a/b", &InstanceSettings::default()).is_err());
        assert!(save("CON", &InstanceSettings { memory_mb: Some(2048), ..Default::default() }).is_err());
        assert_eq!(load("../outside"), InstanceSettings::default());
    }
}


