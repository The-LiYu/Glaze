//! MCIM 模组简介翻译接口与本地磁盘缓存。
//!
//! 只负责异步补充 `description` / `summary` 的中文译文，结果持久化到
//! `cache/res_translations.json`。请求超时（6s）或失败时静默降级为原英文简介，
//! 且网络错误不会写入 `miss` 集合，允许下次重试。

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MCIM_MR_URL: &str = "https://mod.mcimirror.top/translate/modrinth";
const MCIM_CF_URL: &str = "https://mod.mcimirror.top/translate/curseforge";
const MAX_CACHE_ENTRIES: usize = 5000;
const BATCH_SIZE: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_RESPONSE_ITEMS: usize = BATCH_SIZE * 4;
const MAX_CACHE_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_KEY_BYTES: usize = 128;
const MAX_TEXT_BYTES: usize = 2048;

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

fn normalize_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TEXT_BYTES {
        return None;
    }
    Some(trimmed.to_string())
}

fn valid_key(key: &str) -> bool {
    let trimmed = key.trim();
    !trimmed.is_empty() && key.len() <= MAX_KEY_BYTES
}

fn read_limited<R: Read>(reader: R, limit: usize) -> Option<Vec<u8>> {
    let max_read = (limit as u64).checked_add(1)?;
    let mut out = Vec::new();
    reader.take(max_read).read_to_end(&mut out).ok()?;
    if out.len() > limit {
        return None;
    }
    Some(out)
}

fn parse_cache_map(bytes: &[u8], max_entries: usize) -> HashMap<String, String> {
    struct MapVisitor {
        max_entries: usize,
    }
    impl<'de> serde::de::Visitor<'de> for MapVisitor {
        type Value = HashMap<String, String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded translation cache map")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            let mut map = HashMap::new();
            let mut seen = 0usize;
            while let Some((k, v)) = access.next_entry::<String, String>()? {
                seen += 1;
                if seen > self.max_entries {
                    return Err(serde::de::Error::custom("too many cache entries"));
                }
                if !valid_key(&k) {
                    continue;
                }
                if let Some(text) = normalize_text(&v) {
                    map.insert(k, text);
                }
            }
            Ok(map)
        }
    }

    let mut de = serde_json::Deserializer::from_slice(bytes);
    let Ok(map) = serde::Deserializer::deserialize_map(&mut de, MapVisitor { max_entries }) else {
        return HashMap::new();
    };
    if de.end().is_err() {
        return HashMap::new();
    }
    map
}

fn load_map_from(path: &Path) -> HashMap<String, String> {
    load_map_from_with_limit(path, MAX_CACHE_FILE_BYTES, MAX_CACHE_ENTRIES)
}

fn load_map_from_with_limit(
    path: &Path,
    max_bytes: usize,
    max_entries: usize,
) -> HashMap<String, String> {
    let Ok(file) = std::fs::File::open(path) else {
        return HashMap::new();
    };
    let Ok(meta) = file.metadata() else {
        return HashMap::new();
    };
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return HashMap::new();
    }
    let Some(bytes) = read_limited(file, max_bytes) else {
        return HashMap::new();
    };
    parse_cache_map(&bytes, max_entries)
}

fn save_map_to(path: &Path, map: &HashMap<String, String>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let filtered: HashMap<&str, &str> = map
        .iter()
        .filter_map(|(k, v)| {
            if !valid_key(k) {
                return None;
            }
            let vt = v.trim();
            if vt.is_empty() || vt.len() > MAX_TEXT_BYTES {
                return None;
            }
            Some((k.as_str(), vt))
        })
        .take(MAX_CACHE_ENTRIES)
        .collect();
    let Ok(data) = serde_json::to_vec(&filtered) else {
        return;
    };
    if data.len() > MAX_CACHE_FILE_BYTES {
        return;
    }
    let _ = crate::mc::install::safe_fs::write_atomic(path, &data);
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
        let id = id.trim();
        if id.is_empty() || id.len() > MAX_KEY_BYTES {
            continue;
        }
        if let Some(trimmed) = normalize_text(&text) {
            returned.insert(id.to_string(), trimmed);
        }
    }
    let mut added = 0usize;
    for id in requested {
        let key = cache_key(src, id);
        if key.len() > MAX_KEY_BYTES {
            continue;
        }
        if let Some(text) = returned.remove(id) {
            state.miss.remove(&key);
            if !state.map.contains_key(&key) && state.map.len() < MAX_CACHE_ENTRIES {
                state.map.insert(key, text);
                added += 1;
            }
        } else if !state.map.contains_key(&key) && state.miss.len() < MAX_CACHE_ENTRIES {
            state.miss.insert(key);
        }
    }
    added
}

