//! MCIM 模组简介翻译接口与本地磁盘缓存。
//!
//! 只负责异步补充 `description` / `summary` 的中文译文，结果持久化到
//! `cache/res_translations.json`。请求超时（6s）或失败时静默降级为原英文简介，
//! 且网络错误不会写入 `miss` 集合，允许下次重试。

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MCIM_MR_URL: &str = "https://mod.mcimirror.top/translate/modrinth";
const MCIM_CF_URL: &str = "https://mod.mcimirror.top/translate/curseforge";
const MAX_CACHE_ENTRIES: usize = 5000;
const BATCH_SIZE: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Default)]
struct CacheState {
    loaded: bool,
    map: HashMap<String, String>,
    miss: HashSet<String>,
}

static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();

fn cache_slot() -> &'static Mutex<CacheState> {
    CACHE.get_or_init(|| Mutex::new(CacheState::default()))
}

fn cache_path() -> std::path::PathBuf {
    crate::paths::cache_dir().join("res_translations.json")
}

fn cache_key(src: i32, id: &str) -> String {
    if src == 1 {
        format!("cf:{id}")
    } else {
        format!("mr:{id}")
    }
}

fn load_map_from(path: &Path) -> HashMap<String, String> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    serde_json::from_slice::<HashMap<String, String>>(&bytes)
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
        .collect()
}

fn save_map_to(path: &Path, map: &HashMap<String, String>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(data) = serde_json::to_vec(map) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &data).is_err() {
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::write(path, &data);
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn ensure_loaded(state: &mut CacheState) {
    if state.loaded {
        return;
    }
    state.loaded = true;
    state.map = load_map_from(&cache_path());
}

fn insert_batch(
    state: &mut CacheState,
    src: i32,
    requested: &[String],
    received: Vec<(String, String)>,
) -> usize {
    let mut returned: HashMap<String, String> = HashMap::new();
    for (id, text) in received {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            returned.insert(id, trimmed.to_string());
        }
    }
    let mut added = 0usize;
    for id in requested {
        let key = cache_key(src, id);
        if let Some(text) = returned.remove(id) {
            state.miss.remove(&key);
            if !state.map.contains_key(&key) && state.map.len() < MAX_CACHE_ENTRIES {
                state.map.insert(key, text);
                added += 1;
            }
        } else if !state.map.contains_key(&key) {
            state.miss.insert(key);
        }
    }
    added
}

/// 读取已缓存的中文简介；未命中返回 `None`。
pub fn cached_desc(src: i32, id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let mut state = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut state);
    state
        .map
        .get(&cache_key(src, id))
        .filter(|s| !s.trim().is_empty())
        .cloned()
}

fn translate_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(REQUEST_TIMEOUT)
            .gzip(true)
            .user_agent(crate::USER_AGENT)
            .build()
            .unwrap_or_else(|_| crate::net::client())
    })
}

#[derive(Deserialize)]
struct MrResp {
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    translated: String,
}

#[derive(Deserialize)]
struct CfResp {
    #[serde(default)]
    modid: u64,
    #[serde(default)]
    translated: String,
}

