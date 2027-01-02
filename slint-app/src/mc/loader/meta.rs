//! loader 的子模块：meta

use super::*;

/// 「数字段」比较，`47.10.1` > `47.4.29`
pub(crate) fn ver_key(s: &str) -> Vec<u64> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

pub(crate) fn cmp_ver_desc(a: &str, b: &str) -> std::cmp::Ordering {
    ver_key(b).cmp(&ver_key(a))
}

/// 从 Forge 的 maven-metadata.xml 里挑出属于某个原版的加载器版本（新的在前）
pub(crate) fn parse_forge_metadata(xml: &str, mc: &str) -> Vec<String> {
    let prefix = format!("{mc}-");
    let mut out: Vec<String> = Vec::new();
    for chunk in xml.split("<version>").skip(1) {
        let Some(end) = chunk.find("</version>") else { continue };
        let full = chunk[..end].trim();
        let Some(rest) = full.strip_prefix(&prefix) else { continue };
        let starts_digit = rest.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if rest.is_empty() || !starts_digit {
            continue;
        }
        if !out.iter().any(|v| v == rest) {
            out.push(rest.to_string());
        }
    }
    out.sort_by(|a, b| cmp_ver_desc(a, b));
    out
}

pub(crate) fn meta_cache_path(key: &str) -> PathBuf {
    paths::cache_dir().join("loader-meta").join(key)
}

/// 读缓存；第二个返回值表示是否还在有效期内
pub(crate) fn read_meta_cache(key: &str, ttl: Duration) -> Option<(String, bool)> {
    install::safe_fs::validate_segment(key).ok()?;
    let path = meta_cache_path(key);
    let text = net::read_metadata_text(&path).ok()?;
    let fresh = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|age| age < ttl)
        .unwrap_or(false);
    Some((text, fresh))
}

pub(crate) fn write_meta_cache(key: &str, text: &str) {
    if install::safe_fs::validate_segment(key).is_err() {
        return;
    }
    let path = meta_cache_path(key);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = install::safe_fs::write_atomic(&path, text.as_bytes());
}

pub(crate) async fn fetch_text(url: &str) -> Result<String, String> {
    let resp = net::proxy_client()
        .get(url)
        .timeout(META_TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if url.starts_with("https://") && resp.url().scheme() != "https" {
        return Err("加载器元数据地址发生 HTTPS 降级".into());
    }
    let bytes = net::bounded_body(resp, net::MAX_METADATA_BYTES).await?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// 给加载器元数据地址配上一组国内候选（原创地址也保留，一起竞速）
pub(crate) fn cn_loader_candidates(url: &str) -> Vec<String> {
    // Forge / NeoForge 的 maven 树：三所高校镜像同步了 bmclapi 的 maven 目录
    if let Some(path) = url
        .strip_prefix("https://maven.minecraftforge.net")
        .or_else(|| url.strip_prefix("https://maven.neoforged.net/releases"))
    {
        return CN_LOADER_MIRRORS
            .iter()
            .map(|base| format!("{base}{path}"))
            .collect();
    }
    // Fabric：官方 meta 只有 bmclapi 代理（高校镜像没同步 fabric-meta）
    if let Some(path) = url.strip_prefix("https://meta.fabricmc.net") {
        return vec![format!("{BMCLAPI_FABRIC_META}{path}")];
    }
    // Quilt：bmclapi 与高校镜像都没有 quilt-meta，只能走官方
    Vec::new()
}

/// 镜像与官方同时打，取最先成功的那份；全挂再重来一轮
/// （BMCLAPI 的存储节点是随机分配的，撞到挂掉的节点重试一次多半就好了）
pub(crate) async fn get_text_via(mirror: &Mirror, url: &str) -> Result<String, String> {
    let mut urls = cn_loader_candidates(url);
    urls.extend(mirror.candidates(url));
    let mut seen: Vec<String> = Vec::new();
    urls.retain(|u| {
        if seen.contains(u) {
            false
        } else {
            seen.push(u.clone());
            true
        }
    });
    let mut errors: Vec<String> = Vec::new();
    for _round in 0..2 {
        if urls.len() == 1 {
            match fetch_text(&urls[0]).await {
                Ok(text) => return Ok(text),
                Err(e) => errors.push(format!("{} → {e}", urls[0])),
            }
            continue;
        }
        let mut racing = FuturesUnordered::new();
        for candidate in urls.clone() {
            racing.push(async move {
                let result = fetch_text(&candidate).await;
                (candidate, result)
            });
        }
        while let Some((candidate, result)) = racing.next().await {
            match result {
                Ok(text) => return Ok(text),
                Err(e) => errors.push(format!("{candidate} → {e}")),
            }
        }
    }
    Err(format!("请求失败 {url}：{}", errors.join("；")))
}

/// 取加载器元数据文本：缓存优先，失败时退回旧缓存
pub(crate) async fn meta_text(key: &str, ttl: Duration, mirror: &Mirror, url: &str) -> Result<String, String> {
    if let Some((text, fresh)) = read_meta_cache(key, ttl) {
        if fresh {
            return Ok(text);
        }
    }
    match get_text_via(mirror, url).await {
        Ok(text) => {
            write_meta_cache(key, &text);
            Ok(text)
        }
        Err(e) => match read_meta_cache(key, ttl) {
            Some((text, _)) => Ok(text),
            None => Err(e),
        },
    }
}

pub(crate) async fn forge_versions(mirror: &Mirror, mc: &str) -> Result<Vec<String>, String> {
    if let Ok(xml) = meta_text("forge-maven-metadata.xml", META_TTL, mirror, FORGE_METADATA).await {
        let list = parse_forge_metadata(&xml, mc);
        if !list.is_empty() {
            return Ok(list);
        }
    }
    // 兜底：promotions 只有 latest / recommended 两条
    let promos: Promotions = net::get_json(mirror, FORGE_PROMOTIONS).await?;
    let mut out = Vec::new();
    for key in ["latest", "recommended"] {
        if let Some(v) = promos.promos.get(&format!("{mc}-{key}")) {
            if !out.iter().any(|x: &String| x == v) {
                out.push(v.clone());
            }
        }
    }
    if out.is_empty() {
        return Err(format!("Forge 没有支持 {mc} 的版本"));
    }
    Ok(out)
}

pub(crate) async fn profile_versions(mirror: &Mirror, kind: Kind, mc: &str) -> Result<Vec<String>, String> {
    let base = match kind {
        Kind::Fabric => FABRIC_META,
        Kind::Quilt => QUILT_META,
        Kind::Forge | Kind::NeoForge => return Err(format!("{} 不用 profile 接口", kind.label())),
    };
    // 缓存按「加载器 + 原版号」分开：同一个原版反复切换类型就不用重下了
    let url = format!("{base}/{mc}");
    let key = format!("{}-loader-{mc}.json", kind.name());
    let text = meta_text(&key, PROFILE_TTL, mirror, &url).await?;
    let entries: Vec<LoaderEntry> =
        serde_json::from_str(&text).map_err(|e| format!("解析 {} 版本列表失败：{e}", kind.label()))?;
    let mut pairs: Vec<(String, bool)> = entries
        .into_iter()
        .map(|e| (e.loader.version, e.loader.stable.unwrap_or(false)))
        .collect();
    if pairs.is_empty() {
        return Err(format!("{} 没有支持 {mc} 的版本", kind.label()));
    }
    // 稳定版在前，同组内新版本在前
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_ver_desc(&a.0, &b.0)));
    Ok(pairs.into_iter().map(|(v, _)| v).collect())
}