/// 读取已缓存的中文简介；未命中返回 `None`。
pub fn cached_desc(src: i32, id: &str) -> Option<String> {
    let id = id.trim();
    if id.is_empty() || id.len() > MAX_KEY_BYTES {
        return None;
    }
    let key = cache_key(src, id);
    if key.len() > MAX_KEY_BYTES {
        return None;
    }
    let mut state = cache_slot().lock().unwrap_or_else(|e| e.into_inner());
    ensure_loaded(&mut state);
    state
        .map
        .get(&key)
        .filter(|s| !s.trim().is_empty())
        .cloned()
}

fn translate_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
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

fn parse_response_rows<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    max_bytes: usize,
    max_items: usize,
) -> Option<Vec<T>> {
    if bytes.len() > max_bytes {
        return None;
    }
    struct SeqVisitor<T> {
        max_items: usize,
        _marker: std::marker::PhantomData<T>,
    }
    impl<'de, T: serde::de::DeserializeOwned> serde::de::Visitor<'de> for SeqVisitor<T> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded JSON array")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let cap = seq.size_hint().unwrap_or(0).min(self.max_items);
            let mut out = Vec::with_capacity(cap);
            while let Some(item) = seq.next_element::<T>()? {
                if out.len() >= self.max_items {
                    return Err(serde::de::Error::custom("too many response items"));
                }
                out.push(item);
            }
            Ok(out)
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let rows = serde::Deserializer::deserialize_seq(
        &mut de,
        SeqVisitor::<T> {
            max_items,
            _marker: std::marker::PhantomData,
        },
    )
    .ok()?;
    de.end().ok()?;
    Some(rows)
}

fn parse_mr_batch_bytes(bytes: &[u8]) -> Option<Vec<(String, String)>> {
    parse_mr_batch_bytes_with_limit(bytes, MAX_RESPONSE_BYTES, MAX_RESPONSE_ITEMS)
}

fn parse_mr_batch_bytes_with_limit(
    bytes: &[u8],
    max_bytes: usize,
    max_items: usize,
) -> Option<Vec<(String, String)>> {
    let rows: Vec<MrResp> = parse_response_rows(bytes, max_bytes, max_items)?;
    Some(
        rows.into_iter()
            .filter_map(|r| {
                let id = r.project_id.trim();
                if id.is_empty() || id.len() > MAX_KEY_BYTES {
                    return None;
                }
                let text = normalize_text(&r.translated)?;
                Some((id.to_string(), text))
            })
            .collect(),
    )
}

fn parse_cf_batch_bytes(bytes: &[u8]) -> Option<Vec<(String, String)>> {
    parse_cf_batch_bytes_with_limit(bytes, MAX_RESPONSE_BYTES, MAX_RESPONSE_ITEMS)
}

fn parse_cf_batch_bytes_with_limit(
    bytes: &[u8],
    max_bytes: usize,
    max_items: usize,
) -> Option<Vec<(String, String)>> {
    let rows: Vec<CfResp> = parse_response_rows(bytes, max_bytes, max_items)?;
    Some(
        rows.into_iter()
            .filter_map(|r| {
                if r.modid == 0 {
                    return None;
                }
                let text = normalize_text(&r.translated)?;
                Some((r.modid.to_string(), text))
            })
            .collect(),
    )
}

