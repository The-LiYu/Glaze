//! 游戏崩溃定位：退出码非 0 时扫 crash-reports 和 logs/latest.log，
//! 按已知特征给出「结论 + 关键行 + 建议 + 出处」。
//!
//! 只做纯文本匹配，不解析堆栈结构：目标是让玩家一眼知道是内存、Java、依赖还是模组冲突，
//! 而不是复刻 Minecraft 的完整日志解析器。

use std::path::Path;

use crate::settings;

/// 一次崩溃定位的结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CrashHit {
    /// 一句话结论，例如「内存不足（java.lang.OutOfMemoryError）」
    pub title: String,
    /// 命中的原始日志行（去掉 ANSI 颜色），过长会截断
    pub detail: String,
    /// 建议用户怎么做
    pub hint: String,
}

/// 扫目录下的崩溃报告与最新日志，返回（定位结果，命中的文件）
pub(crate) fn analyze(game_dir: &Path) -> Option<(CrashHit, std::path::PathBuf)> {
    // 优先看 crash-reports 里最新的那份（游戏硬崩时才会写），没有再退回 latest.log
    if let Some(path) = newest_crash_report_path(game_dir) {
        if let Some(text) = std::fs::read(&path)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
        {
            if let Some(hit) = analyze_text(&text) {
                return Some((hit, path));
            }
        }
    }
    let log = game_dir.join("logs").join("latest.log");
    let text = std::fs::read(&log).ok()?;
    analyze_text(&String::from_utf8_lossy(&text)).map(|hit| (hit, log))
}

/// crash-reports 里最新的报告路径
fn newest_crash_report_path(game_dir: &Path) -> Option<std::path::PathBuf> {
    let dir = game_dir.join("crash-reports");
    let mut best: Option<(std::path::PathBuf, std::time::SystemTime)> = None;
    for e in std::fs::read_dir(&dir).ok()?.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("txt") {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let Ok(t) = meta.modified() else { continue };
        if best.as_ref().map(|(_, bt)| t > *bt).unwrap_or(true) {
            best = Some((p, t));
        }
    }
    best.map(|(p, _)| p)
}

