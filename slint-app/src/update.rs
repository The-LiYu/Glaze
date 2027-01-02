//! 启动器自动更新：查 GitHub 最新 Release、下载 zip、校验 SHA256、替换 exe 并重启。
//!
//! Release 约定（见 scripts/package-release.ps1）：
//! 资产 `Glaze-v<ver>-windows-x64.zip`，同目录附 `Glaze-v<ver>-windows-x64.zip.sha256`，
//! zip 根目录含 `Glaze.exe`。

use crate::prelude::*;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};

const MAX_UPDATE_ZIP: u64 = 256 * 1024 * 1024;
const MAX_UPDATE_EXE: u64 = 512 * 1024 * 1024;

/// GitHub 仓库（公开 Release）：The-LiYu/Glaze
const API_LATEST: &str = "https://api.github.com/repos/The-LiYu/Glaze/releases/latest";
/// 依次尝试的 GitHub Release 下载加速站，最后回退到 GitHub 原始地址
const RELEASE_ACCELERATORS: [&str; 3] = [
    "https://gh-proxy.com/",
    "https://ghproxy.net/",
    "https://ghfast.top/",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Release {
    /// 归一化版本号，如 `1.2.0`（已去掉前导 v）
    pub version: String,
    /// Release 原始 tag，如 `v1.2.0`
    pub tag: String,
    pub notes: String,
    pub zip_name: String,
    pub zip_url: String,
    pub sha_url: Option<String>,
    /// GitHub 资产自带的 digest（`sha256:<hex>`），没传 .sha256 资产时兜底
    pub sha_digest: Option<String>,
    pub size: u64,
}

/// 解析 `v1.2.3` / `1.2.3` 这类版本号；预发布后缀（`-beta.1`）忽略，只看数字段
pub(crate) fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let t = s.trim().trim_start_matches(['v', 'V']);
    let core = t.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().unwrap_or("0").parse().ok()?;
    let patch = it.next().unwrap_or("0").parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 任一版本无法解析时不能确认升级方向。
pub(crate) fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse_version(latest), parse_version(current)), (Some(l), Some(c)) if l > c)
}

/// 从 `.sha256` 文本里取出第一个 64 位十六进制摘要（格式：`<hash>  <filename>`）
pub(crate) fn parse_sha_text(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

/// 当前 Windows 架构对应的资产后缀（x64 / x86 / arm64）
fn asset_arch() -> &'static str {
    if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

/// 从 GitHub release JSON 里挑出 Windows 更新包与校验信息
pub(crate) fn parse_release(v: &Value) -> Result<Release, String> {
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "Release 缺少 tag_name".to_string())?
        .to_string();
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if parse_version(&version).is_none() {
        return Err(format!("无法识别的版本号：{tag}"));
    }
    let notes = v.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let assets = v
        .get("assets")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "Release 没有资产列表".to_string())?;

    if !tag.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'+')) {
        return Err("Release 标签格式无效".into());
    }
    let zip_name = format!("Glaze-v{version}-windows-{}.zip", asset_arch());
    let asset = |name: &str| -> Result<Option<&Value>, String> {
        let mut matches = assets.iter().filter(|a| a["name"].as_str() == Some(name));
        let found = matches.next();
        if matches.next().is_some() {
            return Err(format!("Release 包含重复资产：{name}"));
        }
        if let Some(item) = found {
            let url = format!("https://github.com/The-LiYu/Glaze/releases/download/{tag}/{name}");
            if item["browser_download_url"].as_str() != Some(url.as_str()) {
                return Err(format!("Release 资产地址不匹配：{name}"));
            }
        }
        Ok(found)
    };
    let zip = asset(&zip_name)?.ok_or_else(|| format!("Release 缺少 {zip_name}"))?;
    let zip_url = zip["browser_download_url"].as_str().unwrap().to_owned();
    let sha_url = asset(&format!("{zip_name}.sha256"))?
        .and_then(|a| a["browser_download_url"].as_str()).map(str::to_owned);
    let sha_digest = match &zip["digest"] {
        Value::Null => None,
        Value::String(d) => Some(d.strip_prefix("sha256:")
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| "Release SHA256 无效".to_string())?.to_ascii_lowercase()),
        _ => return Err("Release 摘要格式无效".into()),
    };
    if sha_digest.is_none() && sha_url.is_none() {
        return Err("Release 没有提供匹配的 SHA256 校验信息".into());
    }
    let size = zip["size"].as_u64().filter(|n| (1..=MAX_UPDATE_ZIP).contains(n))
        .ok_or_else(|| "更新包大小无效或超过 256 MiB".to_string())?;

    Ok(Release { version, tag, notes, zip_name, zip_url, sha_url, sha_digest, size })
}

