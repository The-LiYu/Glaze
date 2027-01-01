//! 经典资源的中文名、分类词表与简介异步翻译。
//!
//! 名字参考 MC 百科（mcmod.cn）的通行译名；没收录的项目就照原名显示。
//! 用途：
//! 1. 列表与详情分层显示「中文名 | 英文名」（支持 Modrinth / CurseForge 双源 slug 与后缀归一化）；
//! 2. 中文关键词反查英文项目（支持中文主名与常见别名/简称）；
//! 3. 通过 MCIM 异步补充中文简介并本地缓存。

mod dict;
mod translate;

pub use translate::{cached_desc, fetch_desc_batch};

use dict::{ModEntry, MODS};
use std::collections::HashMap;
use std::sync::OnceLock;

/// 常见加载器/移植版 slug 后缀（按从长到短排列，避免只剥掉一半）
const STRIP_SUFFIXES: &[&str] = &[
    "-refabricated",
    "-continuation",
    "-unofficial",
    "-neoforge",
    "-reforged",
    "-fabric",
    "-legacy",
    "-reborn",
    "-quilt",
    "-forge",
    "-port",
    "-fork",
    "-mod",
    "-mc",
];

struct Index {
    slug_map: HashMap<String, usize>,
    norm_map: HashMap<String, usize>,
}

fn index() -> &'static Index {
    static IDX: OnceLock<Index> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut slug_map = HashMap::new();
        let mut norm_map = HashMap::new();
        for (i, entry) in MODS.iter().enumerate() {
            for &slug in entry.slugs {
                let c = canonical_slug(slug);
                if !c.is_empty() {
                    slug_map.entry(c).or_insert(i);
                }
                let n = norm_key(slug);
                if !n.is_empty() {
                    norm_map.entry(n).or_insert(i);
                }
            }
        }
        Index { slug_map, norm_map }
    })
}

/// 规范化 slug：去首尾空白、转 ASCII 小写、`_` 与空白转 `-`、合并连续 `-`
fn canonical_slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for c in s.trim().chars() {
        let mapped = match c {
            '_' | ' ' | '-' => '-',
            c if c.is_ascii() => c.to_ascii_lowercase(),
            other => other,
        };
        if mapped == '-' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(mapped);
            prev_dash = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// 仅保留 ASCII 字母数字并转小写
fn norm_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 去掉标题末尾的括号标注，如 `Sodium (Fabric)` / `Create [Forge]` → `Sodium` / `Create`
fn strip_trailing_tag(title: &str) -> &str {
    let mut t = title.trim();
    loop {
        let stripped = if t.ends_with(')') {
            t.rfind('(').map(|i| t[..i].trim())
        } else if t.ends_with(']') {
            t.rfind('[').map(|i| t[..i].trim())
        } else if t.ends_with('）') {
            t.rfind('（').map(|i| t[..i].trim())
        } else {
            None
        };
        match stripped {
            Some(next) if !next.is_empty() => t = next,
            _ => break,
        }
    }
    t
}

fn entry_by_slug(slug: &str) -> Option<&'static ModEntry> {
    let idx = index();
    let canon = canonical_slug(slug);
    if canon.is_empty() {
        return None;
    }
    if let Some(&i) = idx.slug_map.get(&canon) {
        return Some(&MODS[i]);
    }
    let mut trimmed = canon.as_str();
    loop {
        let mut changed = false;
        for suf in STRIP_SUFFIXES {
            if let Some(rest) = trimmed.strip_suffix(suf) {
                if rest.len() >= 3 {
                    if let Some(&i) = idx.slug_map.get(rest) {
                        return Some(&MODS[i]);
                    }
                    let nr = norm_key(rest);
                    if let Some(&i) = idx.norm_map.get(&nr) {
                        return Some(&MODS[i]);
                    }
                    trimmed = rest;
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let n = norm_key(&canon);
    idx.norm_map.get(&n).map(|&i| &MODS[i])
}

fn entry_for(slug: &str, title: &str) -> Option<&'static ModEntry> {
    if let Some(e) = entry_by_slug(slug) {
        return Some(e);
    }
    let t = title.trim();
    if t.is_empty() || has_cjk(t) {
        return None;
    }
    let cleaned = strip_trailing_tag(t);
    let n = norm_key(cleaned);
    if n.is_empty() {
        return None;
    }
    index().norm_map.get(&n).map(|&i| &MODS[i])
}

/// Modrinth 分类 → 中文标签；没收录的返回空，界面上就不显示
pub fn cat_zh(cat: &str) -> &'static str {
    match cat {
        "optimization" => "性能优化",
        "decoration" => "装饰",
        "utility" => "实用",
        "library" => "支持库",
        "adventure" => "冒险",
        "worldgen" => "世界生成",
        "mobs" => "生物",
        "equipment" => "装备",
        "magic" => "魔法",
        "technology" => "科技",
        "storage" => "存储",
        "food" => "食物",
        "game-mechanics" => "游戏机制",
        "management" => "管理",
        "minigame" => "小游戏",
        "transportation" => "交通",
        "cursed" => "诡异",
        "social" => "社交",
        "economy" => "经济",
        "api" => "接口",
        "gui" => "界面",
        "fonts" => "字体",
        "audio" => "音频",
        "structures" => "结构",
        "biomes" => "生物群系",
        "dimensions" => "维度",
        "ores" => "矿物",
        "armor" => "盔甲",
        "tools" => "工具",
        "combat" => "战斗",
        "redstone" => "红石",
        "automation" => "自动化",
        "energy" => "能源",
        "fluids" => "流体",
        "chunks" => "区块",
        "shaders" => "光影",
        "tweaks" => "微调",
        "datapack" => "数据包",
        "realistic" => "写实",
        "simplistic" => "简约",
        "themed" => "主题",
        "combat-pvp" => "PVP",
        "modpacks" => "整合包",
        _ => "",
    }
}

/// slug → 中文名（支持规范化与常见移植后缀剥离）
#[cfg(test)]
pub fn zh_of(slug: &str) -> Option<&'static str> {
    entry_by_slug(slug).map(|e| e.zh)
}

/// (slug, title) → 中文名（先查 slug，未命中时对去尾标注后的英文标题做精确归一化匹配）
pub fn zh_for(slug: &str, title: &str) -> Option<&'static str> {
    entry_for(slug, title).map(|e| e.zh)
}

