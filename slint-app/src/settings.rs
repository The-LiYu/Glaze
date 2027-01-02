use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::paths;

pub(crate) const DEFAULT_LAUNCHER_W: u32 = 1743;
pub(crate) const DEFAULT_LAUNCHER_H: u32 = 1177;

fn default_true() -> bool {
    true
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DownloadThreadsInput {
    Empty,
    Valid(u32),
    Invalid,
}

pub(crate) fn parse_download_threads(value: &str) -> DownloadThreadsInput {
    let value = value.trim();
    if value.is_empty() {
        return DownloadThreadsInput::Empty;
    }
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return DownloadThreadsInput::Invalid;
    }
    match value.parse::<u32>() {
        Ok(threads) if (1..=64).contains(&threads) => DownloadThreadsInput::Valid(threads),
        _ => DownloadThreadsInput::Invalid,
    }
}

pub(crate) fn normalize_theme(value: &str) -> &str {
    match value {
        "obsidian" | "graphite" | "sakura" | "sunset" | "amber" | "ocean" | "ice" | "light" | "paper" | "lavender" => value,
        _ => "obsidian",
    }
}

pub(crate) fn normalize_proxy_mode(value: &str) -> &'static str {
    match value {
        "custom" => "custom",
        _ => "system",
    }
}

pub(crate) fn validate_proxy_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请填写代理地址，例如 http://127.0.0.1:7890 或 socks5://127.0.0.1:7890".into());
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|_| "代理地址格式无效，请使用 http://、https:// 或 socks5:// 开头".to_string())?;
    let scheme = url.scheme();
    let is_socks = matches!(scheme, "socks4" | "socks4a" | "socks5" | "socks5h");
    if !matches!(scheme, "http" | "https") && !is_socks {
        return Err("仅支持 http、https、socks4、socks4a、socks5、socks5h 协议".into());
    }
    if url.host_str().is_none_or(|h| h.trim().is_empty()) {
        return Err("代理地址缺少主机名".into());
    }
    if is_socks && url.port().is_none() {
        return Err("SOCKS 代理地址必须包含端口号，例如 socks5://127.0.0.1:1080".into());
    }
    if !is_socks && url.port_or_known_default().is_none() {
        return Err("代理地址缺少有效端口号".into());
    }
    reqwest::Proxy::all(trimmed).map_err(|e| format!("代理地址无效：{e}"))?;
    Ok(trimmed.to_string())
}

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
    /// 离线账号的本地皮肤 PNG 路径（正版账号用服务端皮肤，这里是空）
    #[serde(default)]
    pub skin_path: String,
    /// 正版账号当前皮肤图的地址（登录/刷新时顺手记下，用来画头像）
    #[serde(default)]
    pub skin_url: String,
    /// Mojang 档案给出的模型（CLASSIC / SLIM），有值就以它为准，本地判定只做兜底
    #[serde(default)]
    pub skin_variant: String,
    /// 外置登录（authlib-injector）用：认证服务器 API 根地址，形如 https://skin.example.com/api/yggdrasil
    #[serde(default)]
    pub auth_server: String,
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
            skin_path: String::new(),
            skin_url: String::new(),
            skin_variant: String::new(),
            auth_server: String::new(),
        }
    }

    /// 外置登录（皮肤站）：token 由认证服务器签发，启动时靠 authlib-injector 识别
    pub fn authlib(name: &str, uuid: &str, token: &str, api_root: &str) -> Self {
        Self {
            kind: "authlib".into(),
            name: name.to_string(),
            uuid: uuid.to_string(),
            access_token: token.to_string(),
            refresh_token: String::new(),
            expires_at: u64::MAX,
            xuid: String::new(),
            skin_path: String::new(),
            skin_url: String::new(),
            skin_variant: String::new(),
            auth_server: api_root.to_string(),
        }
    }
}

/// 一个独立的 Minecraft 游戏根目录（各自有自己的 versions/assets/libraries）
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct GameRoot {
    pub id: String,
    pub name: String,
    pub path: String,
}

