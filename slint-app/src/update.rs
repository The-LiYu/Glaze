//! 启动器自动更新：查 GitHub 最新 Release、下载 zip、校验 SHA256、替换 exe 并重启。
//!
//! Release 约定（见 scripts/package-release.ps1）：
//! 资产 `Glaze-v<ver>-windows-x64.zip`，同目录附 `Glaze-v<ver>-windows-x64.zip.sha256`，
//! zip 根目录含 `Glaze.exe`。

use crate::prelude::*;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

/// GitHub 仓库（公开 Release）：The-LiYu/Glaze
const API_LATEST: &str = "https://api.github.com/repos/The-LiYu/Glaze/releases/latest";
/// Gitee 镜像仓库：用于国内下载更新包
const GITEE_REPO: &str = "https://gitee.com/The_Liyu/glaze";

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

/// latest 是否比 current 新；任何一边解析失败时退化为字符串不等判断
pub(crate) fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => {
            let l = latest.trim().trim_start_matches(['v', 'V']);
            let c = current.trim().trim_start_matches(['v', 'V']);
            !l.is_empty() && l != c
        }
    }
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

    let mut zip: Option<&Value> = None;
    let mut sha_asset: Option<&Value> = None;
    let suffix = format!("-windows-{}.zip", asset_arch());
    let exact_zip = format!("Glaze-{tag}{suffix}");
    for a in assets {
        let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
        if name.starts_with("Glaze-v") && name.ends_with(&suffix) {
            // 优先精确匹配当前 tag 的包名
            if name == exact_zip {
                zip = Some(a);
                break;
            }
            if zip.is_none() {
                zip = Some(a);
            }
        }
    }
    let Some(zip) = zip else {
        return Err(format!("Release {tag} 里找不到当前架构的 Windows 压缩包（{suffix}）"));
    };
    let zip_name = zip.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let zip_url = zip.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if zip_url.is_empty() {
        return Err("压缩包缺少下载地址".into());
    }
    for a in assets {
        let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
        if name == format!("{zip_name}.sha256") {
            sha_asset = Some(a);
            break;
        }
        if sha_asset.is_none() && name.ends_with(".sha256") {
            sha_asset = Some(a);
        }
    }
    let sha_url = sha_asset
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let sha_digest = zip
        .get("digest")
        .and_then(|x| x.as_str())
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(|s| s.to_ascii_lowercase());
    let size = zip.get("size").and_then(|x| x.as_u64()).unwrap_or(0);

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
        let resp = net::client()
            .get(API_LATEST)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("无法连接 GitHub：{e}"))?;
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
        let v: Value = resp.json().await.map_err(|e| format!("解析 Release 信息失败：{e}"))?;
        parse_release(&v)
    })
    }
}

fn sha256_of_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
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

/// 从 zip 里抽出 `Glaze.exe` 到 `dest`；返回写入的字节数
pub(crate) fn extract_exe_from_zip(zip_path: &Path, dest: &Path) -> Result<u64, String> {
    let f = std::fs::File::open(zip_path).map_err(|e| format!("打开更新包失败：{e}"))?;
    let mut archive = zip::ZipArchive::new(f).map_err(|e| format!("更新包不是有效的 zip：{e}"))?;
    let mut found: Option<String> = None;
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| format!("读取更新包失败：{e}"))?;
        let name = entry.name().replace('\\', "/");
        let base = name.rsplit('/').next().unwrap_or("");
        if base.eq_ignore_ascii_case("Glaze.exe") {
            found = Some(entry.name().to_string());
            break;
        }
    }
    let Some(entry_name) = found else {
        return Err("更新包里没有 Glaze.exe".into());
    };
    let mut entry = archive
        .by_name(&entry_name)
        .map_err(|e| format!("读取更新包里的 Glaze.exe 失败：{e}"))?;
    let mut out = std::fs::File::create(dest).map_err(|e| format!("写入新版本失败：{e}"))?;
    let n = std::io::copy(&mut entry, &mut out).map_err(|e| format!("解压 Glaze.exe 失败：{e}"))?;
    out.sync_all().ok();
    if n == 0 {
        let _ = std::fs::remove_file(dest);
        return Err("更新包里的 Glaze.exe 是空文件".into());
    }
    Ok(n)
}

