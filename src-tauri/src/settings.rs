use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::paths;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Account {
    #[serde(default)]
    pub kind: String, // offline | microsoft
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub xuid: String,
}

impl Account {
    pub fn offline(name: &str) -> Self {
        let uuid = crate::auth::offline_uuid(name);
        Self {
            kind: "offline".into(),
            name: name.to_string(),
            uuid,
            access_token: "0".into(),
            refresh_token: String::new(),
            expires_at: u64::MAX,
            xuid: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// official | bmclapi | custom
    pub mirror: String,
    pub custom_mirror: String,
    pub download_threads: u32,
    pub memory_mb: u32,
    /// 自动按物理内存分配 Xmx（开启时忽略 memory_mb）
    pub auto_memory: bool,
    /// 自动附加 JVM 优化参数
    pub optimize_jvm: bool,
    /// 自定义缓存目录；空 = 根目录下 cache
    pub cache_dir: String,
    pub jvm_args: String,
    pub java_path: String,
    pub version_isolation: bool,
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    pub last_version: String,
    pub ms_client_id: String,
    pub curseforge_key: String,
    pub modrinth_ua: String,
    pub close_on_launch: bool,
    pub show_snapshots: bool,
    pub accounts: Vec<Account>,
    pub selected_account: i64,
    #[serde(skip)]
    pub config_path: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mirror: "official".into(),
            custom_mirror: String::new(),
            download_threads: 32,
            memory_mb: 4096,
            auto_memory: true,
            optimize_jvm: true,
            cache_dir: String::new(),
            jvm_args: String::new(),
            java_path: String::new(),
            version_isolation: true,
            width: 1280,
            height: 720,
            fullscreen: false,
            last_version: String::new(),
            ms_client_id: String::new(),
            curseforge_key: String::new(),
            modrinth_ua: "PCLX-R/0.1 (personal launcher)".into(),
            close_on_launch: false,
            show_snapshots: false,
            accounts: Vec::new(),
            selected_account: -1,
            config_path: PathBuf::new(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let path = paths::config_path();
        let mut s = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Settings>(&text).unwrap_or_default(),
            Err(_) => Settings::default(),
        };
        s.config_path = path;
        if s.download_threads == 0 {
            s.download_threads = 32;
        }
        s
    }

    pub fn save(&self) -> Result<(), String> {
        let path = if self.config_path.as_os_str().is_empty() {
            paths::config_path()
        } else {
            self.config_path.clone()
        };
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| format!("写入配置失败：{e}"))
    }

    pub fn current_account(&self) -> Option<&Account> {
        if self.selected_account < 0 {
            return None;
        }
        self.accounts.get(self.selected_account as usize)
    }
}
