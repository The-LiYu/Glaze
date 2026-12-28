use crate::report::Emitter;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::net::{self, DlTask, Mirror, Progress};
use crate::paths;

#[derive(Serialize, Clone, Debug)]
pub struct JavaInfo {
    pub path: String,
    pub major: u32,
    pub vendor: String,
    pub source: String,
}

const RUNTIME_ALL: &str = "https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json";

pub(crate) fn parse_major(version: &str) -> Option<u32> {
    let cleaned: String = version
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '_')
        .collect();
    let mut parts = cleaned.split(['.', '_']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        Some(parts.next().and_then(|s| s.parse().ok()).unwrap_or(8))
    } else {
        Some(first)
    }
}

fn read_release(home: &Path) -> Option<(u32, String)> {
    let text = std::fs::read_to_string(home.join("release")).ok()?;
    let mut major = None;
    let mut vendor = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("JAVA_VERSION=") {
            major = parse_major(rest.trim().trim_matches('"'));
        } else if let Some(rest) = line.strip_prefix("IMPLEMENTOR=") {
            vendor = rest.trim().trim_matches('"').to_string();
        }
    }
    major.map(|m| (m, vendor))
}

fn probe(exe: &Path) -> Option<(u32, String)> {
    let mut cmd = Command::new(exe);
    cmd.arg("-XshowSettings:properties").arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    let mut major = None;
    let mut vendor = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("java.version = ") {
            major = parse_major(rest);
        } else if let Some(rest) = line.strip_prefix("java.vendor = ") {
            vendor = rest.to_string();
        }
    }
    major.map(|m| (m, vendor))
}

/// Java 可执行文件名：Windows 是 java.exe，类 Unix 是 bin/java
fn java_exe_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

fn info_from_home(home: &Path, source: &str) -> Option<JavaInfo> {
    let exe = home.join("bin").join(java_exe_name());
    if !exe.exists() {
        return None;
    }
    let (major, vendor) = read_release(home).or_else(|| probe(&exe))?;
    Some(JavaInfo {
        path: exe.to_string_lossy().to_string(),
        major,
        vendor: if vendor.is_empty() { "未知".into() } else { vendor },
        source: source.to_string(),
    })
}

/// 从 java 可执行文件推断 JAVA_HOME 并读取自带 `release` 文件，不启动新进程。
/// 拿不到（没有 release 文件等）返回 `None`，调用方写「不可获取」。
pub(crate) fn version_of(exe: &Path) -> Option<String> {
    let home = exe.parent()?.parent()?;
    let (major, vendor) = read_release(home)?;
    Some(if vendor.trim().is_empty() {
        format!("{major}")
    } else {
        format!("{major} ({vendor})")
    })
}

fn push_unique(list: &mut Vec<JavaInfo>, info: JavaInfo) {
    if !list.iter().any(|j| j.path.eq_ignore_ascii_case(&info.path)) {
        list.push(info);
    }
}

fn scan_root(root: &Path, source: &str, list: &mut Vec<JavaInfo>) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        // 目录本身可能是 JRE 根，也可能是厂商目录（再下一层）
        if p.join("bin").join(java_exe_name()).exists() {
            if let Some(info) = info_from_home(&p, source) {
                push_unique(list, info);
            }
        }
        if let Ok(subs) = std::fs::read_dir(&p) {
            for sub in subs.flatten() {
                let sp = sub.path();
                if sp.join("bin").join(java_exe_name()).exists() {
                    if let Some(info) = info_from_home(&sp, source) {
                        push_unique(list, info);
                    }
                }
            }
        }
    }
}

