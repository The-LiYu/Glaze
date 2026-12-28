//! G11: bounded, path-pinned read of the selected instance's override.
use super::{
    cloning, dir_err_message, local_dir_pins, same_path, BisectWindow, DirErr, FileSnap,
};
use sha2::{Digest, Sha256};
use crate::instance::InstanceSettings;
use crate::settings::Settings;
use std::{fs, io::Read, path::Path};

const MAX_OVERRIDE: u64 = 64 * 1024;

/// None means only a genuinely absent override under a verified instance.
/// A malformed or unsafe override never contributes Java/window settings.
pub(crate) fn read_instance_override(
    game_root: &Path,
    version: &str,
) -> Result<Option<InstanceSettings>, String> {
    read_instance_override_snapshot(game_root, version).map(|result| result.map(|(settings, _)| settings))
}

pub(super) fn read_instance_override_snapshot(
    game_root: &Path,
    version: &str,
) -> Result<Option<(InstanceSettings, FileSnap)>, String> {
    let root_path = if game_root.is_absolute() { game_root.to_path_buf() }
        else { std::env::current_dir().map_err(|e| e.to_string())?.join(game_root) };
    let game_root = root_path.as_path();
    let _ancestors = local_dir_pins(game_root).ok_or_else(|| "游戏根目录或上级路径不安全".to_string())?;
    crate::mc::modpack::missing::validate_segment(version)?;
    let (root, _, root_canon) = cloning::open_plain_dir_locked(game_root, "游戏根目录")
        .map_err(dir_err_message)?;
    let mut pins = vec![root];
    let mut parent = game_root.to_path_buf();
    let mut rel = String::new();
    for (i, seg) in ["versions", version, "glaze"].into_iter().enumerate() {
        parent.push(seg);
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(seg);
        let (handle, _, canon) = match cloning::open_plain_dir_locked(&parent, "实例配置父目录") {
            Ok(v) => v,
            Err(DirErr::Gone(_)) if i == 2 => return Ok(None),
            Err(e) => return Err(dir_err_message(e)),
        };
        if !same_path(&canon, &cloning::canonical_child(&root_canon, &rel)) {
            return Err("实例配置父目录超出游戏根或存在别名".into());
        }
        pins.push(handle);
    }
    let path = parent.join("config.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查实例配置：{e}")),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
        return Err("实例配置不是普通文件（可能为链接）".into());
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).share_mode(FILE_SHARE_READ);
    }
    let file = opts.open(&path).map_err(|e| format!("无法安全打开实例配置：{e}"))?;
    let meta = file.metadata().map_err(|e| format!("无法复核实例配置：{e}"))?;
    let (id, links) = cloning::file_identity_links(&file).map_err(|e| e.to_string())?;
    if cloning::is_reparse(&meta) || !meta.is_file() || links != 1 || meta.len() > MAX_OVERRIDE {
        return Err("实例配置含链接、非普通文件或超过 64 KiB 上限".into());
    }
    let mut data = Vec::new();
    file.take(MAX_OVERRIDE + 1).read_to_end(&mut data).map_err(|e| format!("读取实例配置失败：{e}"))?;
    if data.len() as u64 > MAX_OVERRIDE {
        return Err("实例配置超过 64 KiB 上限".into());
    }
    let ins = serde_json::from_slice::<InstanceSettings>(&data).map_err(|e| format!("实例覆盖配置 JSON 损坏：{e}"))?;
    if ins.schema > 1 {
        return Err("实例覆盖配置 schema 不受支持".into());
    }
    drop(pins);
    let snap = FileSnap { size: data.len() as u64, sha: Sha256::digest(&data).into(), id };
    Ok(Some((ins, snap)))
}

