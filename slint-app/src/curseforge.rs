//! CurseForge 资源搜索与下载。
//!
//! 官方接口要求 `x-api-key`，key 不能进客户端（仓库是公开的），所以全部请求
//! 走自建转发服务：服务端补 key、做缓存，客户端只认自己的 CA 和访问令牌。
// 接口响应模型按官方文档保留完整字段，暂时没全部用上
#![allow(dead_code)]

use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::time::Duration;

/// 转发服务（Azure，TLS + 私有 CA + Bearer 令牌）
const ENDPOINT: &str = "https://52.175.120.203:8443/cf";
/// 服务端 CA，编译进二进制做 pinning（换证书就得重新发版，这是故意的）
const CA_PEM: &str = include_str!("glaze_cf_ca.pem");
/// 访问令牌（倒序存放：避免公开仓库里被直接搜到，真要扒还是能扒出来，
/// 服务端另有按 IP 限流兜底）
const TOKEN_REV: &[u8] = b"9cf9195145e7837e137009e23c42b14e33522fb8caede848";

const GAME_ID: u32 = 432; // Minecraft

fn token() -> String {
    TOKEN_REV.iter().rev().map(|b| *b as char).collect()
}

pub fn client() -> &'static reqwest::Client {
    static C: once_cell::sync::OnceCell<reqwest::Client> = once_cell::sync::OnceCell::new();
    C.get_or_init(|| {
        let mut b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(30))
            // 服务端会把响应 gzip：链路带宽小，压缩后传输时间差一个数量级
            .gzip(true)
            .user_agent("Glaze/1.0 (personal launcher)");
        if let Ok(cert) = reqwest::Certificate::from_pem(CA_PEM.as_bytes()) {
            b = b.add_root_certificate(cert);
        }
        b.build().expect("failed to build curseforge client")
    })
}

/// 资源页分类 → CF classId：0 模组 / 1 整合包 / 2 数据包 / 3 资源包 / 4 光影
pub fn class_id(cat: i32) -> u32 {
    match cat {
        1 => 4471,
        2 => 6945,
        3 => 12,
        4 => 6552,
        _ => 6,
    }
}

/// 资源页分类 → CF 网站路径段（拼项目主页用）
pub fn class_slug(cat: i32) -> &'static str {
    match cat {
        1 => "modpacks",
        2 => "data-packs",
        3 => "texture-packs",
        4 => "shaders",
        _ => "mc-mods",
    }
}

/// 只有模组和整合包认加载器
pub fn uses_loader(cat: i32) -> bool {
    matches!(cat, 0 | 1)
}

/// 1 Forge / 4 Fabric / 5 Quilt / 6 NeoForge
fn loader_id(loader: &str) -> Option<u32> {
    match loader {
        "forge" => Some(1),
        "fabric" => Some(4),
        "quilt" => Some(5),
        "neoforge" => Some(6),
        _ => None,
    }
}

/// CF 的字符串字段经常是 null（比如 links.wikiUrl），serde 默认不认，
/// 统一用这个把 null 当成空字符串
fn null_str<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

