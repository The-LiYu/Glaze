//! Modrinth 资源搜索与下载（v2 API）。
//!
//! 只做「搜索 → 选一个兼容文件 → 落到对应文件夹」，不解析依赖。
// 接口响应模型按官方文档保留完整字段，暂时没全部用上
#![allow(dead_code)]

use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

const API: &str = "https://api.modrinth.com/v2";

/// 资源页分类（与 UI 的 res-cat 一一对应）：0 模组 / 1 整合包 / 2 数据包 / 3 资源包 / 4 光影包
pub fn project_type(cat: i32) -> &'static str {
    match cat {
        1 => "modpack",
        2 => "datapack",
        3 => "resourcepack",
        4 => "shader",
        _ => "mod",
    }
}

/// 只有模组和整合包认加载器；其余类型在 Modrinth 上的 loaders 是 datapack / minecraft 之类
pub fn uses_loader(cat: i32) -> bool {
    matches!(cat, 0 | 1)
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Hit {
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub project_type: String,
    /// 只有 CurseForge 的命中会填：最近更新日期（yyyy-mm-dd）
    #[serde(skip)]
    pub updated: String,
}

#[derive(Deserialize, Default)]
struct SearchResp {
    #[serde(default)]
    hits: Vec<Hit>,
    /// 命中总数（翻页用，接口没有任何结果时会给 0）
    #[serde(default)]
    total_hits: u32,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct File {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub hashes: HashMap<String, String>,
    #[serde(default)]
    pub primary: bool,
}

/// 某个版本的依赖声明。`dependency_type`：required / optional / incompatible / embedded
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Dep {
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub dependency_type: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Version {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version_number: String,
    #[serde(default)]
    pub version_type: String,
    #[serde(default)]
    pub date_published: String,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub files: Vec<File>,
    #[serde(default)]
    pub dependencies: Vec<Dep>,
}

/// 详情页顶部要显示的项目信息
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Project {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub project_type: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub followers: u64,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub game_versions: Vec<String>,
}

/// 一次搜索的条件；`mc` / `loader` 为空表示不限
#[derive(Clone, Default, Debug)]
pub struct Query {
    pub cat: i32,
    pub text: String,
    pub mc: String,
    pub loader: String,
    /// 0 相关度 / 1 下载量 / 2 最新
    pub sort: i32,
}

fn sort_index(sort: i32) -> &'static str {
    match sort {
        1 => "downloads",
        2 => "newest",
        _ => "relevance",
    }
}

fn facets(q: &Query) -> String {
    let mut groups: Vec<String> = vec![format!("[\"project_type:{}\"]", project_type(q.cat))];
    if !q.mc.trim().is_empty() {
        groups.push(format!("[\"versions:{}\"]", q.mc.trim()));
    }
    if !q.loader.trim().is_empty() && uses_loader(q.cat) {
        groups.push(format!("[\"categories:{}\"]", q.loader.trim()));
    }
    format!("[{}]", groups.join(","))
}

pub async fn search(ua: &str, q: &Query, limit: u32) -> Result<Vec<Hit>, String> {
    Ok(search_page(ua, q, limit, 0).await?.0)
}

/// 带分页的搜索：返回 (本页结果, 总条数)。总条数用来算页数。
pub async fn search_page(
    ua: &str,
    q: &Query,
    limit: u32,
    offset: u32,
) -> Result<(Vec<Hit>, u32), String> {
    let params: Vec<(&str, String)> = vec![
        ("query", q.text.trim().to_string()),
        ("facets", facets(q)),
        ("index", sort_index(q.sort).to_string()),
        ("limit", limit.clamp(1, 50).to_string()),
        ("offset", offset.clamp(0, 10_000).to_string()),
    ];
    let resp = crate::net::client()
        .get(format!("{API}/search"))
        .header("User-Agent", ua)
        .query(&params)
        .send()
        .await
        .map_err(|e| format!("连不上 Modrinth：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 返回 HTTP {}", resp.status().as_u16()));
    }
    let body: SearchResp = resp
        .json()
        .await
        .map_err(|e| format!("解析搜索结果失败：{e}"))?;
    Ok((body.hits, body.total_hits))
}

fn is_png(bytes: &[u8]) -> bool {
    crate::auth::is_png_signature(bytes)
}

fn is_valid_bounded_png(bytes: &[u8]) -> bool {
    is_png(bytes)
        && crate::skin::decode_image_bounded(
            bytes,
            Some(image::ImageFormat::Png),
            crate::skin::MAX_ICON_BYTES,
            crate::skin::MAX_ICON_DIMENSION,
            crate::skin::MAX_ICON_ALLOC_BYTES,
        )
        .is_some()
}

/// 图标统一存成 PNG：Modrinth 多数图标是 webp，Slint 只认 png/jpeg
fn to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = crate::skin::decode_image_bounded(
        bytes,
        None,
        crate::skin::MAX_ICON_BYTES,
        crate::skin::MAX_ICON_DIMENSION,
        crate::skin::MAX_ICON_ALLOC_BYTES,
    )?
    .to_rgba8();
    let (w, h) = img.dimensions();
    let mut out: Vec<u8> = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().ok()?;
    wr.write_image_data(img.as_raw()).ok()?;
    drop(wr);
    Some(out)
}

