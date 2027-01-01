//! 游戏崩溃定位：退出码非 0 时扫 crash-reports 和 logs/latest.log，
//! 按已知特征给出「结论 + 关键行 + 建议 + 出处」。
//!
//! 只做纯文本匹配，不解析堆栈结构：目标是让玩家一眼知道是内存、Java、依赖还是模组冲突，
//! 而不是复刻 Minecraft 的完整日志解析器。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::settings;

/// 崩溃定位最多读取的游戏日志大小（超大日志只看尾部）。
const MAX_CRASH_TEXT_BYTES: u64 = 16 * 1024 * 1024;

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

/// 扫目录下的崩溃报告与日志，返回（定位结果，命中的文件）
///
/// 顺序：crash-reports（游戏硬崩才写）→ logs/latest.log（游戏正常跑起来才有）
/// → logs/launcher-output.log（启动器自己转发的 stdout/stderr，游戏没活到写日志时的唯一线索）
pub(crate) fn analyze(game_dir: &Path, code: i64) -> Option<(CrashHit, std::path::PathBuf)> {
    if let Some(path) = newest_crash_report_path(game_dir) {
        if let Some(text) = read_text(&path) {
            if let Some(hit) = analyze_text(&text, code) {
                return Some((hit, path));
            }
        }
    }
    // latest.log 是游戏自己的日志，有它就以它为准：
    // launcher-output.log 里是 stdout 的 XML 事件流，同一条 WARN 会被拆成好几行，
    // 级别信息丢了之后很容易把模组探测可选类的提示当成崩溃原因。
    let has_game_log = game_dir
        .join("logs")
        .join("latest.log")
        .metadata()
        .map(|m| m.len() > 0)
        .unwrap_or(false);
    let sources: &[&str] = if has_game_log {
        &["latest.log"]
    } else {
        &["latest.log", "launcher-output.log"]
    };
    for name in sources {
        let path = game_dir.join("logs").join(name);
        if let Some(text) = read_text(&path) {
            if let Some(hit) = analyze_text(&text, code) {
                return Some((hit, path));
            }
        }
    }
    None
}

fn read_text(path: &Path) -> Option<String> {
    // 只读普通单链接文件，避免日志位置被链接替换后读到游戏目录以外的文件。
    let (mut file, _id, links) =
        crate::mc::install::resource_target::open_regular_file(path, "游戏日志", false).ok()?;
    if links != 1 {
        return None;
    }
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    if len > MAX_CRASH_TEXT_BYTES {
        file.seek(SeekFrom::Start(len - MAX_CRASH_TEXT_BYTES)).ok()?;
    }
    let mut tail = file.take(MAX_CRASH_TEXT_BYTES);
    tail.read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// 退出码翻译：这些是进程被系统/JVM 直接干掉时才会出现的码
pub(crate) fn decode_exit(code: i64) -> &'static str {
    match code as i32 {
        -805306369 => "JVM 异常终止（0xCFFFFFFF），常见于 Java 版本和游戏 / LWJGL 不匹配，或启动参数把 JVM 弄崩了",
        -1073741819 => "进程访问冲突（0xC0000005），常见于显卡驱动、模组里的原生库或内存问题",
        -1073741571 => "栈溢出（0xC00000FD），多半是某个模组递归太深",
        -1073740791 => "栈缓冲溢出（0xC0000409），常见于原生库崩溃",
        1 => "游戏自己退出的（多半是报错后退出，或者被结束进程）",
        -1 => "进程没有返回退出码（被系统或杀毒直接结束）",
        _ => "",
    }
}