/// CurseForge 分类 → 中文标签。slug 大部分与 Modrinth 重名，先查上面那张表，
/// 剩下的是 CF 自己的一套写法（world-gen / api-and-library 之类）
pub fn cf_cat_zh(slug: &str) -> &'static str {
    let z = cat_zh(slug);
    if !z.is_empty() {
        return z;
    }
    match slug {
        "map-and-information" => "地图与信息",
        "api-and-library" => "API 与支持库",
        "world-gen" => "世界生成",
        "world-biomes" => "生物群系",
        "world-ores-resources" => "矿物与资源",
        "world-structures" => "结构",
        "world-dimensions" => "维度",
        "world-mobs" => "生物",
        "technology-processing" => "加工",
        "technology-player-transport" => "玩家运输",
        "technology-item-fluid-energy-transport" => "物流",
        "technology-farming" => "农业",
        "technology-energy" => "能源",
        "technology-equipment" => "装备",
        "technology-redstone" => "红石",
        "adventure-and-rpg" => "冒险与 RPG",
        "mini-game" => "小游戏",
        "small-light" => "轻量",
        "extra-large" => "大型",
        "tech" => "科技",
        "hardcore" => "硬核",
        "quests" => "任务",
        "exploration" => "探索",
        "cosmetic" => "装饰",
        "twitch-integration" => "直播集成",
        "addons" => "扩展",
        "weapons" => "武器",
        "ore-gen" => "矿物",
        "processing" => "加工",
        "player-transport" => "玩家运输",
        "armor" => "盔甲",
        "tools" => "工具",
        "food" => "食物",
        "storage" => "存储",
        "transport" => "交通",
        "utility" => "实用",
        "library" => "支持库",
        "mobs" => "生物",
        _ => "",
    }
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// 查询词里有没有汉字（决定走不走中文词表）
pub fn is_cn(s: &str) -> bool {
    has_cjk(s)
}

fn score_text(candidate: &str, query_lower: &str, q_chars: usize) -> u8 {
    let cl = candidate.to_lowercase();
    if cl == query_lower {
        3
    } else if cl.starts_with(query_lower) {
        2
    } else if cl.contains(query_lower) || (q_chars >= 2 && query_lower.contains(&cl)) {
        1
    } else {
        0
    }
}