/// 将项目 ID 安全映射到单层缓存文件名：
/// 正常 ID（如 Modrinth ID / `cf-<数字>`）直接保留 `<id>.png` 兼容旧缓存；
/// 非常规 ID 统一映射到 SHA-256 哈希文件名，始终停留在 `cache/icons/` 内。
fn safe_icon_cache_filename(key: &str) -> String {
    let trimmed = key.trim();
    let is_normal_id = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if is_normal_id {
        let candidate = format!("{trimmed}.png");
        if crate::mc::install::safe_fs::validate_segment(&candidate).is_ok() {
            return candidate;
        }
    }
    use sha2::{Digest, Sha256};
    format!("h-{:x}.png", Sha256::digest(key.as_bytes()))
}

/// 图标缓存文件路径（cache/icons/<safe-key>.png）
pub fn icon_cache_path(key: &str) -> PathBuf {
    crate::paths::cache_dir()
        .join("icons")
        .join(safe_icon_cache_filename(key))
}

/// 缓存里已有合法且未超限的 PNG 就直接用
pub fn cached_icon(path: &std::path::Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    // 早期版本直接把 webp 存成了 .png，读不到或超限就重下
    let data = crate::skin::read_file_bounded(path, crate::skin::MAX_ICON_BYTES).ok()?;
    if is_valid_bounded_png(&data) {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn save_icon_bytes_in(icons_dir: &std::path::Path, bytes: &[u8], key: &str) -> Option<PathBuf> {
    if key.trim().is_empty() || bytes.is_empty() || bytes.len() > crate::skin::MAX_ICON_BYTES {
        return None;
    }
    let path = icons_dir.join(safe_icon_cache_filename(key));
    std::fs::create_dir_all(icons_dir).ok()?;
    let data = if is_png(bytes) {
        if !is_valid_bounded_png(bytes) {
            return None;
        }
        bytes.to_vec()
    } else {
        to_png(bytes)?
    };
    crate::mc::install::safe_fs::write_atomic(&path, &data).ok()?;
    Some(path)
}

/// 任意图片字节 → 转成 PNG 落盘（Slint 只认 png/jpeg）
pub fn save_icon_bytes(bytes: &[u8], key: &str) -> Option<PathBuf> {
    save_icon_bytes_in(&crate::paths::cache_dir().join("icons"), bytes, key)
}

/// 图标落到缓存目录，返回本地路径（同一项目只下一次）
pub async fn fetch_icon(url: &str, project_id: &str) -> Option<PathBuf> {
    if url.trim().is_empty() || project_id.trim().is_empty() {
        return None;
    }
    let path = icon_cache_path(project_id);
    if let Some(p) = cached_icon(&path) {
        return Some(p);
    }
    tokio::fs::create_dir_all(path.parent()?).await.ok()?;
    let resp = crate::net::client()
        .get(url)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    let bytes = crate::net::bounded_body(resp, crate::skin::MAX_ICON_BYTES)
        .await
        .ok()?;
    save_icon_bytes(&bytes, project_id)
}

/// 按当前版本 / 加载器挑一个能用的文件。优先正式版，没有再退到测试版
#[cfg(test)]
pub async fn pick_file(ua: &str, project_id: &str, mc: &str, loader: &str, cat: i32) -> Result<File, String> {
    let mut req = crate::net::client()
        .get(format!("{API}/project/{project_id}/version"))
        .header("User-Agent", ua);
    if !mc.trim().is_empty() {
        req = req.query(&[("game_versions", format!("[\"{}\"]", mc.trim()))]);
    }
    if !loader.trim().is_empty() && uses_loader(cat) {
        req = req.query(&[("loaders", format!("[\"{}\"]", loader.trim()))]);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("连不上 Modrinth：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 返回 HTTP {}", resp.status().as_u16()));
    }
    let list: Vec<Version> = resp
        .json()
        .await
        .map_err(|e| format!("解析版本列表失败：{e}"))?;
    if list.is_empty() {
        let what = if mc.trim().is_empty() { "任何版本".to_string() } else { format!("Minecraft {mc}") };
        return Err(format!("这个项目没有适配 {what} 的文件"));
    }
    let mut versions = list;
    versions.sort_by_key(|v| match v.version_type.as_str() {
        "release" => 0,
        "beta" => 1,
        _ => 2,
    });
    for v in versions {
        if let Some(f) = pick_from(&v) {
            return Ok(f);
        }
    }
    Err("这个项目的版本里没有可下载的文件".into())
}

fn pick_from(v: &Version) -> Option<File> {
    if let Some(f) = v.files.iter().find(|f| f.primary && !f.url.is_empty()) {
        return Some(f.clone());
    }
    v.files.iter().find(|f| !f.url.is_empty()).cloned()
}

/// 项目详情（详情页顶部）
pub async fn project(ua: &str, id: &str) -> Result<Project, String> {
    let resp = crate::net::client()
        .get(format!("{API}/project/{id}"))
        .header("User-Agent", ua)
        .send()
        .await
        .map_err(|e| format!("连不上 Modrinth：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 返回 HTTP {}", resp.status().as_u16()));
    }
    resp.json::<Project>()
        .await
        .map_err(|e| format!("解析项目信息失败：{e}"))
}

