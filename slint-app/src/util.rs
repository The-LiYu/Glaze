//! 纯工具函数：文案标签、格式化、临时文件与外部打开

use crate::prelude::*;

pub(crate) fn acc_label(kind: &str) -> String {
    match kind {
        "offline" => "离线登录".into(),
        "microsoft" => "微软正版".into(),
        "authlib" => "外置登录".into(),
        k => k.to_string(),
    }
}

pub(crate) fn loader_label(kind: &str) -> &'static str {
    match kind {
        "fabric" => "Fabric",
        "quilt" => "Quilt",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        "optifine" => "OptiFine",
        _ => "",
    }
}

pub(crate) fn type_label(kind: &str) -> &'static str {
    match kind {
        "snapshot" => "预览版",
        "old" => "远古版本",
        "april_fools" => "愚人节版",
        _ => "正式版",
    }
}

pub(crate) fn type_index(kind: &str) -> i32 {
    match kind {
        "snapshot" => 1,
        "old" => 2,
        "april_fools" => 3,
        _ => 0,
    }
}

/// 下载页右上角显示的下载源文案
pub(crate) fn mirror_tip_text(m: &str) -> &'static str {
    match m {
        "bmclapi" => "下载源：BMCLAPI 镜像",
        "custom" => "下载源：自定义镜像",
        _ => "下载源：官方",
    }
}

pub(crate) fn loader_name(v: &str) -> &'static str {
    match v {
        "fabric" => "Fabric",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        "quilt" => "Quilt",
        _ => "",
    }
}

/// 安装弹窗的加载器下标：0 原版、1 Forge、2 NeoForge、3 Fabric、4 Quilt
pub(crate) fn kind_of(idx: i32) -> mc::loader::Kind {
    match idx {
        1 => mc::loader::Kind::Forge,
        2 => mc::loader::Kind::NeoForge,
        4 => mc::loader::Kind::Quilt,
        _ => mc::loader::Kind::Fabric,
    }
}

pub(crate) fn human_speed(bps: u64) -> String {
    let kb = bps as f64 / 1024.0;
    if kb < 1024.0 {
        format!("{kb:.0} KB/s")
    } else {
        format!("{:.1} MB/s", kb / 1024.0)
    }
}

/// 查询路径所在磁盘的可用字节数；路径还不存在时向上找最近存在的祖先目录。
/// 非 Windows 平台或查询失败返回 None。
pub(crate) fn free_space(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let mut probe = path.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                return None;
            }
        }
        let mut wide: Vec<u16> = probe.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut available: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            Some(available)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// 纯判断：needed 字节能不能放进 free 字节里；free 未知（None）时不拦
pub(crate) fn check_space(needed: u64, free: Option<u64>, what: &str) -> Result<(), String> {
    if needed == 0 {
        return Ok(());
    }
    let Some(free) = free else {
        return Ok(());
    };
    if free < needed {
        return Err(format!(
            "磁盘空间不足：{what}需要 {}，目标磁盘只剩 {}。请清理磁盘或换个位置后重试",
            human_size(needed),
            human_size(free)
        ));
    }
    Ok(())
}

/// 下载/安装前按目标目录所在磁盘检查剩余空间
pub(crate) fn ensure_disk_space(target: &Path, needed: u64, what: &str) -> Result<(), String> {
    check_space(needed, free_space(target), what)
}

/// 测试用临时目录：统一落在仓库根 `Temp/` 下，不写系统临时目录；先清空再建
#[cfg(test)]
pub(crate) fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("Temp")
        .join(format!("test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 字节数 → 人看的文本（不带 /s，用于显示目录占用）
pub(crate) fn human_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 字节/秒 → 人看的文本；拿不到速度时返回空串（界面据此隐藏）
pub(crate) fn speed_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.0} KB/s", b / 1024.0)
    } else {
        String::new()
    }
}

pub(crate) fn fmt_elapsed(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

pub(crate) fn fmt_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.1} 亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.0} 万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

