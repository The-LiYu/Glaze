//! 共享的底层路径与文件安全原语（由 G07/G08/G09/G10/G12/G14/G15 等模块共用）。

use std::fs;
use std::path::{Path, PathBuf};

/// 在目标同一目录完成写入和同步，最后一步才替换原件。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    publish_file(path, true, |file| file.write_all(bytes))
}

/// 临时文件和目标同目录。新建版本和补缺文件时，提交也必须保持不覆盖语义。
pub(super) fn publish_file(
    path: &Path,
    replace: bool,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let temp = path.with_file_name(format!(".glaze-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::File::create_new(&temp)?;
    let result = write(&mut file).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| {
        if replace {
            fs::rename(&temp, path)
        } else {
            crate::mc::mods::rename_without_overwrite(&temp, path)
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub(crate) fn copy_atomic(src: &Path, dest: &Path, replace: bool) -> std::io::Result<()> {
    let mut source = fs::File::open(src)?;
    let size = source.metadata()?.len();
    publish_file(dest, replace, |out| super::copy_exact(&mut source, out, size))
}

/// 清单中的文件只能位于指定根目录下。逐级检查已存在的目录和文件。
pub(crate) fn install_path(root: &Path, relative: &str) -> Result<PathBuf, String> {
    install_entry(root, relative, false)
}

pub(crate) fn install_dir(root: &Path, relative: &str) -> Result<PathBuf, String> {
    install_entry(root, relative, true)
}

fn install_entry(root: &Path, relative: &str, directory: bool) -> Result<PathBuf, String> {
    let rel = normalized_relative(relative)?;
    let mut path = root.to_owned();
    let mut segments = rel.split('/');
    loop {
        let next = segments.next();
        let expect_dir = next.is_some() || directory;
        match fs::symlink_metadata(&path) {
            Ok(meta) if super::cloning::is_reparse(&meta)
                || (expect_dir && !meta.is_dir())
                || (!expect_dir && !meta.is_file()) =>
            {
                return Err(format!("安装路径类型无效：{}", path.display()));
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
        let Some(segment) = next else { return Ok(path) };
        path.push(segment);
    }
}

/// 校验单个路径片段（拒绝空串、`.`、`..`、控制/非法字符、尾随点或空格、Windows 保留名）。
pub(crate) fn validate_segment(seg: &str) -> Result<(), String> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err("路径片段无效".into());
    }
    if seg.contains(['/', '\\', ':', '\0']) {
        return Err("路径片段含非法字符".into());
    }
    if seg.chars().any(|c| {
        let n = c as u32;
        n < 0x20 || n == 0x7f || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')
    }) {
        return Err("路径片段含非法字符".into());
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err("路径片段以点或空格结尾".into());
    }
    let head = seg
        .split('.')
        .next()
        .unwrap_or(seg)
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    let reserved = matches!(
        head.as_str(),
        "CONIN$"
            | "CONOUT$"
            | "COM¹"
            | "COM²"
            | "COM³"
            | "LPT¹"
            | "LPT²"
            | "LPT³"
            | "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        return Err("路径包含 Windows 保留文件名".into());
    }
    Ok(())
}

fn normalized_relative(rel: &str) -> Result<String, String> {
    if rel.is_empty() || rel.contains('\0') {
        return Err("路径为空或含非法字符".into());
    }
    let norm = rel.replace('\\', "/");
    if norm.starts_with('/') {
        return Err("不允许绝对路径".into());
    }
    for seg in norm.split('/') {
        if seg.is_empty() {
            return Err("路径含空片段".into());
        }
        validate_segment(seg)?;
    }
    Ok(norm)
}

/// 包内资源和旧清单不能向启动器管理目录写入文件。普通实例名不受此限制。
pub(crate) fn validate_relative(rel: &str) -> Result<String, String> {
    let norm = normalized_relative(rel)?;
    let first = norm.split('/').next().unwrap_or_default().to_ascii_lowercase();
    if matches!(first.as_str(), "glaze" | "versions") || first.starts_with("versio~") {
        return Err("整合包不能写入启动器管理目录".into());
    }
    Ok(norm)
}

/// 逐级锁定本地路径的祖先目录句柄，拒绝网络/设备路径与链接/联接点。
pub(crate) fn local_dir_pins(path: &Path) -> Option<Vec<fs::File>> {
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    let mut cursor = PathBuf::new();
    let mut pins = Vec::new();
    for component in path.components() {
        match component {
            #[cfg(windows)]
            Component::Prefix(p) => {
                if !matches!(p.kind(), std::path::Prefix::Disk(_)) {
                    return None;
                }
                cursor.push(p.as_os_str());
            }
            Component::RootDir => {
                cursor.push(component.as_os_str());
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
                    const DRIVE_REMOVABLE: u32 = 2;
                    const DRIVE_FIXED: u32 = 3;
                    let wide: Vec<u16> = cursor.as_os_str().encode_wide().chain(Some(0)).collect();
                    let drive = unsafe { GetDriveTypeW(wide.as_ptr()) };
                    if drive != DRIVE_FIXED && drive != DRIVE_REMOVABLE {
                        return None;
                    }
                }
                pins.push(
                    super::cloning::open_plain_dir_locked(&cursor, "local path root")
                        .ok()?
                        .0,
                );
            }
            Component::Normal(seg) => {
                if validate_segment(seg.to_str()?).is_err() {
                    return None;
                }
                cursor.push(seg);
                pins.push(
                    super::cloning::open_plain_dir_locked(&cursor, "local path parent")
                        .ok()?
                        .0,
                );
            }
            _ => return None,
        }
    }
    Some(pins)
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// 清理控制字符与 Minecraft 颜色码并按字符数截断。
pub(crate) fn sanitize_text(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            // 中文文本里常见的颜色码，成对丢弃
            let _ = chars.next();
            continue;
        }
        if ch.is_control() || ch == '\u{7f}' || ch == '\u{feff}' {
            pending_space = true;
            continue;
        }
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    let trimmed = out.trim().to_string();
    if trimmed.chars().count() > max_chars {
        let mut cut: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        cut
    } else {
        trimmed
    }
}

/// 通过已打开的文件句柄执行无覆盖重命名（Windows 使用 `SetFileInformationByHandle`）。
#[cfg(windows)]
pub(crate) fn rename_handle_noreplace(file: &fs::File, target_abs: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    let mut wide: Vec<u16> = target_abs.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "目标路径无效",
        ));
    }
    wide.push(0);
    let name_bytes = (wide.len() - 1) * 2;
    let ptr_size = std::mem::size_of::<usize>();
    let root_off = 4_usize.div_ceil(ptr_size) * ptr_size;
    let len_off = root_off + ptr_size;
    let name_off = len_off + 4;
    let total = name_off + wide.len() * 2;
    let mut buf = vec![0u8; total];
    // Flags/ReplaceIfExists = 0：目标已存在时重命名必须失败，绝不覆盖。
    buf[len_off..len_off + 4].copy_from_slice(&(name_bytes as u32).to_le_bytes());
    for (i, &w) in wide.iter().enumerate() {
        let pos = name_off + i * 2;
        buf[pos..pos + 2].copy_from_slice(&w.to_le_bytes());
    }
    // SAFETY: buf 长度覆盖完整 FILE_RENAME_INFO 与宽字符文件名，句柄由调用方持有。
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            3,
            buf.as_ptr() as *const core::ffi::c_void,
            total as u32,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn rename_handle_noreplace(
    _file: &fs::File,
    _target_abs: &Path,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持句柄级安全重命名",
    ))
}