/// 查 GitHub 最新 Release（同步，调用方放后台线程）
pub(crate) fn check_latest() -> Result<Release, String> {
    #[cfg(not(windows))]
    {
        return Err("当前平台暂不支持自动更新，请到 GitHub Releases 手动下载新版".into());
    }
    #[cfg(windows)]
    {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;
    rt.block_on(async {
        let resp = net::proxy_client()
            .get(API_LATEST)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("无法连接 GitHub：{e}"))?;
        if resp.url().scheme() != "https" {
            return Err("更新清单需要 HTTPS".into());
        }
        let status = resp.status();
        if status.as_u16() == 404 {
            return Err("找不到 Release：仓库可能尚未公开或还没有发布 Release".into());
        }
        if status.as_u16() == 403 || status.as_u16() == 429 {
            return Err("GitHub API 拒绝请求（可能触发速率限制，稍后再试）".into());
        }
        if !status.is_success() {
            return Err(format!("GitHub API 返回 HTTP {status}"));
        }
        let bytes = net::bounded_body(resp, 2 * 1024 * 1024).await?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|e| format!("解析 Release 信息失败：{e}"))?;
        parse_release(&v)
    })
    }
}

fn sha256_of_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    sha256_reader(&mut f)
}

fn sha256_reader(f: &mut impl Read) -> Result<String, String> {
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

/// 从已校验的压缩包解出程序，记录解压时的摘要以便提交前回读核对。
fn extract_exe_from_zip(file: &mut std::fs::File, dest: &Path) -> Result<Staged, String> {
    file.rewind().map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("更新包不是有效的 zip：{e}"))?;
    let name = {
        let mut names = archive.file_names().filter(|n| n.eq_ignore_ascii_case("Glaze.exe"));
        let name = names.next().ok_or_else(|| "更新包根目录没有 Glaze.exe".to_string())?.to_owned();
        if names.next().is_some() {
            return Err("更新包中 Glaze.exe 不唯一".into());
        }
        name
    };
    let mut entry = archive.by_name(&name).map_err(|e| format!("读取 Glaze.exe 失败：{e}"))?;
    let size = entry.size();
    if !entry.is_file() || entry.is_symlink() || !(1..=MAX_UPDATE_EXE).contains(&size) {
        return Err("更新程序类型或大小无效".into());
    }
    Staged::write_exact(dest, &mut entry, size)
}

fn fetch_sha_text(url: &str) -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;
    rt.block_on(async {
        let resp = net::proxy_client()
            .get(url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("下载校验文件失败：{e}"))?;
        if resp.url().scheme() != "https" {
            return Err("更新校验文件需要 HTTPS".into());
        }
        if !resp.status().is_success() {
            return Err(format!("下载校验文件失败：HTTP {}", resp.status()));
        }
        let bytes = net::bounded_body(resp, 4096).await?;
        String::from_utf8(bytes).map_err(|e| format!("读取校验文件失败：{e}"))
    })
}

fn release_download_sources_for(url: &str, proxy_enabled: bool) -> Vec<String> {
    let mut sources = Vec::with_capacity(RELEASE_ACCELERATORS.len() + 1);
    if proxy_enabled {
        sources.push(url.to_string());
        if url.starts_with("https://github.com/") {
            sources.extend(RELEASE_ACCELERATORS.iter().map(|prefix| format!("{prefix}{url}")));
        }
    } else {
        if url.starts_with("https://github.com/") {
            sources.extend(RELEASE_ACCELERATORS.iter().map(|prefix| format!("{prefix}{url}")));
        }
        sources.push(url.to_string());
    }
    sources
}

#[cfg(test)]
fn release_download_sources(url: &str) -> Vec<String> {
    release_download_sources_for(url, false)
}