pub fn detect(manual: &str) -> Vec<JavaInfo> {
    let mut list: Vec<JavaInfo> = Vec::new();

    if !manual.trim().is_empty() {
        let p = PathBuf::from(manual.trim());
        let exe = if p.is_dir() { p.join("bin").join(java_exe_name()) } else { p };
        if exe.exists() {
            if let Some((major, vendor)) = probe(&exe) {
                list.push(JavaInfo {
                    path: exe.to_string_lossy().to_string(),
                    major,
                    vendor: if vendor.is_empty() { "手动指定".into() } else { vendor },
                    source: "手动指定".into(),
                });
            }
        }
    }

    // 启动器自己下载的运行时（必须真能跑起来，缺文件的半成品不算）
    if let Ok(entries) = std::fs::read_dir(paths::runtimes_dir()) {
        for entry in entries.flatten() {
            let p = entry.path();
            let exe = p.join("bin").join(java_exe_name());
            if exe.exists() {
                if let Some((major, vendor)) = probe(&exe) {
                    push_unique(
                        &mut list,
                        JavaInfo {
                            path: exe.to_string_lossy().to_string(),
                            major,
                            vendor: if vendor.is_empty() { "未知".into() } else { vendor },
                            source: "启动器下载".into(),
                        },
                    );
                }
            }
        }
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        for base in [
            std::env::var("ProgramFiles").unwrap_or_default(),
            std::env::var("ProgramFiles(x86)").unwrap_or_default(),
            std::env::var("LOCALAPPDATA").unwrap_or_default(),
            std::env::var("ProgramData").unwrap_or_default(),
        ] {
            if base.is_empty() {
                continue;
            }
            let base = PathBuf::from(base);
            for sub in ["Java", "Eclipse Adoptium", "Eclipse Foundation", "Microsoft", "Zulu", "BellSoft", "Amazon Corretto", "Semeru", "Programs"] {
                roots.push(base.join(sub));
            }
        }
        roots.push(PathBuf::from("C:\\Program Files\\Java"));
    }
    #[cfg(target_os = "macos")]
    {
        roots.push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
        for sub in ["/opt/homebrew/opt", "/usr/local/opt"] {
            for name in ["openjdk", "openjdk@17", "openjdk@21"] {
                let home = PathBuf::from(sub).join(name).join("libexec").join("openjdk.jdk").join("Contents").join("Home");
                if home.join("bin").join(java_exe_name()).exists() {
                    if let Some(info) = info_from_home(&home, "系统扫描") {
                        push_unique(&mut list, info);
                    }
                }
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for dir in ["/usr/lib/jvm", "/usr/java", "/opt/java"] {
            roots.push(PathBuf::from(dir));
        }
    }
    for r in roots {
        if r.exists() {
            scan_root(&r, "系统扫描", &mut list);
        }
    }

    // PATH 中的 java
    if let Ok(path_var) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for part in path_var.split(sep) {
            if part.trim().is_empty() {
                continue;
            }
            let exe = Path::new(part).join(java_exe_name());
            if exe.exists() {
                if let Some((major, vendor)) = probe(&exe) {
                    push_unique(
                        &mut list,
                        JavaInfo {
                            path: exe.to_string_lossy().to_string(),
                            major,
                            vendor: if vendor.is_empty() { "PATH".into() } else { vendor },
                            source: "PATH".into(),
                        },
                    );
                }
            }
        }
    }

    list.sort_by_key(|j| j.major);
    list
}

pub fn component_for(major: u32) -> &'static str {
    match major {
        0..=8 => "jre-legacy",
        9..=16 => "java-runtime-alpha",
        17..=20 => "java-runtime-gamma",
        _ => "java-runtime-delta",
    }
}

pub fn compatible(java_major: u32, required: u32) -> bool {
    if required <= 8 {
        java_major == 8
    } else {
        java_major >= required && java_major <= required + 5
    }
}

/// 官方 Java 运行时清单（all.json）里的平台键
fn runtime_platform() -> &'static str {
    if cfg!(windows) {
        if cfg!(target_arch = "x86_64") {
            "windows-x64"
        } else if cfg!(target_arch = "aarch64") {
            "windows-arm64"
        } else {
            "windows-x86"
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") { "mac-os-arm64" } else { "mac-os" }
    } else if cfg!(target_arch = "x86") {
        "linux-i386"
    } else {
        "linux"
    }
}

