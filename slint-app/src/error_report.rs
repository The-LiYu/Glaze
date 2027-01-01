//! 错误报告：给错误弹窗提供诊断信息，并按 PCL 的思路导出 zip。
//!
//! 导出内容：诊断信息、本次会话日志、crash.log、游戏日志 / 崩溃报告。
//! 所有文本写进 zip 前都过一遍 `logging::scrub`，用户名与令牌不会带出去。

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::{crash, logging, paths, settings};

/// 单个导出文件的上限，超出只保留头尾，避免把调试日志整个塞进去。
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;

/// 一次错误弹窗的上下文，导出时用。
#[derive(Clone, Debug, Default)]
pub(crate) struct ErrorContext {
    /// 弹窗标题，例如「游戏异常退出」/「出错了」
    pub title: String,
    /// 初步报错，一行到几行
    pub brief: String,
    /// 补充说明（崩溃建议、出处、退出码解释等）
    pub detail: String,
    /// 游戏目录；游戏崩溃时用来收 latest.log / crash-reports
    pub game_dir: Option<PathBuf>,
    /// 命中的日志文件（崩溃定位出处）
    pub crash_source: Option<PathBuf>,
    /// 游戏进程退出码
    pub exit_code: Option<i64>,
}

static LAST: OnceLock<Mutex<Option<ErrorContext>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<ErrorContext>> {
    LAST.get_or_init(|| Mutex::new(None))
}

/// 记住当前弹窗的错误，供「导出错误报告」使用。
pub(crate) fn remember(ctx: ErrorContext) {
    if let Ok(mut s) = slot().lock() {
        *s = Some(ctx);
    }
}

pub(crate) fn last() -> Option<ErrorContext> {
    slot().lock().ok()?.clone()
}

/// 诊断信息正文：系统、内存、目录、Java、下载配置、会话日志。
pub(crate) fn diagnostics_text() -> String {
    let cfg = settings::Settings::load();
    let mut lines = vec![
        format!("启动器：Glaze {}", env!("CARGO_PKG_VERSION")),
        format!(
            "系统：{} / {}，内存可用 {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            memory_text()
        ),
        format!("根目录：{}", paths::root().display()),
        format!("游戏目录：{}", paths::game_dir().display()),
        format!("日志目录：{}", paths::logs_dir().display()),
        format!(
            "Java：{}",
            if cfg.java_path.trim().is_empty() {
                "自动选择".to_string()
            } else {
                cfg.java_path.trim().to_string()
            }
        ),
        format!("账号：{} 个", cfg.accounts.len()),
        format!(
            "下载：引擎={} 线程={} 源={}",
            if cfg.download_engine.is_empty() { "v2" } else { cfg.download_engine.as_str() },
            cfg.download_threads,
            if cfg.mirror.is_empty() { "official" } else { cfg.mirror.as_str() }
        ),
    ];
    if let Some(p) = logging::current_path() {
        lines.push(format!("会话日志：{}", p.display()));
    }
    lines.join("\n")
}

/// 报告正文：错误信息 + 诊断信息，写进 zip 的「诊断信息.txt」。
pub(crate) fn report_text(ctx: &ErrorContext) -> String {
    let mut s = String::new();
    s.push_str("===== Glaze 错误报告 =====\n");
    s.push_str(&format!("时间：{}\n", logging::now_text()));
    s.push_str(&format!("标题：{}\n", ctx.title));
    s.push_str(&format!("初步报错：{}\n", ctx.brief));
    if !ctx.detail.trim().is_empty() {
        s.push_str(&format!("补充说明：{}\n", ctx.detail.trim()));
    }
    if let Some(code) = ctx.exit_code {
        let why = crash::decode_exit(code);
        if why.is_empty() {
            s.push_str(&format!("退出码：{code}\n"));
        } else {
            s.push_str(&format!("退出码：{code}（{why}）\n"));
        }
    }
    if let Some(src) = &ctx.crash_source {
        s.push_str(&format!("崩溃出处：{}\n", src.display()));
    }
    s.push_str("\n---- 诊断信息 ----\n");
    s.push_str(&diagnostics_text());
    s.push('\n');
    s
}

/// 导出 zip。`dest` 由保存对话框给出，调用前已经确认覆盖。
pub(crate) fn export_zip(dest: &Path) -> Result<(), String> {
    let ctx = last().ok_or_else(|| "没有待导出的错误".to_string())?;
    let file = std::fs::File::create(dest).map_err(|e| format!("创建文件失败：{e}"))?;
    let mut zw = ZipWriter::new(file);
    let opt = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut added: Vec<PathBuf> = Vec::new();

    add_text(&mut zw, opt, "诊断信息.txt", &report_text(&ctx))?;

    if let Some(p) = logging::current_path() {
        add_file(&mut zw, opt, "启动器日志.txt", &p, &mut added)?;
    }
    add_file(&mut zw, opt, "crash.log", &paths::logs_dir().join("crash.log"), &mut added)?;

    if let Some(dir) = &ctx.game_dir {
        add_file(&mut zw, opt, "游戏日志.txt", &dir.join("logs").join("latest.log"), &mut added)?;
        add_file(
            &mut zw,
            opt,
            "游戏输出.txt",
            &dir.join("logs").join("launcher-output.log"),
            &mut added,
        )?;
        if let Some(p) = crash::newest_crash_report_path(dir) {
            add_file(&mut zw, opt, "游戏崩溃报告.txt", &p, &mut added)?;
        }
    }
    if let Some(p) = &ctx.crash_source {
        add_file(&mut zw, opt, "错误出处日志.txt", p, &mut added)?;
    }

    zw.finish().map_err(|e| format!("写入 zip 失败：{e}"))?;
    Ok(())
}