async fn request_mr_batch(ids: &[String]) -> Option<Vec<(String, String)>> {
    let body = serde_json::json!({ "project_ids": ids });
    let resp = translate_client()
        .post(MCIM_MR_URL)
        .timeout(REQUEST_TIMEOUT)
        .json(&body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let rows: Vec<MrResp> = resp.json().await.ok()?;
    Some(
        rows.into_iter()
            .filter(|r| !r.project_id.is_empty() && !r.translated.trim().is_empty())
            .map(|r| (r.project_id, r.translated))
            .collect(),
    )
}

async fn request_cf_batch(ids: &[String]) -> Option<Vec<(String, String)>> {
    let modids: Vec<u64> = ids.iter().filter_map(|s| s.parse::<u64>().ok()).collect();
    if modids.is_empty() {
        return Some(Vec::new());
    }
    let body = serde_json::json!({ "modids": modids });
    let resp = translate_client()
        .post(MCIM_CF_URL)
        .timeout(REQUEST_TIMEOUT)
        .json(&body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let rows: Vec<CfResp> = resp.json().await.ok()?;
    Some(
        rows.into_iter()
            .filter(|r| r.modid != 0 && !r.translated.trim().is_empty())
            .map(|r| (r.modid.to_string(), r.translated))
            .collect(),
    )
}

/// 批量异步拉取中文简介并写入内存与磁盘缓存，返回本次新增翻译条数。
pub async fn fetch_desc_batch(src: i32, ids: &[String]) -> usize {
    let pending: Vec<String> = {
        let mut state = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
        ensure_loaded(&mut state);
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in ids {
            let id = raw.trim();
            if id.is_empty() {
                continue;
            }
            if src == 1 && id.parse::<u64>().is_err() {
                continue;
            }
            let key = cache_key(src, id);
            if state.map.contains_key(&key) || state.miss.contains(&key) {
                continue;
            }
            if seen.insert(id.to_string()) {
                out.push(id.to_string());
            }
        }
        out
    };
    if pending.is_empty() {
        return 0;
    }

    let mut total_added = 0usize;
    for chunk in pending.chunks(BATCH_SIZE) {
        let fetched = if src == 1 {
            request_cf_batch(chunk).await
        } else {
            request_mr_batch(chunk).await
        };
        // 网络错误或非 2xx 不写入 miss，允许下次重试
        let Some(rows) = fetched else {
            continue;
        };
        let mut state = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
        total_added += insert_batch(&mut state, src, chunk, rows);
    }

    if total_added > 0 {
        let snapshot = {
            let state = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
            state.map.clone()
        };
        save_map_to(&cache_path(), &snapshot);
    }
    total_added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mr_and_cf_responses() {
        let mr: Vec<MrResp> = serde_json::from_str(
            r#"[{"project_id":"AANobbMI","translated":"高性能渲染引擎"},{"project_id":"empty","translated":"   "}]"#,
        )
        .unwrap();
        assert_eq!(mr.len(), 2);
        assert_eq!(mr[0].project_id, "AANobbMI");
        assert_eq!(mr[0].translated, "高性能渲染引擎");

        let cf: Vec<CfResp> = serde_json::from_str(
            r#"[{"modid":394468,"translated":"渲染优化模组"}]"#,
        )
        .unwrap();
        assert_eq!(cf.len(), 1);
        assert_eq!(cf[0].modid, 394468);
        assert_eq!(cf[0].translated, "渲染优化模组");
    }

    #[test]
    fn cache_insert_filters_empty_and_tracks_miss() {
        let mut state = CacheState {
            loaded: true,
            ..Default::default()
        };
        let req = vec!["id1".to_string(), "id2".to_string(), "id3".to_string()];
        let received = vec![
            ("id1".to_string(), "  已翻译简介  ".to_string()),
            ("id2".to_string(), "   ".to_string()),
        ];
        let added = insert_batch(&mut state, 0, &req, received);
        assert_eq!(added, 1);
        assert_eq!(state.map.get("mr:id1").map(String::as_str), Some("已翻译简介"));
        assert!(!state.map.contains_key("mr:id2"));
        assert!(state.miss.contains("mr:id2"));
        assert!(state.miss.contains("mr:id3"));

        // 重复写入不重复计新增
        let added2 = insert_batch(
            &mut state,
            0,
            &["id1".to_string()],
            vec![("id1".to_string(), "新值".to_string())],
        );
        assert_eq!(added2, 0);
        assert_eq!(state.map.get("mr:id1").map(String::as_str), Some("已翻译简介"));
    }

    #[test]
    fn save_and_load_cache_roundtrip() {
        let dir = crate::util::temp_test_dir("localize-trans-cache");
        let path = dir.join("res_translations.json");
        let mut map = HashMap::new();
        map.insert("mr:abc".to_string(), "中文简介".to_string());
        map.insert("cf:123".to_string(), "CurseForge 简介".to_string());
        map.insert("mr:blank".to_string(), "   ".to_string());

        save_map_to(&path, &map);
        let loaded = load_map_from(&path);
        assert_eq!(loaded.get("mr:abc").map(String::as_str), Some("中文简介"));
        assert_eq!(loaded.get("cf:123").map(String::as_str), Some("CurseForge 简介"));
        assert!(!loaded.contains_key("mr:blank"));

        // 覆盖写应成功
        map.insert("mr:def".to_string(), "第二条".to_string());
        save_map_to(&path, &map);
        let loaded2 = load_map_from(&path);
        assert_eq!(loaded2.get("mr:def").map(String::as_str), Some("第二条"));
    }
}
