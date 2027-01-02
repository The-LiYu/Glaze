//! CurseForge 资源搜索与下载。
//!
//! 两种 Key 来源：内置托管代理（默认，`cf.glazerain.icu:8443/v1`，由服务器注入真实 Key）
//! 或用户自己在设置页填的个人 API Key 直连 `api.curseforge.com/v1`（`x-api-key` 头）。
//! 个人 key 只落在本机配置文件里，不编译进二进制。
// 接口响应模型按官方文档保留完整字段，暂时没全部用上
#![allow(dead_code)]

use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::sync::Mutex;
use std::time::Duration;

/// 官方接口根地址
const ENDPOINT: &str = "https://api.curseforge.com/v1";
/// 内置 Key 托管代理根地址（服务器注入真实 Key 并做限流/缓存）
const BUILTIN_ENDPOINT: &str = "https://cf.glazerain.icu:8443/v1";

/// 没填 key 时的统一提示（资源页、详情页、错误分支都用这一句）
pub const NO_KEY: &str = "请填写个人 CurseForge 的 API Key，或在设置页切换为内置 API Key";

const GAME_ID: u32 = 432; // Minecraft

/// 当前生效的 API Key：启动时从配置灌进来，设置页保存后再刷新
static KEY: once_cell::sync::OnceCell<Mutex<String>> = once_cell::sync::OnceCell::new();
/// 当前 Key 来源：builtin | personal
static MODE: once_cell::sync::OnceCell<Mutex<String>> = once_cell::sync::OnceCell::new();

fn key_slot() -> &'static Mutex<String> {
    KEY.get_or_init(|| Mutex::new(String::new()))
}

fn mode_slot() -> &'static Mutex<String> {
    MODE.get_or_init(|| Mutex::new(String::new()))
}

/// 设置页保存后调用：key 立刻生效，不用重启
pub fn set_key(k: &str) {
    let mut slot = key_slot().lock().unwrap_or_else(|e| e.into_inner());
    *slot = k.trim().to_string();
}

/// 设置页保存后调用：Key 来源立刻生效，不用重启
pub fn set_mode(m: &str) {
    let mut slot = mode_slot().lock().unwrap_or_else(|e| e.into_inner());
    *slot = if m == "personal" { "personal".into() } else { "builtin".into() };
}

/// 当前是否用服务器托管的内置 Key
pub fn use_builtin() -> bool {
    let cached = {
        let slot = mode_slot().lock().unwrap_or_else(|e| e.into_inner());
        slot.clone()
    };
    if !cached.is_empty() {
        return cached != "personal";
    }
    let from_cfg = crate::settings::Settings::load().curseforge_key_mode;
    let mode = if from_cfg == "personal" { "personal" } else { "builtin" };
    set_mode(mode);
    mode == "builtin"
}

/// 取当前 key；进程里还没有就回落到配置文件（调试钩子、改配置后直接重开也靠这条）
pub fn api_key() -> String {
    let cached = {
        let slot = key_slot().lock().unwrap_or_else(|e| e.into_inner());
        slot.clone()
    };
    if !cached.is_empty() {
        return cached;
    }
    let from_cfg = crate::settings::Settings::load().curseforge_key.trim().to_string();
    if !from_cfg.is_empty() {
        set_key(&from_cfg);
    }
    from_cfg
}

pub fn has_key() -> bool {
    use_builtin() || !api_key().is_empty()
}

pub fn client() -> &'static reqwest::Client {
    static C: once_cell::sync::OnceCell<reqwest::Client> = once_cell::sync::OnceCell::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(30))
            .gzip(true)
            .user_agent("Glaze/1.0 (personal launcher)")
            .build()
            .expect("failed to build curseforge client")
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
    #[serde(default)]
    pub allow_mod_distribution: Option<bool>,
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
    #[serde(default)]
    pub mod_id: u64,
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
    fetch_request(path, params, None).await
}