fn add_text(
    zw: &mut ZipWriter<std::fs::File>,
    opt: SimpleFileOptions,
    name: &str,
    text: &str,
) -> Result<(), String> {
    zw.start_file(name, opt).map_err(|e| format!("写入 {name} 失败：{e}"))?;
    let clean = logging::scrub(text);
    // 非 UTF-8 替换字符和掩码可能增加字节数，最终条目也要遵守上限。
    if clean.len() > MAX_ENTRY_BYTES {
        let marker = "\n…（后续内容已省略）…\n";
        let mut end = MAX_ENTRY_BYTES - marker.len();
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        zw.write_all(&clean.as_bytes()[..end]).and_then(|_| zw.write_all(marker.as_bytes()))
    } else {
        zw.write_all(clean.as_bytes())
    }.map_err(|e| format!("写入 {name} 失败：{e}"))
}

/// 不读取超限文件的中间部分。丢弃切口所在行，避免尾部出现失去字段名的凭据片段。
fn read_log(reader: &mut (impl Read + Seek), budget: usize) -> std::io::Result<String> {
    let len = reader.seek(SeekFrom::End(0))?;
    reader.rewind()?;
    if len <= budget as u64 {
        let mut bytes = vec![0; len as usize];
        reader.read_exact(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    let window = budget / 8;
    let mut head = vec![0; window];
    reader.read_exact(&mut head)?;
    reader.seek(SeekFrom::Start(len - window as u64))?;
    let mut tail = vec![0; window];
    reader.read_exact(&mut tail)?;
    let head_end = head.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
    let tail_start = tail.iter().position(|&c| c == b'\n').map_or(window, |i| i + 1);
    let omitted = len - (head_end + window - tail_start) as u64;
    Ok(format!("{}\n…（中间 {omitted} 字节已省略）…\n\n{}",
        String::from_utf8_lossy(&head[..head_end]),
        String::from_utf8_lossy(&tail[tail_start..])))
}

/// 读文件、打码、写进 zip；文件不存在、不是普通单链接文件就跳过，同一路径只收一次。
fn add_file(
    zw: &mut ZipWriter<std::fs::File>,
    opt: SimpleFileOptions,
    name: &str,
    path: &Path,
    added: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if added.iter().any(|p| p == path) {
        return Ok(());
    }
    // 游戏目录不可信：拒绝符号链接、联接点与硬链接，避免把其指向的文件带进报告。
    let Ok((mut file, _id, links)) =
        crate::mc::install::resource_target::open_regular_file(path, "报告日志", false)
    else {
        return Ok(());
    };
    if links != 1 {
        return Ok(());
    }
    let Ok(text) = read_log(&mut file, MAX_ENTRY_BYTES) else {
        return Ok(());
    };
    if text.is_empty() {
        return Ok(());
    }
    add_text(zw, opt, name, &text)?;
    added.push(path.to_path_buf());
    Ok(())
}

/// 物理内存：可用 / 总量。
#[cfg(windows)]
pub(crate) fn memory_text() -> String {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 {
        format!(
            "{:.1} / {:.1} GB",
            m.ullAvailPhys as f64 / 1024.0 / 1024.0 / 1024.0,
            m.ullTotalPhys as f64 / 1024.0 / 1024.0 / 1024.0
        )
    } else {
        "未知".into()
    }
}

#[cfg(not(windows))]
pub(crate) fn memory_text() -> String {
    "未知".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Counted {
        inner: Cursor<Vec<u8>>,
        bytes: usize,
    }

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes += n;
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn log_budget_skips_middle_and_partial_utf8_lines() {
        let mut data = "开头\n".as_bytes().to_vec();
        data.resize(63, b'a');
        data.extend_from_slice("界".as_bytes());
        data.resize(4095, b'b');
        data.extend_from_slice("界".as_bytes());
        data.resize(4150, b'c');
        data.extend_from_slice("\n尾部\n".as_bytes());
        data.resize(4160, b'!');
        let mut reader = Counted { inner: Cursor::new(data), bytes: 0 };
        let text = read_log(&mut reader, 512).unwrap();
        assert_eq!(reader.bytes, 128);
        assert!(text.starts_with("开头\n") && text.ends_with("尾部\n!!"), "{text}");
        assert!(text.contains("已省略") && !text.contains('\u{fffd}'));
    }

    #[test]
    fn log_budget_handles_empty_exact_and_oversized_single_line() {
        for n in [0, 127, 128, 129, 32768] {
            let mut reader = Counted { inner: Cursor::new(vec![b'x'; n]), bytes: 0 };
            let text = read_log(&mut reader, 128).unwrap();
            if n <= 128 {
                assert_eq!(reader.bytes, n);
                assert_eq!(text, "x".repeat(n));
            } else {
                assert_eq!(reader.bytes, 32);
                assert!(text.contains("已省略") && !text.contains('x'));
            }
        }
    }

    #[test]
    fn report_contains_error_and_diagnostics() {
        let ctx = ErrorContext {
            title: "游戏异常退出".into(),
            brief: "内存不足（OutOfMemoryError）".into(),
            detail: "建议把内存调大".into(),
            exit_code: Some(1),
            ..Default::default()
        };
        let text = report_text(&ctx);
        assert!(text.contains("内存不足"), "{text}");
        assert!(text.contains("建议把内存调大"), "{text}");
        assert!(text.contains("---- 诊断信息 ----"), "{text}");
        assert!(text.contains("启动器：Glaze"), "{text}");
    }

    #[test]
    fn export_zip_scrubs_secrets() {
        let dir = crate::util::temp_test_dir("error-report");
        std::fs::create_dir_all(dir.join("game").join("logs")).unwrap();
        std::fs::create_dir_all(dir.join("game").join("crash-reports")).unwrap();
        std::fs::write(
            dir.join("game").join("logs").join("latest.log"),
            "C:\\Users\\alice\\minecraft\\log access_token=abc123\n",
        )
        .unwrap();
        std::fs::write(dir.join("game").join("crash-reports").join("crash-1.txt"), "boom --session token:mock-old:uuid")
            .unwrap();
        let output = dir.join("game/logs/launcher-output.log");
        let mut file = std::fs::File::create(&output).unwrap();
        let size = MAX_ENTRY_BYTES as u64 + 1024;
        let window = MAX_ENTRY_BYTES as u64 / 8;
        file.write_all(b"start --accessToken mock-game\n").unwrap();
        file.seek(SeekFrom::Start(window - 23)).unwrap();
        file.write_all(b"access_token=mock-head-fragment").unwrap();
        file.seek(SeekFrom::Start(size - window - 13)).unwrap();
        file.write_all(b"access_token=mock-tail-fragment\n").unwrap();
        let end = b"\nend Authorization: Bearer mock-header\n";
        file.seek(SeekFrom::Start(size - end.len() as u64)).unwrap();
        file.write_all(end).unwrap();
        drop(file);
        remember(ErrorContext {
            title: "出错了".into(),
            brief: "access_token=abc123".into(),
            detail: r#"{"refreshToken":"mock-refresh","accessToken":"mock-access"}"#.into(),
            game_dir: Some(dir.join("game")),
            ..Default::default()
        });
        let zip_path = dir.join("report.zip");
        export_zip(&zip_path).unwrap();

        let f = std::fs::File::open(&zip_path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        let mut info = String::new();
        z.by_name("诊断信息.txt").unwrap().read_to_string(&mut info).unwrap();
        assert!(info.contains("初步报错：access_token=***"), "{info}");
        assert!(!info.contains("abc123"), "{info}");

        let mut game = String::new();
        z.by_name("游戏日志.txt").unwrap().read_to_string(&mut game).unwrap();
        assert!(!game.contains("alice"), "{game}");
        assert!(!game.contains("abc123"), "{game}");
        assert!(z.by_name("游戏崩溃报告.txt").is_ok());
        let mut saw_output = false;
        for i in 0..z.len() {
            let mut entry = z.by_index(i).unwrap();
            assert!(entry.size() <= MAX_ENTRY_BYTES as u64);
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            assert!(!text.contains("mock-") && !text.contains("abc123"), "{}", entry.name());
            if entry.name() == "游戏输出.txt" {
                saw_output = true;
                assert!(text.contains("start --accessToken ***"));
                assert!(text.contains("已省略") && text.contains("end Authorization: Bearer ***"));
            }
        }
        assert!(saw_output);
        drop(z);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_zip_skips_linked_logs() {
        let dir = crate::util::temp_test_dir("error-report-links");
        let external = dir.join("external-secret.txt");
        std::fs::write(&external, b"linked-outside-content").unwrap();
        let linked = dir.join("latest.log");
        std::fs::hard_link(&external, &linked).unwrap();
        let zip_path = dir.join("report.zip");
        let zw_file = std::fs::File::create(&zip_path).unwrap();
        let mut zw = ZipWriter::new(zw_file);
        let mut added = Vec::new();
        add_file(
            &mut zw,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            "游戏日志.txt",
            &linked,
            &mut added,
        )
        .unwrap();
        zw.finish().unwrap();
        let f = std::fs::File::open(&zip_path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        assert!(z.by_name("游戏日志.txt").is_err(), "硬链接日志不应被读取");
        assert!(added.is_empty());
        drop(z);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
