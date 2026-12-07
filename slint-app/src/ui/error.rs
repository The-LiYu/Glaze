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
                u.set_toast_text(SharedString::from(format!("导出错误报告失败：{e}")));
                u.set_show_toast(true);
            }
        }
    });
}

/// 打开错误弹窗并记住上下文。
pub(crate) fn show_error(ui: &AppWindow, ctx: error_report::ErrorContext) {
    log_error!("{}：{}", ctx.title, ctx.brief);
    ui.set_error_title(SharedString::from(ctx.title.as_str()));
    ui.set_error_brief(SharedString::from(ctx.brief.as_str()));
    ui.set_error_detail(SharedString::from(ctx.detail.as_str()));
    ui.set_error_diag(SharedString::from(error_report::diagnostics_text()));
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
