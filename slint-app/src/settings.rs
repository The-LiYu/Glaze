use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::paths;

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

/// 规范化代理地址：空串 = 直连；没写协议时补 http://；只接受 http/https 代理。
pub(crate) fn normalize_proxy(raw: &str) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let with_scheme = if text.contains("://") {
        text.to_string()
    } else {
        format!("http://{text}")
    };
    let url = reqwest::Url::parse(&with_scheme).map_err(|e| format!("地址格式不对（{e}）"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(format!("只支持 http:// 或 https:// 代理，不支持 {other}://")),
    }
    if url.host_str().unwrap_or("").is_empty() {
        return Err("缺少主机地址".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("代理地址不要带查询参数或锚点".into());
    }
    if url.path() != "/" && !url.path().is_empty() {
        return Err("代理地址不要带路径".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// official | bmclapi | custom
    pub mirror: String,
    pub custom_mirror: String,
    /// HTTP 代理，空串 = 直连
    pub proxy: String,
    pub download_threads: u32,
    /// 下载引擎：v2（全局调度，默认）| v1（旧的分段下载，出问题可切回）
    pub download_engine: String,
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
    /// 启动时的游戏窗口：window（自定义大小）| maximized | fullscreen
    pub window_mode: String,
    /// 启动器窗口上次关闭时的尺寸（物理像素）；0 = 还没记录过
    pub launcher_w: u32,
    pub launcher_h: u32,
    /// 关闭启动器时是不是最大化状态
    pub launcher_max: bool,
    pub last_version: String,
    pub ms_client_id: String,
    pub curseforge_key: String,
    pub modrinth_ua: String,
    pub close_on_launch: bool,
    pub show_snapshots: bool,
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mirror: "official".into(),
            custom_mirror: String::new(),
            proxy: String::new(),
            download_threads: 32,
            download_engine: "v2".into(),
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
            window_mode: "window".into(),
            launcher_w: 0,
            launcher_h: 0,
            launcher_max: false,
            last_version: String::new(),
            ms_client_id: String::new(),
            curseforge_key: String::new(),
            modrinth_ua: crate::USER_AGENT.into(),
            close_on_launch: false,
            show_snapshots: false,
            accounts: Vec::new(),
            selected_account: -1,
            game_roots: Vec::new(),
            active_root: String::new(),
            version_orders: std::collections::BTreeMap::new(),
            version_order: Vec::new(),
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
        // 手改配置文件留下的非法代理地址直接丢弃，避免卡住设置保存
        s.proxy = normalize_proxy(&s.proxy).unwrap_or_default();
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

#[cfg(test)]
mod tests {
    use super::{normalize_proxy, parse_download_threads, DownloadThreadsInput};

    #[test]
    fn proxy_accepts_http_and_https_and_normalizes_scheme() {
        assert_eq!(normalize_proxy("").unwrap(), "");
        assert_eq!(normalize_proxy("   ").unwrap(), "");
        assert_eq!(normalize_proxy("127.0.0.1:7890").unwrap(), "http://127.0.0.1:7890");
        assert_eq!(normalize_proxy("http://127.0.0.1:7890/").unwrap(), "http://127.0.0.1:7890");
        assert_eq!(
            normalize_proxy(" https://proxy.example.com:8443 ").unwrap(),
            "https://proxy.example.com:8443"
        );
        assert_eq!(normalize_proxy("localhost:8080").unwrap(), "http://localhost:8080");

        for bad in ["socks5://127.0.0.1:1080", "http://", "http://host/path", "http://host/?a=1", "not a url"] {
            assert!(normalize_proxy(bad).is_err(), "{bad:?} 应该被拒绝");
        }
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
}

