//! 经典资源的中文名与分类词表。
//!
//! 名字参考 MC 百科（mcmod.cn）的通行译名；没收录的项目就照 Modrinth 原名显示。
//! 两个用途：列表里分层显示「中文名 | 英文名」，以及用中文关键词反查英文项目。

/// (Modrinth slug, 中文名)
const ZH: &[(&str, &str)] = &[
    // 优化 / 性能
    ("sodium", "钠"),
    ("lithium", "锂"),
    ("iris", "虹膜光影"),
    ("indium", "铟"),
    ("sodium-extra", "钠：扩展"),
    ("embeddium", "内嵌式渲染优化"),
    ("rubidium", "铷"),
    ("magnesium", "镁"),
    ("oculus", "眼"),
    ("entityculling", "实体渲染机制优化"),
    ("ferritecore", "铁氧体磁芯"),
    ("memoryleakfix", "内存泄漏修复"),
    ("krypton", "氪"),
    ("lazydfu", "惰性 DFU"),
    ("c2me-fabric", "并发区块管理引擎"),
    ("modernfix", "现代修复"),
    ("immediatelyfast", "立即快速"),
    ("noisium", "噪声生成优化"),
    ("threadtweak", "线程微调"),
    ("starlight", "星光"),
    ("dynamic-lights", "动态光源"),
    ("lambdynamiclights", "Lamb 动态光源"),
    ("continuity", "连续材质"),
    ("cull-leaves", "树叶剔除"),
    ("betterf3", "更好的 F3"),
    ("no-chat-reports", "禁用聊天举报"),
    // 前置 / 库
    ("fabric-api", "Fabric API"),
    ("cloth-config", "布制配置 API"),
    ("architectury-api", "Architectury API"),
    ("geckolib", "GeckoLib 动画库"),
    ("patchouli", "帕秋莉手册"),
    ("curios", "饰品栏"),
    ("trinkets", "饰品"),
    ("kubejs", "KubeJS 脚本"),
    ("modmenu", "模组菜单"),
    ("jade", "玉"),
    ("appleskin", "苹果皮"),
    ("jei", "JEI 物品管理器"),
    ("rei", "REI 物品管理器"),
    ("emi", "EMI 物品管理器"),
    // 玩法
    ("create", "机械动力"),
    ("farmers-delight", "农夫乐事"),
    ("twilightforest", "暮色森林"),
    ("applied-energistics-2", "应用能源 2"),
    ("mekanism", "通用机械"),
    ("thermal-expansion", "热力膨胀"),
    ("botania", "植物魔法"),
    ("blood-magic", "血魔法"),
    ("tinkers-construct", "匠魂"),
    ("immersive-engineering", "沉浸工程"),
    ("sophisticated-backpacks", "精致背包"),
    ("waystones", "传送石碑"),
    ("terralith", "Terralith 地形扩展"),
    ("biomes-o-plenty", "超多生物群系"),
    ("oh-the-biomes-youll-go", "你将去的生物群系"),
    ("xaeros-minimap", "Xaero 小地图"),
    ("xaeros-world-map", "Xaero 世界地图"),
    // 光影 / 资源包 / 整合包
    ("complementary-reimagined", "互补光影 · 重制"),
    ("complementary-unbound", "互补光影 · 无界"),
    ("bsl-shaders", "BSL 光影"),
    ("photon-shader", "光子光影"),
    ("makeup-ultra-fast-shaders", "极速光影"),
    ("faithful-32x", "忠于原版 32x"),
    ("stay-true", "保持真实"),
    ("fresh-animations", "新鲜动画"),
    ("vanilla-tweaks", "原版微调"),
    ("fabulously-optimized", "极佳优化整合包"),
    ("simply-optimized", "简单优化整合包"),
    ("adrenaline", "肾上腺素整合包"),
];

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

/// slug → 中文名
pub fn zh_of(slug: &str) -> Option<&'static str> {
    ZH.iter()
        .find(|(s, _)| s.eq_ignore_ascii_case(slug))
        .map(|(_, z)| *z)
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

/// 中文关键词 → 一批英文检索词（项目名 + slug），用于拿中文去查 Modrinth
pub fn search_hints(query: &str) -> Vec<String> {
    let q = query.trim();
    if q.is_empty() || !has_cjk(q) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for (slug, zh) in ZH {
        if zh.contains(q) {
            // slug 命中最准（Modrinth 搜索会把 slug 完全匹配排前面）
            out.push(slug.to_string());
        }
    }
    out.truncate(6);
    out
}

/// 结果里按中文名兜底再筛一遍（比如「钠」这类短查询）
pub fn matches_zh(slug: &str, title: &str, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    if title.to_lowercase().contains(&q) {
        return true;
    }
    match zh_of(slug) {
        Some(z) => z.to_lowercase().contains(&q),
        None => false,
    }
}