/// 取期望的 SHA256：优先用 GitHub API 返回的资产 digest；缺失时从 GitHub 下载 `.sha256`。
fn expected_sha256(rel: &Release) -> Result<String, String> {
    if let Some(d) = &rel.sha_digest {
        return Ok(d.clone());
    }
    if let Some(url) = &rel.sha_url {
        let text = fetch_sha_text(url)?;
        return parse_asset_sha(&text, &rel.zip_name).ok_or_else(|| "校验文件格式或文件名不匹配".to_string());
    }
    Err("Release 没有提供 SHA256 校验信息".into())
}

fn parse_asset_sha(text: &str, name: &str) -> Option<String> {
    let mut tokens = text.split_whitespace().skip(1);
    if let Some(file) = tokens.next() {
        if file.strip_prefix('*').unwrap_or(file) != name || tokens.next().is_some() {
            return None;
        }
    }
    parse_sha_text(text)
}

/// 下载到独占创建的临时文件，校验和解压均使用原句柄。
fn download_source<F: FnMut(u64, u64)>(
    rt: &tokio::runtime::Runtime,
    url: &str,
    f: &mut std::fs::File,
    total: u64,
    on_prog: &mut F,
) -> Result<(), String> {
    on_prog(0, total);
    rt.block_on(async {
        let resp = net::proxy_client()
            .get(url)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|e| format!("下载更新包失败：{e}"))?;
        if resp.url().scheme() != "https" {
            return Err("下载更新包需要 HTTPS".into());
        }
        if resp.status() != reqwest::StatusCode::OK {
            return Err(format!("下载更新包失败：HTTP {}", resp.status()));
        }
        if !(1..=MAX_UPDATE_ZIP).contains(&total) || resp.content_length().is_some_and(|n| n != total) {
            return Err("更新包长度与 Release 不符".into());
        }
        let mut got = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("下载更新包中断：{e}"))?;
            if chunk.len() as u64 > total - got {
                return Err("更新包超过声明长度".into());
            }
            f.write_all(&chunk).map_err(|e| format!("写入更新包失败：{e}"))?;
            got += chunk.len() as u64;
            on_prog(got, total);
        }
        f.flush().map_err(|e| format!("写入更新包失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步更新包失败：{e}"))?;
        if got != total {
            return Err(format!("更新包下载不完整（{} / {} 字节）", got, total));
        }
        Ok(())
    })
}

/// 校验下载包后在启动器同目录独占创建暂存文件。
///
/// `on_prog(已下载字节, 总字节)` 用于刷新界面进度。
pub(crate) fn download_and_stage<F: FnMut(u64, u64)>(
    rel: &Release,
    mut on_prog: F,
) -> Result<Staged, String> {
    if !is_newer(&rel.version, env!("CARGO_PKG_VERSION")) {
        return Err("无法确认目标为更新版本".into());
    }
    let expected = expected_sha256(rel)?;
    let dir = paths::cache_dir().join("update");
    let cur = std::env::current_exe().map_err(|e| format!("无法定位启动器：{e}"))?;
    let staged = cur.with_file_name(format!(".glaze-{}.new", uuid::Uuid::new_v4()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;

    let mut last_err = "下载更新包失败".to_string();
    for url in release_download_sources_for(&rel.zip_url, net::proxy_enabled()) {
        let path = dir.join(format!("{}.zip.part", uuid::Uuid::new_v4()));
        if !crate::cache::safe_target(&path) {
            return Err("更新缓存路径无效".into());
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新缓存目录失败：{e}"))?;
        let mut options = std::fs::File::options();
        options.create_new(true).read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0).custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE);
        }
        let mut file = options.open(&path).map_err(|e| format!("创建更新包失败：{e}"))?;
        #[cfg(unix)]
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        if let Err(e) = download_source(&rt, &url, &mut file, rel.size, &mut on_prog) {
            last_err = e;
            continue;
        }
        file.rewind().map_err(|e| e.to_string())?;
        if sha256_reader(&mut file)? != expected {
            last_err = "更新包 SHA256 校验失败".into();
            continue;
        }
        return extract_exe_from_zip(&mut file, &staged);
    }
    Err(last_err)
}

