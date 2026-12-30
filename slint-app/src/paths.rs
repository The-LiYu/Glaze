use once_cell::sync::OnceCell;
use std::path::PathBuf;
use std::sync::RwLock;

static ROOT: OnceCell<PathBuf> = OnceCell::new();
static CACHE_OVERRIDE: OnceCell<RwLock<Option<PathBuf>>> = OnceCell::new();
// Changing back to the same path must not resurrect a queued write.
static RESOURCE_CONTEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn resource_context() -> u64 {
    RESOURCE_CONTEXT.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn invalidate_resource_context() {
    RESOURCE_CONTEXT.fetch_add(1, std::sync::atomic::Ordering::Release);
}

static GAME_ROOT: OnceCell<RwLock<Option<PathBuf>>> = OnceCell::new();

/// 启动器根目录：正式版取 exe 所在目录；开发时（target/debug）回退到工程根。
pub fn init() -> PathBuf {
    // 与 Tauri 版一致取 exe 所在目录；额外支持 GLAZE_ROOT 直接指定（原型调试用）
    if let Ok(p) = std::env::var("GLAZE_ROOT") {
        let p = PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            let _ = ROOT.set(p.clone());
            return p;
        }
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let mut root = dir.clone();
    let is_target = dir.file_name().map(|n| n == "debug" || n == "release").unwrap_or(false)
        && dir.parent().map(|p| p.file_name().map(|n| n == "target").unwrap_or(false)).unwrap_or(false);
    if is_target {
        // .../src-tauri/target/debug -> .../
        if let Some(p) = dir.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            root = p.to_path_buf();
        }
    }
    let _ = ROOT.set(root.clone());
    root
}

pub fn root() -> PathBuf {
    ROOT.get().cloned().unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_game_root() -> PathBuf {
    root().join(".minecraft")
}

fn game_root_override() -> &'static RwLock<Option<PathBuf>> {
    GAME_ROOT.get_or_init(|| RwLock::new(None))
}

/// 切换当前生效的游戏根目录；传空则回到启动器目录下的 `.minecraft`
pub fn set_game_root(dir: &str) {
    let value = resolve_game_root(dir);
    if let Ok(mut guard) = game_root_override().write() {
        if *guard != value {
            invalidate_resource_context();
            *guard = value;
        }
    }
}

pub(crate) fn resolve_game_root(dir: &str) -> Option<PathBuf> {
    let dir = dir.trim();
    (!dir.is_empty()).then(|| root().join(dir))
}

pub fn game_dir() -> PathBuf {
    game_root_override()
        .read()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(default_game_root)
}

pub fn versions_dir() -> PathBuf {
    game_dir().join("versions")
}

pub fn libraries_dir() -> PathBuf {
    game_dir().join("libraries")
}

pub fn assets_dir() -> PathBuf {
    game_dir().join("assets")
}

pub fn runtimes_dir() -> PathBuf {
    game_dir().join("runtime")
}

fn cache_override() -> &'static RwLock<Option<PathBuf>> {
    CACHE_OVERRIDE.get_or_init(|| RwLock::new(None))
}

/// 按配置切换缓存目录；传空则回到根目录下的 cache
pub fn set_cache_dir(dir: &str) {
    let value = if dir.trim().is_empty() {
        None
    } else {
        let p = PathBuf::from(dir.trim());
        Some(custom_cache_dir(&p))
    };
    if let Ok(mut guard) = cache_override().write() {
        *guard = value;
    }
}

/// 自定义缓存始终放在用户所选目录的独立子目录，避免清空用户文件。
fn custom_cache_dir(parent: &std::path::Path) -> PathBuf {
    let parent = if parent.is_absolute() { parent.to_path_buf() } else { root().join(parent) };
    parent.join("Glaze-cache")
}

pub fn default_cache_dir() -> PathBuf {
    root().join("cache")
}

pub fn cache_dir() -> PathBuf {
    cache_override()
        .read()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(default_cache_dir)
}

pub fn logs_dir() -> PathBuf {
    root().join("logs")
}

pub fn config_path() -> PathBuf {
    root().join("config.json")
}

pub fn ensure_dirs() -> std::io::Result<()> {
    ensure_game_dirs(&game_dir())?;
    std::fs::create_dir_all(cache_dir())?;
    std::fs::create_dir_all(logs_dir())
}

pub(crate) fn prepare_cache(dir: &str) -> Result<(), String> {
    let path = if dir.trim().is_empty() {
        default_cache_dir()
    } else {
        custom_cache_dir(std::path::Path::new(dir.trim()))
    };
    std::fs::create_dir_all(&path).map_err(|e| format!("无法初始化缓存目录 {}：{e}", path.display()))
}

pub(crate) fn ensure_game_dirs(game: &std::path::Path) -> std::io::Result<()> {
    for sub in ["versions", "libraries", "assets/indexes", "assets/objects", "runtime"] {
        std::fs::create_dir_all(game.join(sub))?;
    }
    Ok(())
}

/// 指定游戏根下的版本隔离目录；调用方已固定根与隔离状态时使用。
pub fn instance_dir_at(root: &std::path::Path, version: &str, isolated: bool) -> PathBuf {
    if isolated {
        root.join("versions").join(version)
    } else {
        root.to_path_buf()
    }
}

/// 版本隔离相关目录
pub fn instance_dir(version: &str, isolated: bool) -> PathBuf {
    instance_dir_at(&game_dir(), version, isolated)
}


#[cfg(test)]
mod tests {
    #[test]
    fn custom_cache_uses_dedicated_subdirectory() {
        let parent = std::path::Path::new(".minecraft");
        assert_eq!(super::custom_cache_dir(parent), super::root().join(parent).join("Glaze-cache"));
    }
}