/// 按文件的 sha1 反查它属于哪个项目（Mod 管理页跳详情用）。
/// Modrinth 上没收录这个文件（比如从 CurseForge 下的）就返回 None。
pub async fn project_of_file(ua: &str, sha1: &str) -> Option<String> {
    if sha1.trim().is_empty() {
        return None;
    }
    let resp = crate::net::client()
        .get(format!("{API}/version_file/{sha1}"))
        .header("User-Agent", ua)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Version = resp.json().await.ok()?;
    if v.project_id.is_empty() {
        None
    } else {
        Some(v.project_id)
    }
}

/// 批量取项目信息（前置模组列表用，一次请求拿完，不打 N 次）
pub async fn projects_by_ids(ua: &str, ids: &[String]) -> Result<Vec<Project>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let list = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string());
    let resp = crate::net::client()
        .get(format!("{API}/projects"))
        .query(&[("ids", list)])
        .header("User-Agent", ua)
        .send()
        .await
        .map_err(|e| format!("连不上 Modrinth：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 返回 HTTP {}", resp.status().as_u16()));
    }
    resp.json::<Vec<Project>>()
        .await
        .map_err(|e| format!("解析前置项目失败：{e}"))
}

/// 详情页的版本列表：只取当前 MC 版本 + 当前加载器能用的（与 PCL 列出全部不同）
pub async fn version_list(
    ua: &str,
    id: &str,
    mc: &str,
    loader: &str,
    cat: i32,
) -> Result<Vec<Version>, String> {
    let mut req = crate::net::client()
        .get(format!("{API}/project/{id}/version"))
        .header("User-Agent", ua);
    if !mc.trim().is_empty() {
        req = req.query(&[("game_versions", format!("[\"{}\"]", mc.trim()))]);
    }
    if !loader.trim().is_empty() && uses_loader(cat) {
        req = req.query(&[("loaders", format!("[\"{}\"]", loader.trim()))]);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("连不上 Modrinth：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Modrinth 返回 HTTP {}", resp.status().as_u16()));
    }
    let mut list: Vec<Version> = resp
        .json()
        .await
        .map_err(|e| format!("解析版本列表失败：{e}"))?;
    // 新的排前面；同日期时正式版在前
    list.sort_by(|a, b| {
        b.date_published
            .cmp(&a.date_published)
            .then_with(|| a.version_type.cmp(&b.version_type))
    });
    Ok(list)
}

/// 中文关键词 → 一组合并后的结果（按下载量排）
pub async fn search_cn(ua: &str, q: &Query, limit: u32) -> Result<Vec<Hit>, String> {
    Ok(search_cn_page(ua, q, limit, 0).await?.0)
}