mod transaction;
pub(crate) use transaction::{apply_update, confirm_startup, take_receipt};
use transaction::Staged;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn version_compare_handles_prefix_and_suffix() {
        assert_eq!(parse_version("v1.0.9"), Some((1, 0, 9)));
        assert_eq!(parse_version("1.1.0-beta.1"), Some((1, 1, 0)));
        assert!(is_newer("v1.1.0", "1.0.9"));
        assert!(!is_newer("v1.1.0", "1.1.0"));
        assert!(!is_newer("1.0.9", "1.1.0"));
        assert!(is_newer("1.2.0", "1.1.99"));
        assert!(!is_newer("unknown", "1.1.99"));
    }

    #[test]
    fn parses_sha256_text() {
        let h = "143617194c06e17cf1c1cb0c86d3bf5a5a3d2449af2c72e42f4e13d0e233bd88";
        assert_eq!(parse_sha_text(&format!("{h}  Glaze-v1.1.0-windows-x64.zip\n")), Some(h.to_string()));
        assert_eq!(parse_sha_text("not-a-hash  file.zip"), None);
        assert_eq!(parse_sha_text(""), None);
    }

    #[test]
    fn parses_release_json_and_picks_zip_and_sha() {
        let name = format!("Glaze-v1.2.0-windows-{}.zip", asset_arch());
        let url = format!("https://github.com/The-LiYu/Glaze/releases/download/v1.2.0/{name}");
        let digest = "AB".repeat(32);
        let mut v = serde_json::json!({
            "tag_name": "v1.2.0",
            "assets": [
                {"name": format!("{name}.sha256"), "browser_download_url": format!("{url}.sha256")},
                {"name": name, "browser_download_url": url, "size": 1234, "digest": format!("sha256:{digest}")}
            ]
        });
        let r = parse_release(&v).unwrap();
        assert_eq!(r.version, "1.2.0");
        assert_eq!(r.zip_name, name);
        assert_eq!(r.zip_url, url);
        assert_eq!(r.sha_url, Some(format!("{url}.sha256")));
        assert_eq!(r.sha_digest, Some(digest.to_ascii_lowercase()));
        assert_eq!(r.size, 1234);
        assert!(parse_asset_sha(&format!("{digest} *{name}"), &name).is_some());
        assert!(parse_asset_sha(&format!("{digest} other.zip"), &name).is_none());
        v["assets"][1]["digest"] = "sha256:abcd".into();
        assert!(parse_release(&v).is_err());
        v["assets"][1]["digest"] = Value::Null;
        assert!(parse_release(&v).is_ok());
        v["assets"][1]["size"] = (MAX_UPDATE_ZIP + 1).into();
        assert!(parse_release(&v).is_err());
        v["assets"][1]["size"] = MAX_UPDATE_ZIP.into();
        assert!(parse_release(&v).is_ok());
        v["assets"][0]["name"] = "other.zip.sha256".into();
        assert!(parse_release(&v).is_err());
        v["tag_name"] = "v1.2.1".into();
        assert!(parse_release(&v).is_err());
    }

    #[test]
    fn release_download_sources_try_accelerators_then_github() {
        assert_eq!(
            release_download_sources("https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip"),
            [
                "https://gh-proxy.com/https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                "https://ghproxy.net/https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                "https://ghfast.top/https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                "https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
            ]
        );
        assert_eq!(
            release_download_sources("https://example.com/Glaze.zip"),
            ["https://example.com/Glaze.zip"]
        );
        assert_eq!(
            release_download_sources_for(
                "https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                true
            ),
            [
                "https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                "https://gh-proxy.com/https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                "https://ghproxy.net/https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
                "https://ghfast.top/https://github.com/The-LiYu/Glaze/releases/download/v1.0.1/Glaze.zip",
            ]
        );
    }

    #[test]
    fn release_without_windows_zip_is_rejected() {
        let v: Value = serde_json::from_str(r#"{"tag_name":"v1.2.0","assets":[]}"#).unwrap();
        assert!(parse_release(&v).is_err());
    }

    #[test]
    fn extracts_glaze_exe_from_zip() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("Temp").join("glaze-update-extract-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("a.zip");
        {
            let f = std::fs::File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let opt = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            w.start_file("Glaze.exe", opt).unwrap();
            w.write_all(b"MZhello").unwrap();
            w.start_file("README.md", opt).unwrap();
            w.write_all(b"readme").unwrap();
            w.finish().unwrap();
        }
        let dest = dir.join("Glaze.new.exe");
        let staged = extract_exe_from_zip(&mut std::fs::File::open(&zip_path).unwrap(), &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZhello");
        drop(staged);
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