impl Default for GameRoot {
    fn default() -> Self {
        Self { id: "default".into(), name: "启动器目录".into(), path: String::new() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// official | bmclapi | custom
    pub mirror: String,
    pub custom_mirror: String,
    pub download_threads: u32,
    /// Launcher appearance palette
    pub theme: String,
    /// 下载引擎：v2（全局调度，默认）| v1（旧的分段下载，出问题可切回）
    pub download_engine: String,
    /// 是否开启网络代理（仅用于游戏下载、资源文件下载与启动器版本更新）
    pub proxy_enabled: bool,
    /// 代理方式：system（自动跟随系统代理，默认）| custom（手动代理地址）
    pub proxy_mode: String,
    /// 手动代理地址（如 http://127.0.0.1:7890 或 socks5://127.0.0.1:7890）
    pub proxy_url: String,
    pub memory_mb: u32,
    /// 自动按物理内存分配 Xmx（开启时忽略 memory_mb）
    pub auto_memory: bool,
    /// 自动附加 JVM 优化参数
    pub optimize_jvm: bool,
    /// 原版与安装器缓存上限（MiB），0 不限制
    pub cache_limit_mib: u32,
    /// 自定义缓存目录；空 = 根目录下 cache
    pub cache_dir: String,
    pub jvm_args: String,
    pub java_path: String,
    pub version_isolation: bool,
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    /// 启动时的游戏窗口：window（自定义大小）| maximized | fullscreen
    pub window_mode: String,
    /// 启动器窗口上次关闭时的尺寸（物理像素）；0 = 还没记录过
    pub launcher_w: u32,
    pub launcher_h: u32,
    /// 关闭启动器时是不是最大化状态
    pub launcher_max: bool,
    pub last_version: String,
    /// 上次启动时对应的启动器版本；用于首次打开新版本时弹出更新日志
    pub seen_version: String,
    pub ms_client_id: String,
    pub curseforge_key: String,
    /// CurseForge API Key 来源：builtin（内置托管代理，默认）| personal（个人 Key）
    #[serde(default)]
    pub curseforge_key_mode: String,
    pub modrinth_ua: String,
    pub close_on_launch: bool,
    pub show_snapshots: bool,
    /// 启动时发现新版本是否弹窗提示；关闭后退化为 toast
    #[serde(default = "default_true")]
    pub update_dialog: bool,
    pub accounts: Vec<Account>,
    pub selected_account: i64,
    /// 已登记的游戏根目录
    pub game_roots: Vec<GameRoot>,
    /// 当前选中的根目录 id
    pub active_root: String,
    /// 每个游戏根目录各自的版本列表手动排序（root id -> 版本名顺序）
    pub version_orders: std::collections::BTreeMap<String, Vec<String>>,
    /// 老配置里的全局顺序，只在读配置时用来迁移进 version_orders，不再写回
    #[serde(default, skip_serializing)]
    pub version_order: Vec<String>,
    #[serde(skip)]
    pub config_path: PathBuf,
    #[serde(skip)]
    pub(crate) load_error: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mirror: "official".into(),
            custom_mirror: String::new(),
            download_threads: 32,
            theme: "obsidian".into(),
            download_engine: "v2".into(),
            proxy_enabled: false,
            proxy_mode: "system".into(),
            proxy_url: String::new(),
            memory_mb: 4096,
            auto_memory: true,
            optimize_jvm: true,
            cache_limit_mib: 256,
            cache_dir: String::new(),
            jvm_args: String::new(),
            java_path: String::new(),
            version_isolation: true,
            width: 1280,
            height: 720,
            fullscreen: false,
            window_mode: "window".into(),
            launcher_w: DEFAULT_LAUNCHER_W,
            launcher_h: DEFAULT_LAUNCHER_H,
            launcher_max: false,
            last_version: String::new(),
            seen_version: String::new(),
            ms_client_id: String::new(),
            curseforge_key: String::new(),
            curseforge_key_mode: "builtin".into(),
            modrinth_ua: crate::USER_AGENT.into(),
            close_on_launch: false,
            show_snapshots: false,
            update_dialog: true,
            accounts: Vec::new(),
            selected_account: -1,
            game_roots: Vec::new(),
            active_root: String::new(),
            version_orders: std::collections::BTreeMap::new(),
            version_order: Vec::new(),
            config_path: PathBuf::new(),
            load_error: None,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        Self::load_from(paths::config_path())
    }

    fn load_from(path: PathBuf) -> Self {
        let mut s = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Settings>(&text) {
                Ok(settings) => settings,
                Err(e) => Self { load_error: Some(format!("配置解析失败：{e}")), ..Self::default() },
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => Self { load_error: Some(format!("配置读取失败：{e}")), ..Self::default() },
        };
        s.config_path = path;
        if s.download_threads == 0 {
            s.download_threads = 32;
        } else {
            s.download_threads = s.download_threads.min(64);
        }
        // 老配置里没有这个字段（serde 补成空串），按下发默认的 v2 处理
        if !matches!(s.download_engine.as_str(), "v1" | "v2") {
            s.download_engine = "v2".into();
        }
        // 老配置里没有这个字段（serde 补成空串），按“窗口”处理
        if !matches!(s.window_mode.as_str(), "window" | "maximized" | "fullscreen") {
            s.window_mode = "window".into();
        }
        s.theme = normalize_theme(&s.theme).into();
        s.proxy_mode = normalize_proxy_mode(&s.proxy_mode).into();
        s.proxy_url = s.proxy_url.trim().to_string();
        // 老配置没有 Key 来源，默认用内置托管 Key
        if !matches!(s.curseforge_key_mode.as_str(), "builtin" | "personal") {
            s.curseforge_key_mode = "builtin".into();
        }
        s.ensure_roots();
        // 老配置只有一份全局 version_order，认作当前根目录的顺序
        if s.version_orders.is_empty() && !s.version_order.is_empty() {
            let id = s.active_root.clone();
            let old = std::mem::take(&mut s.version_order);
            s.version_orders.insert(id, old);
        }
        s.version_order = Vec::new();
        s
    }

    /// 某个游戏根目录保存的版本顺序；没记过就是空
    pub fn version_order_of(&self, root_id: &str) -> &[String] {
        self.version_orders.get(root_id).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// 记下某个游戏根目录的版本顺序（空列表就顺手删掉这条）
    pub fn set_version_order(&mut self, root_id: &str, order: Vec<String>) {
        if order.is_empty() {
            self.version_orders.remove(root_id);
        } else {
            self.version_orders.insert(root_id.to_string(), order);
        }
    }

    /// 保证至少有一个根目录，且 active_root 指向一个存在的条目
    pub fn ensure_roots(&mut self) {
        if self.game_roots.is_empty() {
            self.game_roots.push(GameRoot {
                id: "default".into(),
                name: "启动器目录".into(),
                path: paths::default_game_root().to_string_lossy().to_string(),
            });
        }
        if self.active_root.is_empty() || !self.game_roots.iter().any(|r| r.id == self.active_root) {
            self.active_root = self.game_roots[0].id.clone();
        }
    }

    pub fn root_by_id(&self, id: &str) -> Option<&GameRoot> {
        self.game_roots.iter().find(|r| r.id == id)
    }

    /// 当前生效的游戏根目录路径
    pub fn active_root_path(&self) -> std::path::PathBuf {
        self.root_by_id(&self.active_root)
            .map(|r| std::path::PathBuf::from(&r.path))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(paths::default_game_root)
    }

    pub fn save(&self) -> Result<(), String> {
        let path = if self.config_path.as_os_str().is_empty() {
            paths::config_path()
        } else {
            self.config_path.clone()
        };
        if let Some(error) = &self.load_error {
            return Err(format!("{error}，已保护原配置"));
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|e| format!("写入配置失败：{e}"))
    }

    pub fn current_account(&self) -> Option<&Account> {
        if self.selected_account < 0 {
            return None;
        }
        self.accounts.get(self.selected_account as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_theme, parse_download_threads, DownloadThreadsInput, Settings};

    #[test]
    fn damaged_config_is_not_overwritten() {
        let path = std::env::temp_dir().join(format!("glaze-config-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, "broken json").unwrap();
        let settings = Settings::load_from(path.clone());
        assert!(settings.save().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "broken json");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn legacy_config_defaults_to_obsidian_theme() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.theme, "obsidian");
    }

    #[test]
    fn removed_or_unknown_theme_values_fall_back_to_supported_defaults() {
        assert_eq!(normalize_theme("forest"), "obsidian");
        assert_eq!(normalize_theme("custom"), "obsidian");
        assert_eq!(normalize_theme("paper"), "paper");
    }

    #[test]
    fn download_threads_classify_empty_valid_and_invalid_input() {
        assert_eq!(parse_download_threads(""), DownloadThreadsInput::Empty);
        assert_eq!(parse_download_threads("  "), DownloadThreadsInput::Empty);
        assert_eq!(parse_download_threads("1"), DownloadThreadsInput::Valid(1));
        assert_eq!(parse_download_threads("32"), DownloadThreadsInput::Valid(32));
        assert_eq!(parse_download_threads("64"), DownloadThreadsInput::Valid(64));

        for invalid in ["0", "65", "1321231", "abc", "１２", "线程"] {
            assert_eq!(parse_download_threads(invalid), DownloadThreadsInput::Invalid, "{invalid:?}");
        }
    }

    #[test]
    fn legacy_config_defaults_to_proxy_disabled() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.proxy_enabled);
        assert_eq!(settings.proxy_mode, "system");
        assert_eq!(settings.proxy_url, "");
    }

    #[test]
    fn normalize_proxy_mode_handles_known_and_unknown_values() {
        assert_eq!(super::normalize_proxy_mode("custom"), "custom");
        assert_eq!(super::normalize_proxy_mode("system"), "system");
        assert_eq!(super::normalize_proxy_mode(""), "system");
        assert_eq!(super::normalize_proxy_mode("invalid"), "system");
    }

    #[test]
    fn validate_proxy_url_accepts_valid_and_rejects_invalid() {
        for ok in [
            "http://127.0.0.1:7890",
            "https://proxy.example.com:8443",
            "socks5://127.0.0.1:1080",
            "socks5h://user:pass@127.0.0.1:1080",
        ] {
            assert!(super::validate_proxy_url(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            "   ",
            "ftp://127.0.0.1:21",
            "http://",
            "socks5://127.0.0.1",
            "socks4://127.0.0.1",
            "not-a-url",
        ] {
            assert!(super::validate_proxy_url(bad).is_err(), "{bad:?}");
        }
    }
}