/// 确保有可用的 Java，返回 java.exe 路径
pub async fn ensure(
        app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    required: u32,
    component: &str,
    prog: &Progress,
) -> Result<PathBuf, String> {
    let list = detect(&settings.java_path);
    if let Some(found) = list.iter().find(|j| compatible(j.major, required)) {
        return Ok(PathBuf::from(&found.path));
    }

    let mirror = Mirror::from_settings(settings);
    let comp = if component.is_empty() { component_for(required) } else { component };
    let target = paths::runtimes_dir().join(comp);
    // 目录里可能留着上次中断的半成品（有 java.exe 但缺 dll），要探一次再决定是否重下
    if target.join("bin").join(java_exe_name()).exists() && probe(&target.join("bin").join(java_exe_name())).is_some() {
        return Ok(target.join("bin").join(java_exe_name()));
    }

    prog.set_label(&format!("下载 Java {required} 运行时"));
    let platform = runtime_platform();
    let root: serde_json::Value = net::get_json(&mirror, RUNTIME_ALL).await?;
    let entry = root
        .get(platform)
        .and_then(|p| p.get(comp))
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| format!("官方运行时清单里没有 {comp}（{platform}）"))?;
    let manifest_url = entry
        .get("manifest")
        .and_then(|m| m.get("url"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| "运行时清单缺少 manifest.url".to_string())?;

    let manifest: serde_json::Value = net::get_json(&mirror, manifest_url).await?;
    let files = manifest
        .get("files")
        .and_then(|f| f.as_object())
        .ok_or_else(|| "运行时清单缺少 files".to_string())?;

    let mut tasks: Vec<DlTask> = Vec::new();
    for (rel, meta) in files {
        let kind = meta.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let dest = target.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        match kind {
            "directory" => {
                let _ = std::fs::create_dir_all(&dest);
            }
            "file" => {
                let Some(raw) = meta.get("downloads").and_then(|d| d.get("raw")) else { continue };
                let Some(url) = raw.get("url").and_then(|u| u.as_str()) else { continue };
                let sha1 = raw.get("sha1").and_then(|s| s.as_str()).map(|s| s.to_string());
                let size = raw.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
                tasks.push(DlTask::new(&mirror, url, dest, sha1, size));
            }
            _ => {}
        }
    }
    net::download_all(app.cloned(), tasks, prog, 16).await?;

    let exe = target.join("bin").join(java_exe_name());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&exe) {
            let mut perm = meta.permissions();
            perm.set_mode(perm.mode() | 0o111);
            let _ = std::fs::set_permissions(&exe, perm);
        }
    }
    if exe.exists() && probe(&exe).is_some() {
        let _ = std::fs::write(target.join(".installed"), comp);
        Ok(exe)
    } else {
        Err("运行时下载完成但 Java 无法启动（可能缺文件）".into())
    }
}

/// 物理内存总量（MB）；取不到返回 0
#[cfg(windows)]
pub fn total_ram_mb() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut st: MEMORYSTATUSEX = std::mem::zeroed();
        st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut st) != 0 {
            return st.ullTotalPhys / 1024 / 1024;
        }
    }
    0
}

#[cfg(not(windows))]
pub fn total_ram_mb() -> u64 {
    0
}

/// 按物理内存推荐 Xmx（MB）：留够系统与其他程序，最多给到 12G
pub fn auto_memory_mb() -> u32 {
    let total = total_ram_mb();
    let rec: u64 = match total {
        0 => 4096,
        t if t < 4000 => 1536,
        t if t < 8000 => 3072,
        t if t < 12000 => 4096,
        t if t < 16000 => 6144,
        t if t < 24000 => 8192,
        t if t < 33000 => 10240,
        _ => 12288,
    };
    // 不超过物理内存的 60%，且至少 1G
    let cap = if total == 0 { rec } else { (total * 3 / 5).max(1024) };
    rec.min(cap).min(u32::MAX as u64) as u32
}

/// 实际使用的 Xmx：自动模式取推荐值，手动模式用设置值
pub fn resolve_memory(settings: &crate::settings::Settings) -> u32 {
    if settings.auto_memory {
        auto_memory_mb()
    } else {
        settings.memory_mb.max(512)
    }
}