async fn fetch_request<T: DeserializeOwned>(
    path: &str,
    params: Vec<(String, String)>,
    body: Option<serde_json::Value>,
) -> Result<T, String> {
    // 个人 Key 模式下没填就不发请求：官方接口必然 401，直接给能看懂的提示
    let builtin = use_builtin();
    struct ApiGate {
        next: [Option<tokio::time::Instant>; 2],
        builtin_gap_ms: u64,
    }
    static GATE: std::sync::OnceLock<tokio::sync::Mutex<ApiGate>> = std::sync::OnceLock::new();
    let gate = GATE.get_or_init(|| tokio::sync::Mutex::new(ApiGate {
        next: [None, None],
        builtin_gap_ms: 1000,
    }));
    let mode_index = usize::from(!builtin);
    let key = if builtin { String::new() } else { api_key() };
    if !builtin && key.is_empty() {
        return Err(NO_KEY.to_string());
    }
    let base = if builtin { BUILTIN_ENDPOINT } else { ENDPOINT };
    let mut req = match body {
        Some(body) => client().post(format!("{base}{path}")).json(&body),
        None => client().get(format!("{base}{path}")),
    }.header("accept", "application/json");
    if !builtin {
        req = req.header("x-api-key", key);
    }
    if !params.is_empty() {
        req = req.query(&params);
    }
    let mut attempts = 0;
    let resp = loop {
        loop {
            let mut state = gate.lock().await;
            let now = tokio::time::Instant::now();
            if let Some(until) = state.next[mode_index].filter(|until| *until > now) {
                drop(state);
                tokio::time::sleep_until(until).await;
                continue;
            }
            // 代理按分钟限流。均匀发送请求，避免 60 个请求瞬间挤入。
            if builtin {
                state.next[mode_index] = Some(now + std::time::Duration::from_millis(state.builtin_gap_ms));
            }
            break;
        }
        attempts += 1;
        let response = req.try_clone().ok_or_else(|| "无法重试 CurseForge 请求".to_string())?
            .send().await
            .map_err(|e| if builtin { format!("连不上内置 CurseForge 服务：{e}") } else { format!("连不上 CurseForge：{e}") })?;
        if response.status().as_u16() != 429 {
            break response;
        }
        let fallback = std::time::Duration::from_secs(if builtin { 60 } else { 15 });
        let delay = crate::net::retry_after(response.headers(), fallback).max(std::time::Duration::from_secs(1));
        let until = tokio::time::Instant::now() + delay;
        {
            let mut state = gate.lock().await;
            state.next[mode_index] = Some(state.next[mode_index].map_or(until, |old| old.max(until)));
            if builtin {
                state.builtin_gap_ms = (state.builtin_gap_ms * 2).min(4000);
            }
        }
        if attempts >= 5 {
            break response;
        }
    };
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
            401 if !builtin => "CurseForge API Key 无效（401），去设置页重新填一次".to_string(),
            403 if builtin => "内置 CurseForge 服务拒绝了请求（403）".to_string(),
            403 => "这个 CurseForge API Key 没权限（403）".to_string(),
            404 => "CurseForge 没找到这个项目（404）".to_string(),
            429 if builtin => "内置 CurseForge 服务请求过于频繁，稍后再试".to_string(),
            429 => "请求太频繁了，等十几秒再点一次".to_string(),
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

/// 官方批量接口。托管代理若没有转发 POST，调用方保留逐文件兼容路径。
pub(crate) async fn batch_file_meta(ids: &[(u64, u64)]) -> Result<Vec<((u64, u64), FileMeta)>, String> {
    use std::collections::{HashMap, HashSet};
    let projects: HashSet<_> = ids.iter().map(|(project, _)| *project).collect();
    let files: Vec<_> = ids.iter().map(|(_, file)| *file).collect();
    let (projects, files): (One<Vec<Mod>>, One<Vec<CfFile>>) = tokio::try_join!(
        fetch_request("/mods", Vec::new(), Some(serde_json::json!({"modIds": projects}))),
        fetch_request("/mods/files", Vec::new(), Some(serde_json::json!({"fileIds": files}))),
    )?;
    let classes: HashMap<_, _> = projects.data.into_iter()
        .map(|m| (m.id, (m.class_id.unwrap_or(6), m.allow_mod_distribution != Some(false))))
        .collect();
    let mut result = Vec::new();
    for file in files.data {
        let key = (file.mod_id, file.id);
        if !ids.contains(&key) {
            continue;
        }
        let Some(&(class_id, allowed)) = classes.get(&file.mod_id) else { continue };
        let url = file.download_url.as_ref().filter(|u| !u.trim().is_empty());
        if allowed && url.is_none() {
            // 只有未明确禁分发的项目才允许继续查询直链。
            continue;
        }
        result.push((key, FileMeta {
            sha1: file.sha1(),
            file_name: file.file_name,
            url: url.filter(|_| allowed).cloned(),
            url_error: None,
            size: file.file_length,
            class_id,
        }));
    }
    Ok(result)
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
        let hits: Vec<crate::modrinth::Hit> = list.into_iter().map(to_hit).collect();
        let filtered: Vec<crate::modrinth::Hit> = hits
            .iter()
            .filter(|h| crate::localize::matches_zh(&h.slug, &h.title, &q.text))
            .cloned()
            .collect();
        let out = if filtered.is_empty() { hits } else { filtered };
        return Ok((out, Some(total)));
    }
    // 合并多词表时要取到 offset+limit 才能切出这一页
    let need = offset.saturating_add(limit).clamp(1, 50);
    let mut all: Vec<Mod> = Vec::new();
    let searches = hints.into_iter().map(|hint| {
        let mut sub = q.clone();
        // CF 的搜索是按名字模糊匹配，slug 里的连字符换成空格命中率更高
        sub.text = hint.replace('-', " ");
        async move { search_raw(&sub, need, 0).await }
    });
    for (list, _) in futures_util::future::join_all(searches).await.into_iter().flatten() {
        for m in list {
            if !all.iter().any(|x| x.id == m.id) {
                all.push(m);
            }
        }
    }
    all.sort_by(|a, b| {
        let ma = crate::localize::matches_zh(&a.slug, &a.name, &q.text);
        let mb = crate::localize::matches_zh(&b.slug, &b.name, &q.text);
        mb.cmp(&ma).then_with(|| b.download_count.cmp(&a.download_count))
    });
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
    pub sha1: String,
    pub url: Option<String>,
    /// 直链端点请求失败时仍保留文件名、分类与校验信息。
    pub url_error: Option<String>,
    pub size: u64,
    /// 6 模组 / 12 资源包 / 6552 光影 / 6945 数据包
    pub class_id: u32,
}