fn null_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Logo {
    #[serde(default, deserialize_with = "null_str")]
    pub thumbnail_url: String,
    #[serde(default, deserialize_with = "null_str")]
    pub url: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Cat {
    #[serde(default)]
    pub id: Option<u32>,
    #[serde(default, deserialize_with = "null_str")]
    pub name: String,
    #[serde(default, deserialize_with = "null_str")]
    pub slug: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Links {
    #[serde(default, deserialize_with = "null_str")]
    pub website_url: String,
    #[serde(default, deserialize_with = "null_str")]
    pub source_url: String,
    #[serde(default, deserialize_with = "null_str")]
    pub issues_url: String,
    #[serde(default, deserialize_with = "null_str")]
    pub wiki_url: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Author {
    #[serde(default, deserialize_with = "null_str")]
    pub name: String,
}

/// 项目（搜索命中和详情共用）
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Mod {
    #[serde(default)]
    pub id: u64,
    #[serde(default, deserialize_with = "null_str")]
    pub name: String,
    #[serde(default, deserialize_with = "null_str")]
    pub slug: String,
    #[serde(default, deserialize_with = "null_str")]
    pub summary: String,
    #[serde(default)]
    pub download_count: u64,
    #[serde(default)]
    pub class_id: Option<u32>,
    #[serde(default, deserialize_with = "null_str")]
    pub date_modified: String,
    #[serde(default)]
    pub logo: Option<Logo>,
    #[serde(default, deserialize_with = "null_vec")]
    pub categories: Vec<Cat>,
    #[serde(default)]
    pub links: Links,
    #[serde(default, deserialize_with = "null_vec")]
    pub authors: Vec<Author>,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Hash {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub algo: u32,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Dep {
    #[serde(default)]
    pub mod_id: u64,
    #[serde(default)]
    pub relation_type: u32,
}

/// 一个可下载文件
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct CfFile {
    #[serde(default)]
    pub id: u64,
    #[serde(default, deserialize_with = "null_str")]
    pub display_name: String,
    #[serde(default, deserialize_with = "null_str")]
    pub file_name: String,
    /// 1 正式 / 2 测试 / 3 预览
    #[serde(default)]
    pub release_type: u32,
    #[serde(default, deserialize_with = "null_str")]
    pub file_date: String,
    #[serde(default)]
    pub file_length: u64,
    /// 作者禁止第三方分发时是 null，得回退到打开网页
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default, deserialize_with = "null_vec")]
    pub game_versions: Vec<String>,
    #[serde(default, deserialize_with = "null_vec")]
    pub hashes: Vec<Hash>,
    #[serde(default, deserialize_with = "null_vec")]
    pub dependencies: Vec<Dep>,
}

impl CfFile {
    pub fn sha1(&self) -> String {
        self.hashes
            .iter()
            .find(|h| h.algo == 1)
            .map(|h| h.value.clone())
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default)]
    data: Vec<T>,
    #[serde(default)]
    pagination: Pagination,
}

/// CF 分页信息，只用到总数（算页数）
#[derive(Deserialize, Default)]
struct Pagination {
    #[serde(rename = "totalCount", default)]
    total_count: u32,
}

#[derive(Deserialize)]
struct One<T> {
    data: T,
}

/// 一次搜索的条件（与 Modrinth 侧同名同义）
#[derive(Clone, Default, Debug)]
pub struct Query {
    pub cat: i32,
    pub text: String,
    pub mc: String,
    pub loader: String,
    /// 0 相关度 / 1 下载量 / 2 最新
    pub sort: i32,
}

async fn fetch<T: DeserializeOwned>(path: &str, params: Vec<(String, String)>) -> Result<T, String> {
    let mut req = client()
        .get(format!("{ENDPOINT}{path}"))
        .bearer_auth(token());
    if !params.is_empty() {
        req = req.query(&params);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("连不上 CurseForge 转发服务：{e}"))?;
    let code = resp.status().as_u16();
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        let detail = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                let e = v.get("error")?.as_str()?.to_string();
                Some(match v.get("detail").and_then(|d| d.as_str()) {
                    Some(d) if !d.is_empty() => format!("{e}（{}）", crate::short_text(d, 120)),
                    _ => e,
                })
            })
            .unwrap_or_default();
        return Err(match code {
            401 => "转发服务鉴权失败".to_string(),
            429 => "请求太频繁了，等十几秒再点一次".to_string(),
            502 => "转发服务取不到上游内容，稍后再试".to_string(),
            503 => "转发服务还没配置 CurseForge API Key".to_string(),
            _ if detail.is_empty() => format!("CurseForge 返回 HTTP {code}"),
            _ => detail,
        });
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("读取 CurseForge 响应失败：{e}"))?;
    serde_json::from_str::<T>(&text).map_err(|e| {
        format!(
            "解析 CurseForge 响应失败：{e}（前 160 字：{}）",
            crate::short_text(&text, 160)
        )
    })
}