/// 中文关键词 → 一批按相关度排序的英文检索词（首选 slug），用于拿中文去查 Modrinth / CurseForge
pub fn search_hints(query: &str) -> Vec<String> {
    let q = query.trim();
    if q.is_empty() || !has_cjk(q) {
        return Vec::new();
    }
    let ql = q.to_lowercase();
    let q_chars = ql.chars().count();
    let mut scored: Vec<(u8, usize, &'static str)> = Vec::new();
    for (i, entry) in MODS.iter().enumerate() {
        let mut best = score_text(entry.zh, &ql, q_chars);
        for &alias in entry.aliases {
            let s = score_text(alias, &ql, q_chars);
            if s > best {
                best = s;
            }
        }
        if best > 0 {
            if let Some(&first_slug) = entry.slugs.first() {
                scored.push((best, i, first_slug));
            }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: Vec<String> = Vec::new();
    for (_, _, slug) in scored {
        if !out.iter().any(|s| s == slug) {
            out.push(slug.to_string());
            if out.len() >= 8 {
                break;
            }
        }
    }
    out
}

/// 结果里按中文名与别名兜底匹配（比如「钠」「精妙背包」「杰伊」）
pub fn matches_zh(slug: &str, title: &str, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    if title.to_lowercase().contains(&q) {
        return true;
    }
    let Some(entry) = entry_for(slug, title) else {
        return false;
    };
    if entry.zh.to_lowercase().contains(&q) {
        return true;
    }
    entry.aliases.iter().any(|a| a.to_lowercase().contains(&q))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// 原有 68 条核心词目必须全部保留且可命中
    const LEGACY_SLUGS: &[&str] = &[
        "sodium",
        "lithium",
        "iris",
        "indium",
        "sodium-extra",
        "embeddium",
        "rubidium",
        "magnesium",
        "oculus",
        "entityculling",
        "ferritecore",
        "memoryleakfix",
        "krypton",
        "lazydfu",
        "c2me-fabric",
        "modernfix",
        "immediatelyfast",
        "noisium",
        "threadtweak",
        "starlight",
        "dynamic-lights",
        "lambdynamiclights",
        "continuity",
        "cull-leaves",
        "betterf3",
        "no-chat-reports",
        "fabric-api",
        "cloth-config",
        "architectury-api",
        "geckolib",
        "patchouli",
        "curios",
        "trinkets",
        "kubejs",
        "modmenu",
        "jade",
        "appleskin",
        "jei",
        "rei",
        "emi",
        "create",
        "farmers-delight",
        "twilightforest",
        "applied-energistics-2",
        "mekanism",
        "thermal-expansion",
        "botania",
        "blood-magic",
        "tinkers-construct",
        "immersive-engineering",
        "sophisticated-backpacks",
        "waystones",
        "terralith",
        "biomes-o-plenty",
        "oh-the-biomes-youll-go",
        "xaeros-minimap",
        "xaeros-world-map",
        "complementary-reimagined",
        "complementary-unbound",
        "bsl-shaders",
        "photon-shader",
        "makeup-ultra-fast-shaders",
        "faithful-32x",
        "stay-true",
        "fresh-animations",
        "vanilla-tweaks",
        "fabulously-optimized",
        "simply-optimized",
        "adrenaline",
    ];

    #[test]
    fn dictionary_integrity_and_legacy_coverage() {
        assert!(MODS.len() >= 300, "expected >= 300 entries, got {}", MODS.len());
        let mut seen = HashSet::new();
        for entry in MODS {
            assert!(!entry.zh.trim().is_empty(), "empty zh name");
            assert!(!entry.slugs.is_empty(), "empty slugs for {}", entry.zh);
            for &slug in entry.slugs {
                let c = canonical_slug(slug);
                assert!(!c.is_empty(), "empty canonical slug for {}", entry.zh);
                assert!(
                    seen.insert(c.clone()),
                    "duplicate canonical slug `{c}` (entry: {})",
                    entry.zh
                );
            }
        }
        for &slug in LEGACY_SLUGS {
            assert!(zh_of(slug).is_some(), "missing legacy slug `{slug}`");
        }
    }

    #[test]
    fn dual_source_and_suffix_normalization() {
        assert_eq!(zh_of("twilightforest"), Some("暮色森林"));
        assert_eq!(zh_of("the-twilight-forest"), Some("暮色森林"));
        assert_eq!(zh_of("iris"), Some("虹膜光影"));
        assert_eq!(zh_of("irisshaders"), Some("虹膜光影"));
        assert_eq!(zh_of("farmers-delight-refabricated"), Some("农夫乐事"));
        assert_eq!(zh_of("create-fabric"), Some("机械动力"));
        assert_eq!(zh_of("sodium-neoforge"), Some("钠"));
        assert_eq!(zh_of("Sodium_Fabric"), Some("钠"));

        assert_eq!(zh_for("unknown-slug", "Sodium (Fabric)"), Some("钠"));
        assert_eq!(zh_for("unknown-slug", "Create [Forge]"), Some("机械动力"));
        // 不能把附属或包含词误匹配成父模组
        assert_eq!(zh_for("create-new-age", "Create: New Age"), Some("机械动力：新时代"));
        assert_eq!(zh_for("create-unlisted-addon", "Create: Unlisted Addon"), None);
    }

    #[test]
    fn search_hints_and_aliases() {
        let bp = search_hints("精妙背包");
        assert_eq!(bp.first().map(String::as_str), Some("sophisticated-backpacks"));

        let cr = search_hints("机械动力");
        assert_eq!(cr.first().map(String::as_str), Some("create"));

        let jei = search_hints("杰伊");
        assert_eq!(jei.first().map(String::as_str), Some("jei"));

        let mm = search_hints("小地图");
        assert!(mm.contains(&"xaeros-minimap".to_string()));

        assert!(matches_zh("sophisticated-backpacks", "Sophisticated Backpacks", "精妙背包"));
        assert!(matches_zh("jei", "Just Enough Items", "杰伊"));
        assert!(matches_zh("sodium", "Sodium", "钠"));
        assert!(!matches_zh("unrelated", "Unrelated Mod", "机械动力"));
    }
}
