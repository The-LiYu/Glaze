use once_cell::sync::OnceCell;
use std::path::PathBuf;

static ROOT: OnceCell<PathBuf> = OnceCell::new();

/// 启动器根目录：正式版取 exe 所在目录；开发时（target/debug）回退到工程根。
pub fn init() -> PathBuf {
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

pub fn game_dir() -> PathBuf {
    root().join(".minecraft")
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

pub fn cache_dir() -> PathBuf {
    root().join("cache")
}

pub fn logs_dir() -> PathBuf {
    root().join("logs")
}

pub fn config_path() -> PathBuf {
    root().join("config.json")
}

pub fn ensure_dirs() -> std::io::Result<()> {
    for d in [
        game_dir(),
        versions_dir(),
        libraries_dir(),
        assets_dir().join("indexes"),
        assets_dir().join("objects"),
        runtimes_dir(),
        cache_dir(),
        logs_dir(),
    ] {
        std::fs::create_dir_all(d)?;
    }
    Ok(())
}

/// 版本隔离相关目录
pub fn instance_dir(version: &str, isolated: bool) -> PathBuf {
    if isolated {
        versions_dir().join(version)
    } else {
        game_dir()
    }
}