async fn read_response_limited(mut resp: reqwest::Response, max_bytes: usize) -> Option<Vec<u8>> {
    if resp.content_length().is_some_and(|len| len > max_bytes as u64) {
        return None;
    }
    let initial = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
    let mut buf = Vec::with_capacity(initial);
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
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
    let bytes = read_response_limited(resp, MAX_RESPONSE_BYTES).await?;
    parse_mr_batch_bytes(&bytes)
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
    let bytes = read_response_limited(resp, MAX_RESPONSE_BYTES).await?;
    parse_cf_batch_bytes(&bytes)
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
            if id.is_empty() || id.len() > MAX_KEY_BYTES {
                continue;
            }
            if src == 1 && id.parse::<u64>().is_err() {
                continue;
            }
            let key = cache_key(src, id);
            if key.len() > MAX_KEY_BYTES {
                continue;
            }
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

    #[test]
    fn response_parser_enforces_bytes_items_and_text_limits() {
        let mr_json = r#"[{"project_id":"AANobbMI","translated":"  高性能渲染引擎  "},{"project_id":"empty","translated":"   "}]"#.as_bytes();
        let parsed = parse_mr_batch_bytes_with_limit(mr_json, mr_json.len(), 2).unwrap();
        assert_eq!(
            parsed,
            vec![("AANobbMI".to_string(), "高性能渲染引擎".to_string())]
        );
        assert_eq!(parse_mr_batch_bytes_with_limit(mr_json, mr_json.len() - 1, 2), None);
        assert_eq!(parse_mr_batch_bytes_with_limit(mr_json, mr_json.len(), 1), None);

        let cf_json = r#"[{"modid":394468,"translated":"渲染优化模组"},{"modid":0,"translated":"忽略零值"}]"#.as_bytes();
        let cf_parsed = parse_cf_batch_bytes_with_limit(cf_json, cf_json.len(), 2).unwrap();
        assert_eq!(
            cf_parsed,
            vec![("394468".to_string(), "渲染优化模组".to_string())]
        );
        assert_eq!(parse_cf_batch_bytes_with_limit(cf_json, cf_json.len() - 1, 2), None);
        assert_eq!(parse_cf_batch_bytes_with_limit(cf_json, cf_json.len(), 1), None);

        let ok_text = "a".repeat(MAX_TEXT_BYTES);
        let over_text = "a".repeat(MAX_TEXT_BYTES + 1);
        let text_json = serde_json::json!([
            { "project_id": "ok", "translated": ok_text },
            { "project_id": "too_long", "translated": over_text }
        ])
        .to_string();
        let filtered = parse_mr_batch_bytes(text_json.as_bytes()).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, "ok");
        assert_eq!(filtered[0].1.len(), MAX_TEXT_BYTES);
    }

    #[test]
    fn disk_cache_load_enforces_size_entries_and_text_limits() {
        let dir = crate::util::temp_test_dir("localize-trans-limits");
        let path = dir.join("res_translations.json");
        let payload = r#"{"mr:a":"简介一","mr:b":"简介二"}"#.as_bytes();
        std::fs::write(&path, payload).unwrap();

        let ok = load_map_from_with_limit(&path, payload.len(), 2);
        assert_eq!(ok.len(), 2);
        assert_eq!(ok.get("mr:a").map(String::as_str), Some("简介一"));

        assert!(load_map_from_with_limit(&path, payload.len() - 1, 2).is_empty());
        assert!(load_map_from_with_limit(&path, payload.len(), 1).is_empty());

        let long_map = serde_json::json!({
            "mr:ok": "正常简介",
            "mr:over": "x".repeat(MAX_TEXT_BYTES + 1),
        })
        .to_string();
        std::fs::write(&path, &long_map).unwrap();
        let loaded = load_map_from(&path);
        assert_eq!(loaded.get("mr:ok").map(String::as_str), Some("正常简介"));
        assert!(!loaded.contains_key("mr:over"));

        assert_eq!(read_limited(std::io::Cursor::new(b"12345"), 5), Some(b"12345".to_vec()));
        assert_eq!(read_limited(std::io::Cursor::new(b"123456"), 5), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