async fn pack_url(
    allowed: bool,
    direct: Option<String>,
    lookup: impl std::future::Future<Output = Result<One<Option<String>>, String>>,
) -> (Option<String>, Option<String>) {
    if !allowed {
        return (None, None);
    }
    if let Some(url) = direct.filter(|s| !s.trim().is_empty()) {
        return (Some(url), None);
    }
    match lookup.await {
        Ok(res) => (res.data.filter(|s| !s.trim().is_empty()), None),
        Err(e) => (None, Some(e)),
    }
}

pub(crate) async fn file_meta(
    project_id: u64,
    file_id: u64,
    class: &tokio::sync::OnceCell<(u32, bool)>,
) -> Result<FileMeta, String> {
    let file_path = format!("/mods/{project_id}/files/{file_id}");
    let project_path = format!("/mods/{project_id}");
    let (f, &(class_id, allowed)): (One<CfFile>, &(u32, bool)) = tokio::try_join!(
        fetch(&file_path, Vec::new()),
        class.get_or_try_init(|| async {
            let project: One<Mod> = fetch(&project_path, Vec::new()).await?;
            if project.data.id != project_id {
                return Err("CurseForge 返回的项目 ID 不匹配".to_string());
            }
            Ok::<_, String>((project.data.class_id.unwrap_or(6), project.data.allow_mod_distribution != Some(false)))
        }),
    )?;
    let file = f.data;
    if file.id != file_id || file.mod_id != project_id {
        return Err("CurseForge 返回的文件或项目 ID 不匹配".into());
    }
    let endpoint = format!("{file_path}/download-url");
    let (url, url_error) = pack_url(allowed, file.download_url.clone(), fetch(&endpoint, Vec::new())).await;
    Ok(FileMeta {
        sha1: file.sha1(),
        file_name: file.file_name,
        url,
        size: file.file_length,
        class_id,
        url_error,
    })
}

/// 图标直接从 forgecdn 取（不再经转发服务），缓存命名沿用 cf-<id>
pub async fn icon(url: &str, key: &str) -> Option<std::path::PathBuf> {
    crate::modrinth::fetch_icon(url, key).await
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

#[cfg(test)]
mod pack_tests {
    use super::*;

    #[tokio::test]
    async fn pack_link_distinguishes_transport_failure_and_distribution_refusal() {
        for error in ["连接超时", "HTTP 429", "无权限（403）"] {
            let (url, err) = pack_url(true, None, async { Err(error.to_string()) }).await;
            assert!(url.is_none());
            assert_eq!(err.as_deref(), Some(error));
        }
        let empty = pack_url(true, None, async { Ok(One { data: None }) }).await;
        assert_eq!(empty, (None, None));
        let refused = pack_url(false, Some("https://edge.forgecdn.net/file".into()), async {
            panic!("禁分发项目不应请求直链")
        }).await;
        assert_eq!(refused, (None, None));
    }
}