/// 一条匹配规则：日志里出现这个关键字，就用这段逻辑生成结论
type Rule = (&'static str, fn(&str, u32) -> CrashHit);

/// 纯文本版本的定位（便于单测，不碰文件系统）
pub(crate) fn analyze_text(raw: &str) -> Option<CrashHit> {
    let text = strip_ansi(raw);
    if text.trim().is_empty() {
        return None;
    }
    let memory = settings::Settings::load().memory_mb;

    // 顺序即优先级：越具体越靠前，越像是「根因」而不是「连带错误」
    let rules: &[Rule] = &[
        ("java.lang.OutOfMemoryError", |_, mem| CrashHit {
            title: "内存不足（OutOfMemoryError）".into(),
            detail: String::new(),
            hint: format!(
                "当前分配 {mem} MB。到设置里把内存调大（建议 4～8 GB，且别超过物理内存一半），\
                 或者减少模组 / 光影再试。"
            ),
        }),
        ("UnsupportedClassVersionError", |line, _| CrashHit {
            title: "Java 版本太低".into(),
            detail: String::new(),
            hint: format!(
                "{}。在设置里换成对应大版本的 Java（1.17+ 用 17，1.20.5+ 用 21）。",
                class_version_hint(line)
            ),
        }),
        ("has been compiled by a more recent version", |line, _| CrashHit {
            title: "Java 版本太低".into(),
            detail: String::new(),
            hint: format!("{}。换更高的 Java 大版本。", class_version_hint(line)),
        }),
        ("Missing or unsupported mandatory dependencies", |line, _| {
            let (mod_id, by) = dependency_of(line);
            CrashHit {
                title: match (&mod_id, &by) {
                    (Some(m), _) => format!("缺少前置模组：{m}"),
                    _ => "缺少前置模组".into(),
                },
                detail: String::new(),
                hint: match (&mod_id, &by) {
                    (Some(m), Some(b)) => format!("{b} 需要 {m}，把这个前置装进 mods 再启动。"),
                    _ => "按日志里 Mod ID 提示，把对应前置模组装进 mods。".into(),
                },
            }
        }),
        ("Incompatible mod set", |_, _| CrashHit {
            title: "模组之间互相冲突".into(),
            detail: String::new(),
            hint: "崩溃报告里有 Incompatibility list，按它列出的模组先禁用其中一个；\
                   常见是同一功能装了两份（如两个优化/两个 API 实现）。"
                .into(),
        }),
        ("ModResolutionException", |_, _| CrashHit {
            title: "模组依赖没解析通过".into(),
            detail: String::new(),
            hint: "多半是缺前置或版本区间不对，看崩溃报告里 requires / missing 那几行。".into(),
        }),
        ("java.lang.NoClassDefFoundError", |_, _| CrashHit {
            title: "模组或库和当前游戏版本不匹配（NoClassDefFoundError）".into(),
            detail: String::new(),
            hint: "检查报错里那个类属于哪个模组，多半是它不支持当前 MC 或加载器版本。".into(),
        }),
        ("java.lang.NoSuchMethodError", |_, _| CrashHit {
            title: "模组调用了不存在的接口（NoSuchMethodError）".into(),
            detail: String::new(),
            hint: "常见于模组版本比游戏/加载器新或旧，先升级或降级该模组。".into(),
        }),
        ("java.lang.ClassNotFoundException", |_, _| CrashHit {
            title: "缺少类（ClassNotFoundException）".into(),
            detail: String::new(),
            hint: "模组少打包了依赖，或 libraries 没下全，用「重装修复」补一遍。".into(),
        }),
        ("Pixel format not accelerated", |_, _| CrashHit {
            title: "显卡驱动 / OpenGL 不可用".into(),
            detail: String::new(),
            hint: "更新显卡驱动；笔记本切到独显；远程桌面、虚拟机、无显卡环境常出这个。".into(),
        }),
        ("GLFW error", |line, _| CrashHit {
            title: "创建游戏窗口失败（GLFW）".into(),
            detail: String::new(),
            hint: format!("{}。多半是显卡驱动/远程桌面，换成窗口模式再试。", after(line, "GLFW error")),
        }),
        ("Couldn't download", |_, _| CrashHit {
            title: "有文件没下全".into(),
            detail: String::new(),
            hint: "用版本设置里的「重装修复」补齐文件；频繁失败就换个下载源。".into(),
        }),
        ("Invalid maximum heap size", |_, _| CrashHit {
            title: "JVM 内存参数写错了".into(),
            detail: String::new(),
            hint: "检查设置里的 JVM 参数，-Xmx 必须是合法值（如 -Xmx4G）。".into(),
        }),
        ("Error occurred during initialization of VM", |line, _| CrashHit {
            title: "JVM 起不来".into(),
            detail: String::new(),
            hint: format!(
                "{}。多半是 Java 路径不对或参数冲突，先清空 JVM 参数再试。",
                after(line, "Error occurred during initialization of VM")
            ),
        }),
    ];

    for (needle, build) in rules.iter().copied() {
        if let Some((idx, line)) = find_line(&text, needle) {
            let mut hit = build(line, memory);
            // 结论来自 Description 时，detail 用那一行；其余规则用命中的原始行
            if hit.detail.is_empty() {
                hit.detail = format!("第 {idx} 行：{}", truncate(line.trim(), 160));
            }
            return Some(hit);
        }
    }

    // 具体规则都没命中，但崩溃报告首行有 Description（Minecraft 自己分的类），拿它当结论
    if let Some((idx, line)) = find_line(&text, "Description: ") {
        return Some(CrashHit {
            title: format!("游戏崩溃：{}", truncate(after(line, "Description: "), 80)),
            detail: format!("第 {idx} 行：{}", truncate(line.trim(), 160)),
            hint: "看崩溃报告里第一条 Caused by 指向的模组，先禁用最近装的那个再试。".into(),
        });
    }

    // 没命中具体规则：只要日志里有异常，就把最后一条 Caused by 抬出来当结论
    if let Some((idx, line)) = last_line_with(&text, "Caused by: ") {
        return Some(CrashHit {
            title: "游戏抛出异常后退出".into(),
            detail: format!("第 {idx} 行：{}", truncate(line.trim(), 160)),
            hint: "按这条 Caused by 里的类名去搜模组名，多半就是它。".into(),
        });
    }
    if let Some((idx, line)) = find_line(&text, "Exception") {
        return Some(CrashHit {
            title: "游戏抛出异常后退出".into(),
            detail: format!("第 {idx} 行：{}", truncate(line.trim(), 160)),
            hint: "把这条异常和它下面几行一起看，通常能看出是哪个模组。".into(),
        });
    }
    None
}

/// 去掉 ANSI 颜色控制符（MC 日志里偶尔带）
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // ESC [ ... m
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn find_line<'a>(text: &'a str, needle: &str) -> Option<(usize, &'a str)> {
    text.lines()
        .enumerate()
        .find(|(_, l)| l.contains(needle))
        .map(|(i, l)| (i + 1, l))
}