/// 中文关键词 + 翻页。多词表查询合并后没有可信的「总数」，
/// 所以这里返回 None，界面只用「下一页」是否还有内容来判断。
pub async fn search_cn_page(
    ua: &str,
    q: &Query,
    limit: u32,
    offset: u32,
) -> Result<(Vec<Hit>, Option<u32>), String> {
    let hints = crate::localize::search_hints(&q.text);
    // 合并多词表时要取到 offset+limit 才能切出这一页，所以请求量按目标页放大
    let need = offset.saturating_add(limit);
    let mut merged: Vec<Hit> = Vec::new();
    if hints.is_empty() {
        // 没有可对应的经典资源，就把原样中文丢给 Modrinth 试一次
        let (hits, total) = search_page(ua, q, need.clamp(1, 50), 0).await?;
        let filtered: Vec<Hit> = hits
            .iter()
            .filter(|h| crate::localize::matches_zh(&h.slug, &h.title, &q.text))
            .cloned()
            .collect();
        merged = if filtered.is_empty() { hits } else { filtered };
        return Ok((page_slice(merged, limit, offset), Some(total)));
    }
    let searches = hints.into_iter().map(|hint| {
        let mut sub = q.clone();
        sub.text = hint;
        async move { search_page(ua, &sub, need.clamp(1, 50), 0).await }
    });
    for (mut hits, _) in futures_util::future::join_all(searches).await.into_iter().flatten() {
        merged.append(&mut hits);
    }
    let mut seen: Vec<String> = Vec::new();
    merged.retain(|h| {
        if seen.iter().any(|s| s == &h.project_id) {
            false
        } else {
            seen.push(h.project_id.clone());
            true
        }
    });
    merged.sort_by(|a, b| {
        let ma = crate::localize::matches_zh(&a.slug, &a.title, &q.text);
        let mb = crate::localize::matches_zh(&b.slug, &b.title, &q.text);
        mb.cmp(&ma).then_with(|| b.downloads.cmp(&a.downloads))
    });
    Ok((page_slice(merged, limit, offset), None))
}

/// 从合并结果里切出第 offset..offset+limit 条（翻页公共逻辑）
fn page_slice(all: Vec<Hit>, limit: u32, offset: u32) -> Vec<Hit> {
    all.into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect()
}

pub fn file_of(v: &Version) -> Option<File> {
    pick_from(v)
}

/// 下载落点：跟随版本隔离，模组/资源包/光影/数据包各进各自目录
pub fn dest_dir(cat: i32, version: &str, isolation: bool) -> PathBuf {
    let base = if version.trim().is_empty() {
        crate::paths::game_dir()
    } else {
        crate::paths::instance_dir(version, isolation)
    };
    match cat {
        1 => crate::paths::game_dir().join("modpacks"),
        2 => base.join("datapacks"),
        3 => base.join("resourcepacks"),
        4 => base.join("shaderpacks"),
        _ => base.join("mods"),
    }
}

/// 分类 → 文件夹名（给提示文案用）
pub fn dir_label(cat: i32) -> &'static str {
    match cat {
        1 => "modpacks",
        2 => "datapacks",
        3 => "resourcepacks",
        4 => "shaderpacks",
        _ => "mods",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().unwrap();
            wr.write_image_data(&vec![180u8; (w as usize) * (h as usize) * 4])
                .unwrap();
        }
        out
    }

    #[test]
    fn icon_cache_filename_preserves_normal_ids_and_hashes_irregular_keys() {
        assert_eq!(safe_icon_cache_filename("AANobbMI"), "AANobbMI.png");
        assert_eq!(safe_icon_cache_filename("cf-238222"), "cf-238222.png");
        assert_eq!(safe_icon_cache_filename("238222"), "238222.png");
        assert_eq!(safe_icon_cache_filename("mod_name-1"), "mod_name-1.png");

        for irregular in ["CON", "nested/id", "dir\\id", "id with space", &"a".repeat(65)] {
            let name = safe_icon_cache_filename(irregular);
            assert!(name.starts_with("h-") && name.ends_with(".png"), "{name}");
            assert!(!name.contains('/') && !name.contains('\\'), "{name}");
            assert!(crate::mc::install::safe_fs::validate_segment(&name).is_ok(), "{name}");
        }
    }

    #[test]
    fn icon_cache_validates_small_png_and_rejects_oversized_or_corrupt() {
        let dir = crate::util::temp_test_dir("modrinth-icon-cache");
        let small = tiny_png(32, 32);

        // 兼容已缓存的正常图标
        let saved = save_icon_bytes_in(&dir, &small, "AANobbMI").expect("valid png should save");
        assert_eq!(saved, dir.join("AANobbMI.png"));
        assert_eq!(cached_icon(&saved), Some(saved.clone()));

        // 空键与损坏数据拒绝保存
        assert!(save_icon_bytes_in(&dir, &small, "  ").is_none());
        assert!(save_icon_bytes_in(&dir, b"\x89PNG\r\n\x1a\nbroken", "cf-1").is_none());
        assert!(!dir.join("cf-1.png").exists());

        // 超出宽高上限的 PNG 拒绝保存与复用
        let oversized = tiny_png(crate::skin::MAX_ICON_DIMENSION + 1, 1);
        assert!(save_icon_bytes_in(&dir, &oversized, "cf-2").is_none());
        let bad_cached = dir.join("bad-cached.png");
        std::fs::write(&bad_cached, &oversized).unwrap();
        assert!(cached_icon(&bad_cached).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