/// 卡片只放一行简介：折掉换行/多空格（Modrinth 简介里常有 \n），超长在字符边界截断
pub(crate) fn short_text(text: &str, max: usize) -> String {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() <= max {
        return t;
    }
    let mut s: String = t.chars().take(max).collect();
    s.push('…');
    s
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(crate) fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// 重名就加「 (2)」「 (3)」，重复安装同一版本也能共存
pub(crate) fn suggest_name(base: &str) -> String {
    let dir = paths::versions_dir();
    if !dir.join(base).exists() {
        return base.to_string();
    }
    for i in 2..200 {
        let n = format!("{base} ({i})");
        if !dir.join(&n).exists() {
            return n;
        }
    }
    format!("{base} ({})", 100 + (unix_now() % 900))
}

pub(crate) fn url_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub(crate) fn modrinth_url(p: &modrinth::Project) -> String {
    let kind = if p.project_type.is_empty() { "mod".to_string() } else { p.project_type.clone() };
    if p.slug.is_empty() {
        format!("https://modrinth.com/{kind}/{}", p.id)
    } else {
        format!("https://modrinth.com/{kind}/{}", p.slug)
    }
}

pub(crate) fn modrinth_ua(cfg: &settings::Settings) -> String {
    let ua = cfg.modrinth_ua.trim();
    if ua.is_empty() {
        crate::USER_AGENT.to_string()
    } else {
        ua.to_string()
    }
}

/// 从 install-progress 负载里取 (文案, 显式百分比, 最终百分比)
pub(crate) fn progress_of(v: &serde_json::Value) -> (String, Option<f64>, Option<f64>) {
    let label = v.get("label").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let explicit = v.get("percent").and_then(|x| x.as_f64());
    // 没有显式百分比时按字节算；字节总量都没拿到就退化成按文件数算。
    // 以前这里只认显式 percent，下载阶段一律 0%，进度条看着像卡死。
    let fallback = || -> Option<f64> {
        let bytes_total = v.get("bytes_total").and_then(|x| x.as_u64()).unwrap_or(0);
        let bytes_done = v.get("bytes_done").and_then(|x| x.as_u64()).unwrap_or(0);
        if bytes_total > 0 {
            let p = (bytes_done.min(bytes_total) as f64 / bytes_total as f64) * 100.0;
            return Some(p.min(99.0));
        }
        let files_total = v.get("files_total").and_then(|x| x.as_u64()).unwrap_or(0);
        let files_done = v.get("files_done").and_then(|x| x.as_u64()).unwrap_or(0);
        if files_total > 0 {
            return Some((files_done as f64 / files_total as f64) * 100.0);
        }
        None
    };
    (label, explicit, explicit.or_else(fallback))
}

pub(crate) fn open_path(p: &Path, select_file: bool) {
    if !select_file && !p.exists() {
        let _ = std::fs::create_dir_all(p);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x08000000;
        if select_file && p.is_file() {
            let _ = std::process::Command::new("explorer")
                .arg(format!("/select,{}", p.display()))
                .creation_flags(NO_WINDOW)
                .spawn();
        } else {
            let _ = std::process::Command::new("explorer")
                .arg(p)
                .creation_flags(NO_WINDOW)
                .spawn();
        }
    }
    #[cfg(target_os = "macos")]
    {
        if select_file && p.is_file() {
            let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
        } else {
            let _ = std::process::Command::new("open").arg(p).spawn();
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = select_file;
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}

/// 仅允许合法的 http/https 链接（拒绝控制字符、file:/javascript:/cmd 注入等协议）
pub(crate) fn validate_http_url(url: &str) -> Option<&str> {
    let u = url.trim();
    if u.is_empty() || u.chars().any(|c| c.is_control()) {
        return None;
    }
    let rest = u.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with('@') {
        return None;
    }
    let parsed = reqwest::Url::parse(u).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return None;
    }
    Some(u)
}

/// 用系统默认浏览器打开链接（仅放行 http/https）
pub(crate) fn open_url(url: &str) {
    let Some(url) = validate_http_url(url) else {
        return;
    };
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let op: Vec<u16> = std::ffi::OsStr::new("open")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let target: Vec<u16> = std::ffi::OsStr::new(url)
            .encode_wide()
            .chain(Some(0))
            .collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// 把文本塞进系统剪贴板（CF_UNICODETEXT，中文也不会乱码），成功返回 true
pub(crate) fn copy_text(text: &str) -> bool {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        const CF_UNICODETEXT: u32 = 13;
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return false;
            }
            EmptyClipboard();
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            wide.push(0);
            let bytes = wide.len() * std::mem::size_of::<u16>();
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if h.is_null() {
                CloseClipboard();
                return false;
            }
            let dst = GlobalLock(h);
            if dst.is_null() {
                CloseClipboard();
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const c_void, dst, bytes);
            GlobalUnlock(h);
            // 交给系统之后内存归剪贴板所有，不能再自己释放
            let ok = !SetClipboardData(CF_UNICODETEXT, h).is_null();
            CloseClipboard();
            ok
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_space_rejects_only_when_needed_exceeds_free() {
        assert!(check_space(0, Some(0), "测试").is_ok());
        assert!(check_space(100, Some(100), "测试").is_ok());
        let err = check_space(2 * 1024 * 1024, Some(1024 * 1024), "安装").unwrap_err();
        assert!(err.contains("磁盘空间不足"), "{err}");
        assert!(err.contains("2.0 MB"), "{err}");
        assert!(err.contains("1.0 MB"), "{err}");
        // 查不到剩余空间时放行，别因为无法查询就拦住用户
        assert!(check_space(100, None, "测试").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn free_space_walks_up_to_existing_ancestor() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"));
        let existing = free_space(base);
        assert!(existing.unwrap_or(0) > 0);
        // 还不存在的深层路径也能查到所在磁盘的可用空间
        let deep = base.join("..").join("Temp").join("disk-check-not-created").join("nested");
        assert!(free_space(&deep).unwrap_or(0) > 0);
    }

    #[test]
    fn validate_http_url_allows_only_http_and_https_with_host() {
        assert_eq!(
            validate_http_url("https://microsoft.com/link"),
            Some("https://microsoft.com/link")
        );
        assert_eq!(
            validate_http_url("  http://example.com/path?a=1&b=2  "),
            Some("http://example.com/path?a=1&b=2")
        );
        assert_eq!(
            validate_http_url("HTTPS://MODRINTH.COM/mod/sodium"),
            Some("HTTPS://MODRINTH.COM/mod/sodium")
        );

        // 拒绝危险协议、空串、控制字符与无主机 URL
        for bad in [
            "",
            "   ",
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "cmd://calc",
            "ms-msdt:/id",
            "ftp://example.com/file",
            "http://",
            "https:///no-host",
            "https://example.com/\r\ncalc",
            "https://example.com/\0evil",
            "calc.exe",
        ] {
            assert_eq!(validate_http_url(bad), None, "should reject {bad:?}");
        }
    }
}

