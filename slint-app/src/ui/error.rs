//! 错误弹窗：初步报错 + 诊断信息，右下角「查看错误日志」「导出错误报告」。
//!
//! 显示走 Slint 的 `show-error` 浮层；导出内容见 `crate::error_report`。
//! 弹窗打开时把上下文记到全局，导出按钮只认最近一次错误。

use crate::logging;
use crate::prelude::*;

pub fn bind(ui: &AppWindow) {
    ui.on_error_view_logs(|| open_path(&paths::logs_dir(), false));

    let u = ui.as_weak();
    ui.on_error_export(move || {
        let Some(u) = u.upgrade() else { return };
        let name = format!("错误报告-{}.zip", logging::file_stamp());
        let picked = rfd::FileDialog::new()
            .set_title("保存错误报告")
            .set_file_name(&name)
            .add_filter("zip", &["zip"])
            .save_file();
        let Some(path) = picked else { return };
        match error_report::export_zip(&path) {
            Ok(()) => {
                log_info!("错误报告已导出：{}", path.display());
                u.set_toast_text(SharedString::from(format!("错误报告已导出：{}", path.display())));
                u.set_show_toast(true);
                open_path(&path, true);
            }
            Err(e) => {
                log_error!("导出错误报告失败：{e}");
                u.set_toast_text(SharedString::from(logging::scrub(&format!("导出错误报告失败：{e}"))));
                u.set_show_toast(true);
            }
        }
    });
}

const MAX_ERROR_FIELD_CHARS: usize = 2000;

fn sanitize_error_field(text: &str) -> String {
    let scrubbed = logging::scrub(text);
    if scrubbed.chars().count() <= MAX_ERROR_FIELD_CHARS {
        return scrubbed;
    }
    let mut cut: String = scrubbed.chars().take(MAX_ERROR_FIELD_CHARS).collect();
    cut.push('…');
    cut
}

fn format_error_display(
    title: &str,
    brief: &str,
    detail: &str,
    diag: &str,
) -> (String, String, String, String) {
    (
        sanitize_error_field(title),
        sanitize_error_field(brief),
        sanitize_error_field(detail),
        sanitize_error_field(diag),
    )
}

/// 打开错误弹窗并记住上下文。
pub(crate) fn show_error(ui: &AppWindow, ctx: error_report::ErrorContext) {
    log_error!("{}：{}", ctx.title, ctx.brief);
    let (title, brief, detail, diag) = format_error_display(
        &ctx.title,
        &ctx.brief,
        &ctx.detail,
        &error_report::diagnostics_text(),
    );
    ui.set_error_title(SharedString::from(title));
    ui.set_error_brief(SharedString::from(brief));
    ui.set_error_detail(SharedString::from(detail));
    ui.set_error_diag(SharedString::from(diag));
    ui.set_show_error(true);
    error_report::remember(ctx);
}

/// 只有一句报错的快捷入口，诊断信息自动补上。
pub(crate) fn show_error_brief(ui: &AppWindow, brief: impl Into<String>) {
    show_error(
        ui,
        error_report::ErrorContext {
            title: "出错了".into(),
            brief: brief.into(),
            ..Default::default()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_scrubs_secrets_and_paths_and_bounds_length() {
        let (title, brief, detail, diag) = format_error_display(
            "游戏异常退出",
            "请求失败 access_token=mock-token-1",
            r"建议：检查日志\n出处：C:\Users\mockuser\.minecraft\logs\latest.log Authorization: Bearer mock-jwt",
            r"根目录：C:\Users\mockuser\Glaze",
        );
        assert_eq!(title, "游戏异常退出");
        assert!(!brief.contains("mock-token-1"), "{brief}");
        assert!(brief.contains("access_token=***"), "{brief}");
        assert!(!detail.contains("mockuser"), "{detail}");
        assert!(!detail.contains("mock-jwt"), "{detail}");
        assert!(detail.contains("建议：检查日志"), "{detail}");
        assert!(!diag.contains("mockuser"), "{diag}");
        assert!(diag.contains(r"C:\Users\***\Glaze"), "{diag}");

        let long = "a".repeat(MAX_ERROR_FIELD_CHARS + 50);
        let cut = sanitize_error_field(&long);
        assert_eq!(cut.chars().count(), MAX_ERROR_FIELD_CHARS + 1);
        assert!(cut.ends_with('…'));
    }
}
