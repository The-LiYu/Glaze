//! 错误报告：给错误弹窗提供诊断信息，并按 PCL 的思路导出 zip。
//!
//! 导出内容：诊断信息、本次会话日志、crash.log、游戏日志 / 崩溃报告。
//! 所有文本写进 zip 前都过一遍 `logging::scrub`，用户名与令牌不会带出去。

use std::io::Write;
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
    zw.write_all(logging::scrub(text).as_bytes())
        .map_err(|e| format!("写入 {name} 失败：{e}"))
}

/// 读文件、打码、写进 zip；文件不存在就跳过，同一路径只收一次。
fn add_file(
    zw: &mut ZipWriter<std::fs::File>,
    opt: SimpleFileOptions,
    name: &str,
    path: &Path,
    added: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if added.iter().any(|p| p == path) || !path.is_file() {
        return Ok(());
    }
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(());
    };
    if bytes.is_empty() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = if text.len() > MAX_ENTRY_BYTES {
        let head: String = text.chars().take(MAX_ENTRY_BYTES / 8).collect();
        let tail: String = text
            .chars()
            .rev()
            .take(MAX_ENTRY_BYTES / 8)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("{head}\n\n…（中间约 {} MiB 已省略）…\n\n{tail}", (text.len() - MAX_ENTRY_BYTES / 4) / 1024 / 1024)
    } else {
        text.into_owned()
    };
    add_text(zw, opt, name, &text)?;
    added.push(path.to_path_buf());
    Ok(())
}

/// 物理内存：可用 / 总量。
#[cfg(windows)]
fn memory_text() -> String {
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
fn memory_text() -> String {
    "未知".into()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let dir = std::env::current_dir().unwrap().join("Temp").join("glaze-error-report-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("game").join("logs")).unwrap();
        std::fs::create_dir_all(dir.join("game").join("crash-reports")).unwrap();
        std::fs::write(
            dir.join("game").join("logs").join("latest.log"),
            "C:\\Users\\alice\\minecraft\\log access_token=abc123\n",
        )
        .unwrap();
        std::fs::write(dir.join("game").join("crash-reports").join("crash-1.txt"), "boom")
            .unwrap();
        remember(ErrorContext {
            title: "出错了".into(),
            brief: "access_token=abc123".into(),
            game_dir: Some(dir.join("game")),
            ..Default::default()
        });
        let zip_path = dir.join("report.zip");
        export_zip(&zip_path).unwrap();

        let f = std::fs::File::open(&zip_path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        let mut info = String::new();
        use std::io::Read;
        z.by_name("诊断信息.txt").unwrap().read_to_string(&mut info).unwrap();
        assert!(info.contains("初步报错：access_token=***"), "{info}");
        assert!(!info.contains("abc123"), "{info}");

        let mut game = String::new();
        z.by_name("游戏日志.txt").unwrap().read_to_string(&mut game).unwrap();
        assert!(!game.contains("alice"), "{game}");
        assert!(!game.contains("abc123"), "{game}");
        assert!(z.by_name("游戏崩溃报告.txt").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
