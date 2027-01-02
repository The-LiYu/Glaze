//! 把 Modrinth 项目对到 MC 百科的 class 页面。
//!
//! Modrinth 的项目里没有百科编号，百科主页长这样：`https://www.mcmod.cn/class/2785.html`。
//! 所以先拿名字去搜索页（`search.mcmod.cn/s?key=`）搜一次，从结果里挑最像的那条：
//! 优先比标题括号里的英文名（百科习惯写成「钠 (Sodium)」），再退到包含匹配，最后才用中文名。

use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::Mutex;

const SEARCH: &str = "https://search.mcmod.cn/s?key=";
const PAGE: &str = "https://www.mcmod.cn/class/";

static CACHE: Lazy<Mutex<HashMap<String, u32>>> = Lazy::new(|| Mutex::new(HashMap::new()));

pub fn cached(key: &str) -> Option<u32> {
    CACHE.lock().ok().and_then(|m| m.get(key).copied())
}

pub fn remember(key: &str, id: u32) {
    if let Ok(mut m) = CACHE.lock() {
        m.insert(key.to_string(), id);
    }
}

pub fn page_url(id: u32) -> String {
    format!("{PAGE}{id}.html")
}

pub fn search_url(key: &str) -> String {
    format!("{SEARCH}{}", enc(key))
}

/// 搜一次并挑出 class 编号；找不到就是 None（调用方退回搜索页）
pub async fn find(ua: &str, key: &str, en: &str, zh: &str) -> Result<Option<u32>, String> {
    if let Some(id) = cached(key) {
        return Ok(Some(id));
    }
    let html = fetch(ua, key).await?;
    let items = parse(&html);
    let id = pick(&items, en, zh);
    if let Some(i) = id {
        remember(key, i);
    }
    Ok(id)
}

async fn fetch(ua: &str, key: &str) -> Result<String, String> {
    let resp = crate::net::client()
        .get(search_url(key))
        .header("User-Agent", ua)
        .header("Referer", "https://www.mcmod.cn/")
        .send()
        .await
        .map_err(|e| format!("连不上 MC 百科：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("MC 百科返回 HTTP {}", resp.status().as_u16()));
    }
    resp.text().await.map_err(|e| format!("读取 MC 百科失败：{e}"))
}

/// 从搜索页 HTML 里抽出 (class 编号, 标题)，按出现顺序
fn parse(html: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find(PAGE) {
        let after = &rest[i + PAGE.len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            rest = after;
            continue;
        }
        let tail = &after[digits.len()..];
        if !tail.starts_with(".html") {
            rest = after;
            continue;
        }
        let Ok(id) = digits.parse::<u32>() else {
            rest = tail;
            continue;
        };
        let text = tail
            .find('>')
            .and_then(|gt| {
                let t = &tail[gt + 1..];
                t.find("</a>").map(|end| clean(&t[..end]))
            })
            .unwrap_or_default();
        if !text.is_empty() && !text.contains(".html") && !out.iter().any(|(x, _)| *x == id) {
            out.push((id, text));
        }
        rest = tail;
    }
    out
}

fn clean(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .trim()
        .to_string()
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 「钠 · 扩展 (Sodium Extra)」→「Sodium Extra」
fn paren(s: &str) -> Option<&str> {
    let (open, ch) = s.char_indices().find(|&(_, c)| matches!(c, '(' | '（'))?;
    let rest = &s[open + ch.len_utf8()..];
    let close = rest.find([')', '）'])?;
    Some(&rest[..close])
}

fn pick(items: &[(u32, String)], en: &str, zh: &str) -> Option<u32> {
    let nen = norm(en);
    if !nen.is_empty() {
        // 1. 括号里的英文名完全一致
        if let Some((id, _)) = items
            .iter()
            .find(|(_, t)| paren(t).map(|p| norm(p) == nen).unwrap_or(false))
        {
            return Some(*id);
        }
        // 2. 整个标题归一化后完全一致（英文名当标题的条目）
        if let Some((id, _)) = items.iter().find(|(_, t)| norm(t) == nen) {
            return Some(*id);
        }
        // 3. 括号里带这个英文名（「钠 (Sodium)」命中 Sodium，但 Sodium 不会抢 Sodium Extra）
        if let Some((id, _)) = items
            .iter()
            .find(|(_, t)| paren(t).map(|p| norm(p).contains(&nen)).unwrap_or(false))
        {
            return Some(*id);
        }
    }
    // 4. 退回中文名包含
    if !zh.trim().is_empty() {
        if let Some((id, _)) = items.iter().find(|(_, t)| t.contains(zh.trim())) {
            return Some(*id);
        }
    }
    None
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HTML: &str = r#"<div class="result-item"><a target="_blank" href="https://www.mcmod.cn/class/2785.html"><em>钠</em> (Sodium)</a></div>
<div class="result-item"><a target="_blank" href="https://www.mcmod.cn/class/3701.html"><em>钠</em> · 扩展 (Sodium Extra)</a></div>
<div class="foot"><a target="_blank" href="https://www.mcmod.cn/class/2785.html">www.mcmod.cn/class/2785.html</a></div>"#;

    #[test]
    fn parses_and_picks() {
        let items = parse(HTML);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(pick(&items, "Sodium", "钠"), Some(2785));
        assert_eq!(pick(&items, "Sodium Extra", "钠"), Some(3701));
        assert_eq!(pick(&items, "Create", "机械动力"), None);
    }

    #[test]
    fn paren_parses_ascii_and_fullwidth_brackets() {
        assert_eq!(paren("钠 (Sodium)"), Some("Sodium"));
        assert_eq!(paren("钠 · 扩展 (Sodium Extra)"), Some("Sodium Extra"));
        assert_eq!(paren("钠（Sodium）"), Some("Sodium"));
        assert_eq!(paren("钠 · 扩展（Sodium Extra）"), Some("Sodium Extra"));
        assert_eq!(paren("机械动力（Create 中文）"), Some("Create 中文"));
        assert_eq!(paren("混合（Sodium)"), Some("Sodium"));
        assert_eq!(paren("混合 (Sodium）"), Some("Sodium"));
        assert_eq!(paren("空括号()"), Some(""));
        assert_eq!(paren("空括号（）"), Some(""));

        let items = vec![
            (2785, "钠（Sodium）".to_string()),
            (3701, "钠 · 扩展（Sodium Extra）".to_string()),
        ];
        assert_eq!(pick(&items, "Sodium", "钠"), Some(2785));
        assert_eq!(pick(&items, "Sodium Extra", "钠"), Some(3701));
    }

    #[test]
    fn paren_handles_missing_brackets() {
        assert_eq!(paren("无括号标题"), None);
        assert_eq!(paren(""), None);
        assert_eq!(paren("缺少右括号 (Sodium"), None);
        assert_eq!(paren("缺少右括号（Sodium"), None);
        assert_eq!(paren("缺少左括号 Sodium)"), None);
        assert_eq!(paren("缺少左括号 Sodium）"), None);
        assert_eq!(paren("末尾左括号("), None);
        assert_eq!(paren("末尾左括号（"), None);
    }
}