/// NeoForge 的 maven 坐标与版本前缀。
///
/// - 1.20.1 走遗留包 `net/neoforged/forge`，版本号形如 `1.20.1-47.1.106`
/// - 1.20.2 起走 `net/neoforged/neoforge`，版本号直接是 `20.2.88` / `21.1.268` / `26.3.0.118`
///   （即「原版号去掉开头的 1.」；`1.21` 这种两段原版对应 `21.0.x`）
pub(crate) fn neoforge_package(mc: &str) -> (&'static str, String) {
    if mc == "1.20.1" {
        return ("forge", "1.20.1-".to_string());
    }
    let rest = mc.strip_prefix("1.").unwrap_or(mc);
    if rest.contains('.') {
        ("neoforge", format!("{rest}."))
    } else {
        ("neoforge", format!("{rest}.0."))
    }
}

pub(crate) fn parse_neoforge_metadata(xml: &str, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for chunk in xml.split("<version>").skip(1) {
        let Some(end) = chunk.find("</version>") else { continue };
        let full = chunk[..end].trim();
        let Some(rest) = full.strip_prefix(prefix) else { continue };
        let starts_digit = rest.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false);
        if rest.is_empty() || !starts_digit {
            continue;
        }
        // 前缀只是筛选用，存下来的必须是完整版本号：installer 地址里就是它
        // （现代版 `21.1.268`，遗留版 `1.20.1-47.1.106`）
        let value = full.to_string();
        if !out.iter().any(|v| v == &value) {
            out.push(value);
        }
    }
    out.sort_by(|a, b| cmp_ver_desc(a, b));
    out
}

pub(crate) async fn neoforge_versions(mirror: &Mirror, mc: &str) -> Result<Vec<String>, String> {
    let (package, prefix) = neoforge_package(mc);
    let url = format!("{NEOFORGE_MAVEN}/{package}/maven-metadata.xml");
    let key = format!("neoforge-{package}-metadata.xml");
    let xml = meta_text(&key, META_TTL, mirror, &url).await?;
    let list = parse_neoforge_metadata(&xml, &prefix);
    if list.is_empty() {
        return Err(format!("NeoForge 没有支持 {mc} 的版本"));
    }
    Ok(list)
}

#[derive(Deserialize)]
pub(crate) struct LoaderEntry {
    pub(crate) loader: LoaderVersion,
}

#[derive(Deserialize)]
pub(crate) struct LoaderVersion {
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) stable: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct Promotions {
    #[serde(default)]
    pub(crate) promos: HashMap<String, String>,
}