fn fetch_sha_text(url: &str) -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;
    rt.block_on(async {
        let resp = net::client()
            .get(url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| format!("下载校验文件失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载校验文件失败：HTTP {}", resp.status()));
        }
        resp.text().await.map_err(|e| format!("读取校验文件失败：{e}"))
    })
}

/// Gitee 镜像下指定发行版附件的地址
fn gitee_mirror_url(rel: &Release, file_name: &str) -> String {
    format!("{GITEE_REPO}/releases/download/{}/{}", rel.tag, file_name)
}

/// 取期望的 SHA256：优先用 GitHub API 返回的资产 digest，避免再走一次代理访问；
/// 没有 digest 时依次尝试 Gitee 镜像和 GitHub 的 `.sha256` 附件。
fn expected_sha256(rel: &Release) -> Result<String, String> {
    if let Some(d) = &rel.sha_digest {
        return Ok(d.clone());
    }
    let mut last_err = None;
    if let Some(url) = &rel.sha_url {
        let mirror_url = gitee_mirror_url(rel, &format!("{}.sha256", rel.zip_name));
        for candidate in [mirror_url.as_str(), url.as_str()] {
            match fetch_sha_text(candidate).and_then(|text| {
                parse_sha_text(&text).ok_or_else(|| "校验文件格式不正确".to_string())
            }) {
                Ok(hash) => return Ok(hash),
                Err(e) => last_err = Some(e),
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "Release 没有提供 SHA256 校验信息".into()))
}

/// 单连接下载一个地址到 `dest`，完成后校验长度
fn download_source<F: FnMut(u64, u64)>(
    rt: &tokio::runtime::Runtime,
    url: &str,
    dest: &Path,
    total_hint: u64,
    on_prog: &mut F,
) -> Result<(), String> {
    on_prog(0, total_hint);
    rt.block_on(async {
        let resp = net::client()
            .get(url)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|e| format!("下载更新包失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载更新包失败：HTTP {}", resp.status()));
        }
        let total = resp
            .content_length()
            .filter(|n| *n > 0)
            .unwrap_or(total_hint);
        let mut f = std::fs::File::create(dest).map_err(|e| format!("创建更新包文件失败：{e}"))?;
        let mut got = 0u64;
        on_prog(0, total);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("下载更新包中断：{e}"))?;
            f.write_all(&chunk).map_err(|e| format!("写入更新包失败：{e}"))?;
            got += chunk.len() as u64;
            on_prog(got, total);
        }
        f.flush().map_err(|e| format!("写入更新包失败：{e}"))?;
        f.sync_all().ok();
        if got == 0 {
            return Err("下载到的更新包是空的".into());
        }
        if total > 0 && got != total {
            return Err(format!("更新包下载不完整（{} / {} 字节）", got, total));
        }
        Ok(())
    })
}

/// 下载更新 zip 到缓存目录、校验 SHA256、抽出 `Glaze.new.exe`；返回待替换的新 exe 路径。
///
/// `on_prog(已下载字节, 总字节)` 用于刷新界面进度。
pub(crate) fn download_and_stage<F: FnMut(u64, u64)>(
    rel: &Release,
    mut on_prog: F,
) -> Result<PathBuf, String> {
    let dir = paths::cache_dir().join("update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新缓存目录失败：{e}"))?;

    let expected = expected_sha256(rel)?;

    let zip_path = dir.join(&rel.zip_name);
    let part_path = dir.join(format!("{}.part", rel.zip_name));
    let _ = std::fs::remove_file(&zip_path);
    let _ = std::fs::remove_file(&part_path);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;

    // Gitee 镜像不支持 Range，直接单连接；失败或校验不对再回退 GitHub
    let mut sources = vec![gitee_mirror_url(rel, &rel.zip_name)];
    if rel.zip_url != sources[0] {
        sources.push(rel.zip_url.clone());
    }
    let mut last_err = None;
    let mut ready = false;
    for url in &sources {
        if let Err(e) = download_source(&rt, url, &part_path, rel.size, &mut on_prog) {
            log_warn!("更新包下载失败（{url}）：{e}");
            let _ = std::fs::remove_file(&part_path);
            last_err = Some(e);
            continue;
        }
        match sha256_of_file(&part_path) {
            Ok(actual) if actual == expected => {
                std::fs::rename(&part_path, &zip_path)
                    .map_err(|e| format!("保存更新包失败：{e}"))?;
                ready = true;
                break;
            }
            Ok(actual) => {
                let _ = std::fs::remove_file(&part_path);
                let msg = format!(
                    "更新包校验失败（SHA256 不匹配），已丢弃下载内容。期望 {expected}，实际 {actual}"
                );
                log_warn!("{msg}（{url}）");
                last_err = Some(msg);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&part_path);
                last_err = Some(e);
            }
        }
    }
    if !ready {
        return Err(last_err.unwrap_or_else(|| "下载更新包失败".into()));
    }

    let staged = dir.join("Glaze.new.exe");
    match extract_exe_from_zip(&zip_path, &staged) {
        Ok(_) => {}
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(&zip_path);
            return Err(e);
        }
    }
    let _ = std::fs::remove_file(&zip_path);
    Ok(staged)
}