fn to_hit(m: Mod) -> crate::modrinth::Hit {
    crate::modrinth::Hit {
        project_id: m.id.to_string(),
        slug: m.slug,
        title: m.name,
        description: m.summary,
        author: m.authors.first().map(|a| a.name.clone()).unwrap_or_default(),
        downloads: m.download_count,
        icon_url: m.logo.as_ref().and_then(|l| {
            let u = if l.thumbnail_url.is_empty() { &l.url } else { &l.thumbnail_url };
            if u.is_empty() {
                None
            } else {
                Some(u.clone())
            }
        }),
        versions: Vec::new(),
        categories: m.categories.iter().map(|c| c.slug.clone()).collect(),
        project_type: String::new(),
        updated: m.date_modified.get(0..10).unwrap_or("").to_string(),
    }
}

async fn search_raw(q: &Query, limit: u32, offset: u32) -> Result<(Vec<Mod>, u32), String> {
    let mut params: Vec<(String, String)> = vec![
        ("gameId".into(), GAME_ID.to_string()),
        ("classId".into(), class_id(q.cat).to_string()),
        ("index".into(), offset.to_string()),
        ("pageSize".into(), limit.clamp(1, 50).to_string()),
        // 1 推荐 / 2 热度 / 3 最近更新 / 6 总下载
        ("sortField".into(), match q.sort { 1 => "6", 2 => "3", _ => "2" }.into()),
        ("sortOrder".into(), "desc".into()),
    ];
    let text = q.text.trim();
    if !text.is_empty() {
        params.push(("searchFilter".into(), text.to_string()));
    }
    if !q.mc.trim().is_empty() {
        params.push(("gameVersion".into(), q.mc.trim().to_string()));
    }
    if uses_loader(q.cat) {
        if let Some(l) = loader_id(&q.loader) {
            params.push(("modLoaderType".into(), l.to_string()));
        }
    }
    let page: Page<Mod> = fetch("/mods/search", params).await?;
    let total = page.pagination.total_count;
    Ok((page.data, total))
}

/// 搜索。中文先按本地词表翻成英文项目名再查，查完用中文名兜底过滤
pub async fn search(q: &Query, limit: u32) -> Result<Vec<crate::modrinth::Hit>, String> {
    Ok(search_page(q, limit, 0).await?.0)
}

/// 带分页的搜索：返回 (本页结果, 总条数)。中文词表合并后的总数不可信，给 None。
pub async fn search_page(
    q: &Query,
    limit: u32,
    offset: u32,
) -> Result<(Vec<crate::modrinth::Hit>, Option<u32>), String> {
    if !crate::localize::is_cn(&q.text) {
        let (list, total) = search_raw(q, limit, offset).await?;
        return Ok((list.into_iter().map(to_hit).collect(), Some(total)));
    }
    let hints = crate::localize::search_hints(&q.text);
    if hints.is_empty() {
        let (list, total) = search_raw(q, limit, offset).await?;
        return Ok((
            list
                .into_iter()
                .map(to_hit)
                .filter(|h| crate::localize::matches_zh(&h.slug, &h.title, &q.text))
                .collect(),
            Some(total),
        ));
    }
    // 合并多词表时要取到 offset+limit 才能切出这一页
    let need = offset.saturating_add(limit).clamp(1, 50);
    let mut all: Vec<Mod> = Vec::new();
    for hint in hints {
        let mut sub = q.clone();
        // CF 的搜索是按名字模糊匹配，slug 里的连字符换成空格命中率更高
        sub.text = hint.replace('-', " ");
        if let Ok((list, _)) = search_raw(&sub, need, 0).await {
            for m in list {
                if !all.iter().any(|x| x.id == m.id) {
                    all.push(m);
                }
            }
        }
    }
    all.sort_by_key(|m| std::cmp::Reverse(m.download_count));
    let page: Vec<crate::modrinth::Hit> = all
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(to_hit)
        .collect();
    Ok((page, None))
}