fn last_line_with<'a>(text: &'a str, needle: &str) -> Option<(usize, &'a str)> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| l.contains(needle))
        .last()
        .map(|(i, l)| (i + 1, l))
}

fn after<'a>(line: &'a str, key: &str) -> &'a str {
    line.split_once(key).map(|(_, r)| r).unwrap_or("").trim()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// 从 UnsupportedClassVersionError 那行里认出目标 Java 大版本
fn class_version_hint(line: &str) -> String {
    let major = line
        .split_once("class file version ")
        .and_then(|(_, r)| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|d| d.parse::<u32>().ok());
    match major {
        Some(m) => {
            let java = match m {
                52 => "8",
                53 => "9",
                54 => "10",
                55 => "11",
                56 => "12",
                57 => "13",
                58 => "14",
                59 => "15",
                60 => "16",
                61 => "17",
                62 => "18",
                63 => "19",
                64 => "20",
                65 => "21",
                _ => "更高版本",
            };
            format!("这个 mod/库是用 Java {java} 编译的（class 版本 {m}），当前 Java 比它低")
        }
        None => "有组件是用更高版本 Java 编译的".to_string(),
    }
}

/// 从依赖缺失那行里取出 (缺少的 Mod ID, 谁需要它)
fn dependency_of(line: &str) -> (Option<String>, Option<String>) {
    let pick = |key: &str| -> Option<String> {
        let (_, rest) = line.split_once(key)?;
        let rest = rest.trim_start_matches([' ', '\'', '"']);
        let end = rest.find(['\'', '"', ',']).unwrap_or(rest.len());
        let v = rest[..end].trim();
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    };
    (pick("Mod ID: "), pick("Requested by: "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oom_wins_over_generic_exception() {
        let text = "java.lang.OutOfMemoryError: Java heap space\n\tat net.minecraft.Foo\nException in thread main";
        let hit = analyze_text(text).unwrap();
        assert!(hit.title.contains("内存不足"), "{}", hit.title);
        assert!(hit.detail.contains("第 1 行"));
    }

    #[test]
    fn missing_dependency_extracts_mod_id() {
        let text = "Missing or unsupported mandatory dependencies: Mod ID: 'cloth-config', Requested by: 'sodium-extra', Expected range: '[11,)', Actual version: '[MISSING]'";
        let hit = analyze_text(text).unwrap();
        assert!(hit.title.contains("cloth-config"), "{}", hit.title);
        assert!(hit.hint.contains("sodium-extra"), "{}", hit.hint);
    }

    #[test]
    fn plain_log_without_error_returns_none() {
        assert!(analyze_text("[12:00:00] [main/INFO]: Loading Minecraft\n[12:00:01] [main/INFO]: Done").is_none());
    }

    #[test]
    fn falls_back_to_caused_by() {
        let text = "java.lang.RuntimeException: boom\nCaused by: java.lang.IllegalStateException: detail";
        let hit = analyze_text(text).unwrap();
        assert!(hit.detail.contains("Caused by"), "{}", hit.detail);
    }
}