/// 用已解压的新 exe 替换当前进程文件；返回当前 exe 路径（用于重启）
pub(crate) fn apply_update(staged: &Path) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| format!("无法定位当前启动器：{e}"))?;
    let file_name = cur
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "Glaze.exe".into());
    let old = cur.with_file_name(format!("{file_name}.old"));
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
    // Windows 上正在运行的 exe 不能覆盖，但可以改名；先把旧文件挪开，再写入新文件
    std::fs::rename(&cur, &old)
        .map_err(|e| format!("无法替换正在运行的启动器（{}）：{e}", cur.display()))?;
    if let Err(e) = std::fs::copy(staged, &cur) {
        let _ = std::fs::rename(&old, &cur);
        return Err(format!("写入新版本失败，已还原旧版本：{e}"));
    }
    let _ = std::fs::remove_file(staged);
    Ok(cur)
}

/// 启动时清掉上次更新留下的 `*.old`
pub(crate) fn cleanup_old_exe() {
    let Ok(cur) = std::env::current_exe() else { return };
    let Some(file_name) = cur.file_name().map(|n| n.to_string_lossy().to_string()) else { return };
    let old = cur.with_file_name(format!("{file_name}.old"));
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
}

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
        let v: Value = serde_json::from_str(
            r#"{
              "tag_name": "v1.2.0",
              "body": "notes",
              "assets": [
                {"name": "Glaze-v1.2.0-windows-x64.zip.sha256", "browser_download_url": "https://x/sha", "size": 96},
                {"name": "Glaze-v1.2.0-windows-x64.zip", "browser_download_url": "https://x/zip", "size": 1234, "digest": "sha256:ABCD"}
              ]
            }"#,
        )
        .unwrap();
        let r = parse_release(&v).unwrap();
        assert_eq!(r.version, "1.2.0");
        assert_eq!(r.tag, "v1.2.0");
        assert_eq!(r.zip_name, "Glaze-v1.2.0-windows-x64.zip");
        assert_eq!(r.zip_url, "https://x/zip");
        assert_eq!(r.sha_url.as_deref(), Some("https://x/sha"));
        assert_eq!(r.sha_digest.as_deref(), Some("abcd"));
        assert_eq!(r.size, 1234);
        assert!(is_newer(&r.version, "1.1.0"));
    }

    #[test]
    fn builds_gitee_mirror_url() {
        let rel = Release {
            version: "1.0.1".into(),
            tag: "v1.0.1".into(),
            notes: String::new(),
            zip_name: "Glaze-v1.0.1-windows-x64.zip".into(),
            zip_url: "https://github.com/x/y.zip".into(),
            sha_url: None,
            sha_digest: None,
            size: 1,
        };
        assert_eq!(
            gitee_mirror_url(&rel, "Glaze-v1.0.1-windows-x64.zip"),
            "https://gitee.com/The_Liyu/glaze/releases/download/v1.0.1/Glaze-v1.0.1-windows-x64.zip"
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
        let n = extract_exe_from_zip(&zip_path, &dest).unwrap();
        assert_eq!(n, 7);
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZhello");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