/// crash-reports 里最新的报告路径
pub(crate) fn newest_crash_report_path(game_dir: &Path) -> Option<std::path::PathBuf> {
    let dir = game_dir.join("crash-reports");
    let mut best: Option<(std::path::PathBuf, std::time::SystemTime)> = None;
    for e in std::fs::read_dir(&dir).ok()?.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("txt") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if crate::mc::install::resource_target::is_reparse(&meta) || !meta.is_file() {
            continue;
        }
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
pub(crate) fn analyze_text(raw: &str, code: i64) -> Option<CrashHit> {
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
        // LWJGL 报 JNI 版本不支持：几乎都是 Java 太旧（游戏用高版本编译的原生库）
        ("Unsupported JNI version", |_, _| CrashHit {
            title: "Java 版本太旧，LWJGL 起不来".into(),
            detail: String::new(),
            hint: "这个版本的原生库需要更高的 Java（1.17+ 用 Java 17，1.20.5+ 用 21）。\
                   到设置里换成对应大版本的 Java 再启动。"
                .into(),
        }),
        // JVM 直接崩溃会在工作目录留 hs_err_pid*.log
        ("A fatal error has been detected by the Java Runtime Environment", |_, _| CrashHit {
            title: "JVM 自身崩溃（不是游戏代码的错）".into(),
            detail: String::new(),
            hint: "看游戏目录里的 hs_err_pid*.log，头部会写 SIGSEGV/EXCEPTION_ACCESS_VIOLATION \
                   以及出问题的模块；常见是显卡驱动、内存超频或模组里的原生库。"
                .into(),
        }),
        ("Could not reserve enough space", |_, mem| CrashHit {
            title: "内存参数超过系统能给的上限".into(),
            detail: String::new(),
            hint: format!("当前设置 {mem} MB，可能超过系统可用内存或 32 位 Java 的上限，把它调小再试。"),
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
        // "Unsupported JNI version" 这行几乎每局都会打（有的模组自带老 JNI 库），
        // 只有退出码正好是 JVM 异常终止（0xCFFFFFFF）时才把它当根因
        if needle == "Unsupported JNI version" && code as i32 != -805306369 {
            continue;
        }
        if let Some((idx, line)) = find_line_clean(&text, needle) {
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

    // 没命中具体规则：只在日志尾部找异常。
    // 崩溃原因几乎总在最后几行，开头那些 FileNotFoundException / StatusLogger 之类是无害噪音，
    // 不加这道限制就会把它们当成崩溃原因报出去。
    if let Some((idx, line)) = tail_line_with(&text, "Caused by: ") {
        return Some(CrashHit {
            title: "游戏抛出异常后退出".into(),
            detail: format!("第 {idx} 行：{}", truncate(line.trim(), 160)),
            hint: "按这条 Caused by 里的类名去搜模组名，多半就是它。".into(),
        });
    }
    if let Some((idx, line)) = tail_line_with(&text, "Exception") {
        // 异常本身可能只是「in is null」这种没营养的话，但紧跟着的堆栈第一帧通常写着是哪个模组
        let blame = mod_from_frames(&text, idx);
        let title = match &blame {
            Some(m) => format!("模组 {m} 抛出异常，游戏没能起来"),
            None => "游戏抛出异常后退出".into(),
        };
        return Some(CrashHit {
            title,
            detail: format!("第 {idx} 行：{}", truncate(line.trim(), 160)),
            hint: match &blame {
                Some(m) => format!(
                    "先把这个模组从 mods 里挪走再启动，能起来就说明是它的问题；\
                     再去查 {m} 和当前 MC / 加载器版本对不对得上。"
                ),
                None => "把这条异常和它下面几行一起看，通常能看出是哪个模组。".into(),
            },
        });
    }
    None
}

/// 从异常后面的堆栈里认出模组名：Forge 的帧长这样 `at TRANSFORMER/iceandfire@2.1.13/...`
fn mod_from_frames(text: &str, exception_line: usize) -> Option<String> {
    text.lines()
        .skip(exception_line)
        .take(15)
        .find_map(|l| {
            let t = l.trim_start().strip_prefix("at ")?.strip_prefix("TRANSFORMER/")?;
            let id = t.split('@').next().unwrap_or("").trim();
            (!id.is_empty()).then(|| id.to_string())
        })
}

/// 只在日志最后四分之一里往回找关键字，跳过日志框架自己的噪音行
fn tail_line_with<'a>(text: &'a str, needle: &str) -> Option<(usize, &'a str)> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len() * 3 / 4;
    lines
        .iter()
        .enumerate()
        .skip(start)
        .rev()
        .filter(|(_, l)| l.contains(needle) && !is_noise_line(l) && !is_soft_line(l))
        .map(|(i, l)| (i + 1, *l))
        .next()
}

/// 这些行的「异常」是日志组件自己的抱怨，跟游戏为什么退出无关
fn is_noise_line(line: &str) -> bool {
    const NOISE: &[&str] = &[
        "StatusLogger",
        "log4j",
        "Log4j",
        "Failed to parse value",
        "log_configs",
    ];
    NOISE.iter().any(|n| line.contains(n))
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

/// 只在「不是 WARN/INFO 那种试探性日志」的行里找关键字。
/// 模组经常在 INFO/WARN 级别顺手打印一串 ClassNotFoundException / NullPointerException
/// （mixin 探测可选类、跳过坏语言文件），照着它定位只会把玩家带到沟里。
fn find_line_clean<'a>(text: &'a str, needle: &str) -> Option<(usize, &'a str)> {
    text.lines()
        .enumerate()
        .find(|(_, l)| l.contains(needle) && !is_soft_line(l))
        .map(|(i, l)| (i + 1, l))
}

/// 这些级别只是「提一句」，不代表游戏因此退出
fn is_soft_line(line: &str) -> bool {
    ["/WARN]", "/INFO]", "/DEBUG]", "/TRACE]"]
        .iter()
        .any(|lv| line.contains(lv))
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
        let hit = analyze_text(text, 0).unwrap();
        assert!(hit.title.contains("内存不足"), "{}", hit.title);
        assert!(hit.detail.contains("第 1 行"));
    }

    #[test]
    fn missing_dependency_extracts_mod_id() {
        let text = "Missing or unsupported mandatory dependencies: Mod ID: 'cloth-config', Requested by: 'sodium-extra', Expected range: '[11,)', Actual version: '[MISSING]'";
        let hit = analyze_text(text, 0).unwrap();
        assert!(hit.title.contains("cloth-config"), "{}", hit.title);
        assert!(hit.hint.contains("sodium-extra"), "{}", hit.hint);
    }

    #[test]
    fn plain_log_without_error_returns_none() {
        assert!(analyze_text("[12:00:00] [main/INFO]: Loading Minecraft\n[12:00:01] [main/INFO]: Done", 0).is_none());
    }

    #[test]
    fn falls_back_to_caused_by() {
        let text = "java.lang.RuntimeException: boom\nCaused by: java.lang.IllegalStateException: detail";
        let hit = analyze_text(text, 0).unwrap();
        assert!(hit.detail.contains("Caused by"), "{}", hit.detail);
    }

    #[test]
    fn early_benign_exception_is_not_reported_as_cause() {
        // 真实场景：日志开头是 log4j 找不到 log_configs 的 FileNotFoundException，游戏随后正常跑了几十行
        let mut text = String::from(
            "ERROR StatusLogger Cannot locate file /D:/x/assets/log_configs/\n\
             java.io.FileNotFoundException: D:\\x\\assets\\log_configs (拒绝访问。)\n\
             \tat java.base/java.io.FileInputStream.open0(Native Method)\n",
        );
        for i in 0..40 {
            text.push_str(&format!("[Render thread/INFO] {i}: loading mod stuff\n"));
        }
        assert!(analyze_text(&text, 0).is_none());
    }

    #[test]
    fn tail_exception_is_reported() {
        let mut text = String::new();
        for i in 0..40 {
            text.push_str(&format!("[main/INFO] {i}: init\n"));
        }
        text.push_str("java.lang.IllegalStateException: mod blew up\n\tat a.b.C.d(C.java:1)\n");
        let hit = analyze_text(&text, 0).unwrap();
        assert!(hit.detail.contains("IllegalStateException"), "{}", hit.detail);
    }

    #[test]
    fn warn_level_probe_exceptions_are_ignored() {
        // 真实场景：mixin 探测可选类、跳过坏语言文件，都会在 WARN 行里塞异常，别当成崩溃原因
        let text = "[17:25:12] [main/WARN]: Error loading class: shadows/placebo/patreon/TrailsManager \
                    (java.lang.ClassNotFoundException: shadows.placebo.patreon.TrailsManager)\n\
                    [17:25:44] [Render thread/WARN]: Skipped language file: x:lang/en_us.json \
                    (java.lang.NullPointerException: null)\n";
        assert!(analyze_text(text, 0).is_none());
    }

    #[test]
    fn jni_warning_only_counts_as_jvm_abort() {
        let text = "[LWJGL] [ThreadLocalUtil] Unsupported JNI version detected, this may result in a crash. \
                    Please inform LWJGL developers.\n\
                    [17:30:01] [Render thread/INFO]: Backend library: LWJGL version 3.3.1\n";
        // 被强杀 / 正常退出时这条 JNI 提示只是噪音
        assert!(analyze_text(text, -1).is_none());
        // JVM 异常终止（0xCFFFFFFF）时才是根因
        assert!(analyze_text(text, -805306369).is_some());
    }

    #[test]
    fn read_text_rejects_linked_logs_and_caps_large_files() {
        let dir = crate::util::temp_test_dir("crash-read");
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        let external = dir.join("external.txt");
        std::fs::write(&external, "java.lang.OutOfMemoryError: Java heap space\n").unwrap();
        let linked = dir.join("logs/latest.log");
        std::fs::hard_link(&external, &linked).unwrap();
        assert!(read_text(&linked).is_none());

        std::fs::remove_file(&linked).unwrap();
        let mut big = vec![b'a'; (MAX_CRASH_TEXT_BYTES as usize) + 64];
        big.extend_from_slice(b"\njava.lang.OutOfMemoryError: Java heap space\n");
        std::fs::write(&linked, &big).unwrap();
        let text = read_text(&linked).unwrap();
        assert!(text.len() <= MAX_CRASH_TEXT_BYTES as usize, "{}", text.len());
        assert!(text.contains("OutOfMemoryError"), "tail should be kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_exception_names_the_mod_from_frames() {
        let mut text = String::new();
        for i in 0..40 {
            text.push_str(&format!("[main/INFO] {i}: init\n"));
        }
        text.push_str("java.lang.NullPointerException: in is null\n");
        text.push_str("\tat java.base/java.util.zip.ZipInputStream.<init>(ZipInputStream.java:132)\n");
        text.push_str("\tat TRANSFORMER/iceandfire@2.1.13-1.20.1/com.github.alexthe666.T(C.java:36)\n");
        let hit = analyze_text(&text, 0).unwrap();
        assert!(hit.title.contains("iceandfire"), "{}", hit.title);
        assert!(hit.hint.contains("iceandfire"), "{}", hit.hint);
    }
}