/// 严格读取启动器全局配置：缺失返回 None（与实际启动默认值一致）；
/// 存在但不安全/损坏/窗口模式无法严格确定则返回 Err。
fn read_global_settings_snapshot() -> Result<Option<(Settings, [u8; 32])>, String> {
    let raw_path = crate::paths::config_path();
    let path = if raw_path.is_absolute() {
        raw_path
    } else {
        std::env::current_dir()
            .map_err(|e| format!("无法解析启动器配置目录：{e}"))?
            .join(raw_path)
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查启动器全局配置：{e}")),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
        return Err("启动器全局配置不是安全普通文件".into());
    }
    let parent = path
        .parent()
        .ok_or_else(|| "启动器全局配置缺少父目录".to_string())?;
    let _pins = local_dir_pins(parent)
        .ok_or_else(|| "启动器配置目录或上级路径不安全".to_string())?;
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let mut file = opts
        .open(&path)
        .map_err(|e| format!("无法安全打开启动器全局配置：{e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("无法复核启动器全局配置：{e}"))?;
    let (id, links) = cloning::file_identity_links(&file).map_err(|e| e.to_string())?;
    if cloning::is_reparse(&meta)
        || !meta.is_file()
        || links != 1
        || meta.len() > MAX_OVERRIDE
    {
        return Err("启动器全局配置含链接、非普通文件或超过 64 KiB 上限".into());
    }
    let mut data = Vec::new();
    file.by_ref()
        .take(MAX_OVERRIDE + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("读取启动器全局配置失败：{e}"))?;
    if data.len() as u64 > MAX_OVERRIDE {
        return Err("启动器全局配置超过 64 KiB 上限".into());
    }
    let (id2, links2) = cloning::file_identity_links(&file).map_err(|e| e.to_string())?;
    let meta2 = file
        .metadata()
        .map_err(|e| format!("无法复核启动器全局配置：{e}"))?;
    if id2 != id || links2 != 1 || meta2.len() != data.len() as u64 {
        return Err("启动器全局配置在读取期间发生变化".into());
    }
    let settings: Settings = serde_json::from_slice(&data)
        .map_err(|e| format!("启动器全局配置 JSON 损坏：{e}"))?;
    if !matches!(
        settings.window_mode.as_str(),
        "window" | "maximized" | "fullscreen"
    ) {
        return Err("启动器全局配置窗口模式无法严格确定".into());
    }
    let mut hasher = Sha256::new();
    hasher.update(&data);
    let sha: [u8; 32] = hasher.finalize().into();
    Ok(Some((settings, sha)))
}

pub(super) fn read_bisect_environment_snapshot(
    game_root: &Path,
    version: &str,
) -> Result<(bool, String, BisectWindow), String> {
    let global = read_global_settings_snapshot()?;
    let instance = read_instance_override_snapshot(game_root, version)?;
    let mut effective = match &global {
        Some((settings, _)) => settings.clone(),
        None => Settings::default(),
    };
    if let Some((settings, _)) = &instance {
        effective = crate::instance::merge(&effective, settings);
    }
    let window = BisectWindow {
        window_mode: effective.window_mode.clone(),
        width: effective.width,
        height: effective.height,
    };
    let present = global.is_some() || instance.is_some();
    if !present {
        return Ok((false, String::new(), window));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"glaze-bisect-env-v1");
    match &global {
        Some((_, sha)) => {
            hasher.update([1u8]);
            hasher.update(sha);
        }
        None => {
            hasher.update([0u8]);
        }
    }
    match &instance {
        Some((_, snap)) => {
            hasher.update([1u8]);
            hasher.update(snap.sha);
            hasher.update(snap.size.to_le_bytes());
        }
        None => {
            hasher.update([0u8]);
        }
    }
    let digest_bytes: [u8; 32] = hasher.finalize().into();
    let mut digest = String::with_capacity(64);
    for b in digest_bytes {
        digest.push_str(&format!("{b:02x}"));
    }
    Ok((true, digest, window))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn override_read_is_bounded_and_rejects_hardlink() {
        let base = std::env::temp_dir().join(format!("glaze-health-override-{}", uuid::Uuid::new_v4()));
        let game = base.join("game");
        let parent = game.join("versions/Inst/glaze");
        fs::create_dir_all(&parent).unwrap();
        let config = parent.join("config.json");
        assert!(read_instance_override(&game,"Inst").unwrap().is_none());
        fs::write(&config, br#"{"schema":1,"width":900}"#).unwrap();
        assert_eq!(read_instance_override(&game,"Inst").unwrap().unwrap().width, Some(900));
        fs::write(&config, vec![b' '; (MAX_OVERRIDE+1) as usize]).unwrap();
        assert!(read_instance_override(&game,"Inst").is_err());
        fs::remove_file(&config).unwrap();
        let outside = base.join("sentinel.json");
        fs::write(&outside, br#"{"schema":1,"width":666}"#).unwrap();
        fs::hard_link(&outside, &config).unwrap();
        assert!(read_instance_override(&game,"Inst").is_err());
        assert_eq!(fs::read(&outside).unwrap(), br#"{"schema":1,"width":666}"#);
        // Test-only UUID directory, no production files.
        fs::remove_dir_all(&base).unwrap();
    }
}