/// 项目详情
pub async fn project(id: &str) -> Result<Mod, String> {
    let one: One<Mod> = fetch(&format!("/mods/{id}"), Vec::new()).await?;
    Ok(one.data)
}

/// 详情页版本列表：只取当前 MC 版本 + 当前加载器可用的
pub async fn files(id: &str, mc: &str, loader: &str, cat: i32) -> Result<Vec<CfFile>, String> {
    let mut params: Vec<(String, String)> = vec![
        ("index".into(), "0".into()),
        ("pageSize".into(), "50".into()),
    ];
    if !mc.trim().is_empty() {
        params.push(("gameVersion".into(), mc.trim().to_string()));
    }
    if uses_loader(cat) {
        if let Some(l) = loader_id(loader) {
            params.push(("modLoaderType".into(), l.to_string()));
        }
    }
    let page: Page<CfFile> = fetch(&format!("/mods/{id}/files"), params).await?;
    let mut list = page.data;
    // 新的在前；同日期时正式版优先
    list.sort_by(|a, b| {
        b.file_date
            .cmp(&a.file_date)
            .then_with(|| a.release_type.cmp(&b.release_type))
    });
    Ok(list)
}

/// 部分项目搜索/文件列表里不带直链，单独问一次
pub async fn download_url(id: &str, file_id: u64) -> Option<String> {
    let one: Result<One<String>, String> =
        fetch(&format!("/mods/{id}/files/{file_id}/download-url"), Vec::new()).await;
    one.ok().map(|o| o.data).filter(|s| !s.is_empty())
}

/// 整合包只给了 projectID / fileID，也得据此还原「文件名 + 直链 + 分类」
pub struct FileMeta {
    pub file_name: String,
    pub url: Option<String>,
    pub size: u64,
    /// 6 模组 / 12 资源包 / 6552 光影 / 6945 数据包
    pub class_id: u32,
}

pub async fn file_meta(project_id: u64, file_id: u64) -> Result<FileMeta, String> {
    let f: One<CfFile> = fetch(&format!("/mods/{project_id}/files/{file_id}"), Vec::new()).await?;
    let m: One<Mod> = fetch(&format!("/mods/{project_id}"), Vec::new()).await?;
    let file = f.data;
    let url = match &file.download_url {
        Some(u) if !u.trim().is_empty() => Some(u.clone()),
        _ => download_url(&project_id.to_string(), file_id).await,
    };
    Ok(FileMeta {
        file_name: file.file_name,
        url,
        size: file.file_length,
        class_id: m.data.class_id.unwrap_or(6),
    })
}

/// 图标也走转发服务：国内直连 forgecdn 只有几 KB/s，服务器上取完还带缓存
pub async fn icon(url: &str, key: &str) -> Option<std::path::PathBuf> {
    let path = crate::modrinth::icon_cache_path(key);
    if let Some(p) = crate::modrinth::cached_icon(&path) {
        return Some(p);
    }
    let resp = client()
        .get(format!("{ENDPOINT}/icon"))
        .query(&[("u", url)])
        .bearer_auth(token())
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    crate::modrinth::save_icon_bytes(&bytes, key)
}

/// 项目主页（CF 网站，按分类拼路径）
pub fn mod_url(cat: i32, slug: &str, id: u64) -> String {    let key = if slug.is_empty() { id.to_string() } else { slug.to_string() };
    format!("https://www.curseforge.com/minecraft/{}/{key}", class_slug(cat))
}

/// 搜索页（找不到主页时兜底）
pub fn search_url(text: &str) -> String {
    format!(
        "https://www.curseforge.com/minecraft/search?search={}",
        crate::url_escape(text)
    )
}
