use crate::report::Emitter;
use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::mc::install::safe_fs;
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
    const MAX_RELEASE_BYTES: u64 = 64 * 1024;
    let file = std::fs::File::open(home.join("release")).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RELEASE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_RELEASE_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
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

// Discovery only reads runtime metadata; executing Java is reserved for installation or launch.
fn release_for_executable(exe: &Path) -> Option<(u32, String)> {
    let canonical = exe.canonicalize().ok()?;
    if !canonical.is_file() {
        return None;
    }
    let home = canonical.parent()?.parent()?;
    read_release(home).or_else(|| {
        let name = home.file_name()?.to_str()?;
        if name.eq_ignore_ascii_case("jre") {
            read_release(home.parent()?)
        } else {
            None
        }
    })
}

fn info_from_home(home: &Path, source: &str) -> Option<JavaInfo> {
    let exe = home.join("bin").join(java_exe_name());
    if !exe.is_file() {
        return None;
    }
    let (major, vendor) = release_for_executable(&exe)?;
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
    let (major, vendor) = release_for_executable(exe)?;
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

fn manual_metadata(manual: &str) -> Option<JavaInfo> {
    if manual.trim().is_empty() {
        return None;
    }
    let path = PathBuf::from(manual.trim());
    let exe = if path.is_dir() { path.join("bin").join(java_exe_name()) } else { path };
    if !exe.is_file() {
        return None;
    }
    let (major, vendor) = release_for_executable(&exe).unwrap_or_default();
    Some(JavaInfo {
        path: exe.to_string_lossy().to_string(),
        major,
        vendor,
        source: "\u{624b}\u{52a8}\u{6307}\u{5b9a}".into(),
    })
}

impl JavaInfo {
    pub(crate) fn version_label(&self) -> String {
        if self.major == 0 {
            "Java \u{7248}\u{672c}\u{5f85}\u{786e}\u{8ba4}".into()
        } else if self.vendor.trim().is_empty() {
            format!("Java {}", self.major)
        } else {
            format!("Java {} · {}", self.major, self.vendor)
        }
    }
}

pub fn detect(manual: &str) -> Vec<JavaInfo> {
    let mut list: Vec<JavaInfo> = Vec::new();

    if let Some(info) = manual_metadata(manual) {
        list.push(info);
    }

    if let Some(info) = std::env::var_os("JAVA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .and_then(|home| info_from_home(&home, "JAVA_HOME"))
    {
        push_unique(&mut list, info);
    }

    // 启动器自己下载的运行时（必须真能跑起来，缺文件的半成品不算）
    if let Ok(entries) = std::fs::read_dir(paths::runtimes_dir()) {
        for entry in entries.flatten() {
            let p = entry.path();
            let exe = p.join("bin").join(java_exe_name());
            if p.join(".installed").is_file() && exe.is_file() {
                if let Some((major, vendor)) = release_for_executable(&exe) {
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
            let dir = Path::new(part);
            // 不按相对 PATH 项在当前目录探测/执行 java.exe，避免工作目录里的同名程序被误跑。
            if !dir.is_absolute() {
                continue;
            }
            let exe = dir.join(java_exe_name());
            if exe.exists() {
                if let Some((major, vendor)) = release_for_executable(&exe) {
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

/// 校验运行时组件名，必须是单个安全路径片段（版本 JSON 里的 component 不可信）。
fn runtime_component(component: &str, required: u32) -> Result<String, String> {
    let comp = if component.trim().is_empty() {
        component_for(required)
    } else {
        component.trim()
    };
    safe_fs::validate_segment(comp)
        .map_err(|e| format!("Java 运行时组件名无效（{comp}）：{e}"))?;
    Ok(comp.to_string())
}

/// 校验官方运行时清单里的相对文件路径，禁止绝对路径、`..` 与链接/保留名。
fn runtime_rel_path(rel: &str) -> Result<String, String> {
    safe_fs::validate_relative(rel)
        .map_err(|e| format!("Java 运行时文件路径无效（{rel}）：{e}"))
}

/// 确保有可用的 Java，返回 java.exe 路径
pub async fn ensure(
        app: Option<&Emitter>,
    settings: &crate::settings::Settings,
    required: u32,
    component: &str,
    prog: &Progress,
) -> Result<PathBuf, String> {
    // Keep manually selected legacy Java runtimes usable at explicit launch time.
    if !settings.java_path.trim().is_empty() {
        let path = PathBuf::from(settings.java_path.trim());
        let exe = if path.is_dir() { path.join("bin").join(java_exe_name()) } else { path };
        if exe.is_file()
            && release_for_executable(&exe).or_else(|| probe(&exe)).is_some_and(|(major, _)| compatible(major, required))
        {
            return Ok(exe);
        }
    }
    let list = detect(&settings.java_path);
    // A downloaded runtime may have metadata before all of its files are installed.
    // Validate the chosen managed runtime only when launching, not during UI discovery.
    let managed_root = paths::runtimes_dir();
    for found in list.iter().filter(|j| compatible(j.major, required)) {
        let exe = PathBuf::from(&found.path);
        if exe.starts_with(&managed_root)
            && !probe(&exe).is_some_and(|(major, _)| compatible(major, required))
        {
            continue;
        }
        return Ok(exe);
    }

    let mirror = Mirror::from_settings(settings);
    let comp = runtime_component(component, required)?;
    let root_dir = paths::runtimes_dir();
    let target = root_dir.join(&comp);
    let exe = safe_fs::install_path(&root_dir, &format!("{comp}/bin/{}", java_exe_name()))?;
    // 目录里可能留着上次中断的半成品（有 java.exe 但缺 dll），要探一次再决定是否重下
    if exe.exists() && probe(&exe).is_some_and(|(major, _)| compatible(major, required)) {
        return Ok(exe);
    }

    prog.set_label(&format!("下载 Java {required} 运行时"));
    let platform = runtime_platform();
    let root: serde_json::Value = net::get_json(&mirror, RUNTIME_ALL).await?;
    let entry = root
        .get(platform)
        .and_then(|p| p.get(comp.as_str()))
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| format!("官方运行时清单里没有 {comp}（{platform}）"))?;
    let manifest_url = entry
        .get("manifest")
        .and_then(|m| m.get("url"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| "运行时清单缺少 manifest.url".to_string())?;

    let descriptor = &entry["manifest"];
    let hash = runtime_sha1(descriptor)?;
    let size = descriptor["size"].as_u64().ok_or("运行时清单缺少大小")?;
    prog.ensure_not_cancelled()?;
    let (manifest, _) = net::get_checked_json::<serde_json::Value>(
        &mirror, manifest_url, Some(size), Some(hash),
    ).await?;
    let files = manifest
        .get("files")
        .and_then(|f| f.as_object())
        .ok_or_else(|| "运行时清单缺少 files".to_string())?;

    let mut tasks = Vec::new();
    let mut dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (rel, meta) in files {
        prog.ensure_not_cancelled()?;
        let rel = runtime_rel_path(rel)?;
        if rel.eq_ignore_ascii_case(".installed") || !seen.insert(rel.to_lowercase()) {
            return Err("运行时文件路径重复或占用安装标记".into());
        }
        match meta["type"].as_str() {
            Some("directory") => {
                dirs.push(safe_fs::install_dir(&target, &rel)?);
            }
            Some("file") => {
                let dest = safe_fs::install_path(&target, &rel)?;
                let raw = &meta["downloads"]["raw"];
                let url = raw["url"].as_str().filter(|s| !s.is_empty()).ok_or("运行时文件缺少地址")?;
                let sha1 = runtime_sha1(raw)?;
                let size = raw["size"].as_u64().ok_or("运行时文件缺少大小")?;
                tasks.push(DlTask::new(&mirror, url, dest, Some(sha1.to_owned()), size));
            }
            Some("link") => continue,
            _ => return Err("未知运行时文件类型".into()),
        }
    }
    if !tasks.iter().any(|task| task.path == exe) {
        return Err("运行时清单缺少 Java 程序".into());
    }
    for dir in dirs {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建运行时目录失败：{e}"))?;
    }
    net::download_all(app.cloned(), tasks, prog, 16).await?;
    prog.ensure_not_cancelled()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&exe) {
            let mut perm = meta.permissions();
            perm.set_mode(perm.mode() | 0o111);
            let _ = std::fs::set_permissions(&exe, perm);
        }
    }
    if exe.exists() && probe(&exe).is_some_and(|(major, _)| compatible(major, required)) {
        safe_fs::write_atomic(&target.join(".installed"), comp.as_bytes())
            .map_err(|e| format!("写入运行时安装标记失败：{e}"))?;
        Ok(exe)
    } else {
        Err("运行时下载完成但 Java 无法启动（可能缺文件）".into())
    }
}

fn runtime_sha1(entry: &serde_json::Value) -> Result<&str, String> {
    let hash = entry["sha1"].as_str().ok_or("运行时清单缺少 SHA-1")?;
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("运行时 SHA-1 格式无效".into());
    }
    Ok(hash)
}

#[test]
fn runtime_requires_complete_digest() {
    use serde_json::json;
    assert!(runtime_sha1(&json!({})).is_err());
    assert!(runtime_sha1(&json!({"sha1": "a".repeat(39)})).is_err());
    assert!(runtime_sha1(&json!({"sha1": "B".repeat(40)})).is_ok());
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
        settings.memory_mb.clamp(512, 65536)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_reads_standard_runtime_release_without_starting_java() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir().join(format!("glaze-java-metadata-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(home.join("bin")).unwrap();
        let exe = home.join("bin").join(java_exe_name());
        std::fs::write(&exe, b"test fixture, not executable").unwrap();
        std::fs::write(home.join("release"), "JAVA_VERSION=\"21.0.7\"\nIMPLEMENTOR=\"Example JDK\"\n").unwrap();
        assert_eq!(release_for_executable(&exe), Some((21, "Example JDK".into())));
        assert_eq!(info_from_home(&home, "test").unwrap().major, 21);
        std::fs::remove_file(home.join("release")).unwrap();
        assert!(info_from_home(&home, "test").is_none());
        std::fs::remove_file(exe).unwrap();
        std::fs::remove_dir(home.join("bin")).unwrap();
        std::fs::remove_dir(home).unwrap();
    }

    #[test]
    fn legacy_nested_jre_and_manual_path_without_metadata() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir().join(format!("glaze-java-legacy-{}-{stamp}", std::process::id()));
        let bin = home.join("jre").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(java_exe_name());
        std::fs::write(&exe, b"test fixture, not executable").unwrap();
        std::fs::write(home.join("release"), "JAVA_VERSION=\"1.8.0_402\"\n").unwrap();
        assert_eq!(release_for_executable(&exe), Some((8, String::new())));
        assert_eq!(manual_metadata(&exe.to_string_lossy()).unwrap().major, 8);
        std::fs::remove_file(home.join("release")).unwrap();
        let manual = manual_metadata(&exe.to_string_lossy()).unwrap();
        assert_eq!(manual.major, 0);
        assert!(!compatible(manual.major, 8));
        assert_eq!(manual.path, exe.to_string_lossy());
        std::fs::remove_file(exe).unwrap();
        std::fs::remove_dir(bin).unwrap();
        std::fs::remove_dir(home.join("jre")).unwrap();
        std::fs::remove_dir(home).unwrap();
    }

    #[test]
    fn runtime_component_and_relative_paths_reject_traversal() {
        assert_eq!(runtime_component("", 21).unwrap(), "java-runtime-delta");
        assert_eq!(
            runtime_component(" java-runtime-gamma ", 17).unwrap(),
            "java-runtime-gamma"
        );
        for bad in ["..", ".", "../evil", "a/b", "a\\b", "C:\\x", "CON", "runtime."] {
            assert!(runtime_component(bad, 21).is_err(), "{bad:?}");
        }

        assert!(runtime_rel_path("bin/java.exe").is_ok());
        assert_eq!(
            runtime_rel_path("lib/server/libjvm.so").unwrap(),
            "lib/server/libjvm.so"
        );
        for bad in [
            "",
            "../evil",
            "bin/../../evil",
            "/etc/passwd",
            "C:\\Windows\\x",
            "..\\evil",
            "bin/CON",
            "glaze/config.json",
            "versions/1.20/x",
        ] {
            assert!(runtime_rel_path(bad).is_err(), "{bad:?}");
        }
    }
}


