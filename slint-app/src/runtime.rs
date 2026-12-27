//! 进程内共享状态：运行计时、安装进度、资源页缓存

use crate::prelude::*;

/// 本次启动的时间戳（秒），0 表示没在运行
pub(crate) static RUN_T0: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 最近一次退出码，用于识别"刚拉起来就崩了"
pub(crate) static LAST_EXIT: std::sync::Mutex<Option<i64>> = std::sync::Mutex::new(None);

/// 当前正在跑的安装进度（用于「取消」按钮）
pub(crate) static INSTALL_PROG: std::sync::OnceLock<std::sync::Mutex<Option<net::Progress>>> =
    std::sync::OnceLock::new();

pub(crate) fn install_slot() -> &'static std::sync::Mutex<Option<net::Progress>> {
    INSTALL_PROG.get_or_init(|| std::sync::Mutex::new(None))
}

/// 当前正在跑的资源文件下载进度（详情页那一条的「取消」用，和安装进度分开）
pub(crate) static RES_PROG: std::sync::OnceLock<std::sync::Mutex<Option<net::Progress>>> =
    std::sync::OnceLock::new();

pub(crate) fn res_slot() -> &'static std::sync::Mutex<Option<net::Progress>> {
    RES_PROG.get_or_init(|| std::sync::Mutex::new(None))
}

#[derive(Clone)]
pub(crate) struct ResIconPixels {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

/// 一行搜索结果：原始数据、图标缓存和卡片上的状态文字
pub(crate) struct ResEntry {
    pub(crate) hit: modrinth::Hit,
    pub(crate) icon: Option<PathBuf>,
    pub(crate) icon_pixels: Option<ResIconPixels>,
    pub(crate) state: String,
}

/// 详情页每一个可下载版本
pub(crate) struct ResVer {
    pub(crate) mod_file: Option<crate::mc::dependencies::ModFile>,
    pub(crate) number: String,
    pub(crate) kind: String,
    pub(crate) date: String,
    pub(crate) loader: String,
    pub(crate) game: String,
    pub(crate) filename: String,
    pub(crate) size: u64,
    pub(crate) url: String,
    pub(crate) sha1: String,
    /// CurseForge 的 fileId（Modrinth 侧填 0）：直链缺失时要拿它去换 download-url
    pub(crate) file_id: u64,
    pub(crate) state: String,
    /// 当前实例的对应目录里已经有这个文件（详情页那一行显示「已安装」）
    pub(crate) installed: bool,
}

/// 详情页的一条前置模组（展示成资源卡片，点了跳它的详情页）
#[derive(Clone)]
pub(crate) struct ResDep {
    pub(crate) id: String,
    /// 0 Modrinth / 1 CurseForge
    pub(crate) src: i32,
    pub(crate) title: String,
    pub(crate) sub: String,
    pub(crate) desc: String,
    pub(crate) meta: String,
    pub(crate) icon: Option<PathBuf>,
}

/// 详情页当前显示的项目（点外链、复制名称要用）。两个源的结构不一样，分开存
#[derive(Clone)]
pub(crate) enum ResDetail {
    Mr(modrinth::Project),
    Cf { m: curseforge::Mod, cat: i32 },
}

pub(crate) struct ResRow {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) sub: String,
    pub(crate) tags: String,
    pub(crate) author: String,
    pub(crate) desc: String,
    pub(crate) meta: String,
    pub(crate) state: String,
    pub(crate) icon_pixels: Option<ResIconPixels>,
}

pub(crate) fn res_vers() -> &'static Mutex<Vec<ResVer>> {
    static S: OnceLock<Mutex<Vec<ResVer>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

pub(crate) fn res_deps() -> &'static Mutex<Vec<ResDep>> {
    static S: OnceLock<Mutex<Vec<ResDep>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// 详情页跳转栈：从 mod 详情点前置模组进去，返回时回到上一层而不是直接回列表
pub(crate) fn res_hist() -> &'static Mutex<Vec<(String, i32)>> {
    static S: OnceLock<Mutex<Vec<(String, i32)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// 详情页是从 Mod 管理页点进来的：返回时要回 Mod 管理，而不是资源列表
pub(crate) fn res_from_mods() -> &'static AtomicBool {
    static F: OnceLock<AtomicBool> = OnceLock::new();
    F.get_or_init(|| AtomicBool::new(false))
}

/// 正在等「卸载并安装」确认的那个版本行下标；None 表示没有待确认的操作
pub(crate) fn res_pending() -> &'static Mutex<Option<usize>> {
    static S: OnceLock<Mutex<Option<usize>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

pub(crate) fn res_detail_cur() -> &'static Mutex<Option<ResDetail>> {
    static S: OnceLock<Mutex<Option<ResDetail>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

pub(crate) fn res_store() -> &'static Mutex<Vec<ResEntry>> {
    static S: OnceLock<Mutex<Vec<ResEntry>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// 搜索代次：后发起的搜索把先前那条线程的结果丢掉，避免慢请求回来覆盖新结果
pub(crate) fn res_gen() -> &'static AtomicU64 {
    static G: OnceLock<AtomicU64> = OnceLock::new();
    G.get_or_init(|| AtomicU64::new(0))
}

/// 进过资源页没有（第一次进去自动搜一次热门）
pub(crate) fn res_loaded() -> &'static AtomicBool {
    static L: OnceLock<AtomicBool> = OnceLock::new();
    L.get_or_init(|| AtomicBool::new(false))
}

