//! 下载管理共用任务状态。每个任务位只持有当前任务，不持久化历史。
use crate::prelude::*;
use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(crate) enum DownloadSlot {
    Install,
    Resource,
}

impl DownloadSlot {
    fn slot(self) -> &'static Mutex<Option<net::Progress>> {
        match self {
            Self::Install => install_slot(),
            Self::Resource => res_slot(),
        }
    }

    fn task(self, ui: &AppWindow) -> DownloadTask {
        match self {
            Self::Install => ui.get_install_task(),
            Self::Resource => ui.get_resource_task(),
        }
    }

    fn set(self, ui: &AppWindow, task: DownloadTask) {
        match self {
            Self::Install => ui.set_install_task(task),
            Self::Resource => ui.set_resource_task(task),
        }
    }

    // 先注册取消句柄，再启动工作线程，准备阶段也能响应取消。
    pub(crate) fn start(
        self,
        ui: &AppWindow,
        name: &str,
        kind: &str,
        stage: &str,
    ) -> (net::Progress, report::Emitter) {
        let prog = net::Progress::new(stage);
        *self.slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(prog.clone());
        self.set(
            ui,
            DownloadTask {
                name: name.into(),
                kind: kind.into(),
                stage: stage.into(),
                indeterminate: true,
                ..Default::default()
            },
        );
        let weak = ui.as_weak();
        let cancel = prog.cancel.clone();
        let stages = Mutex::new(Stages::new(stage));
        let emitter = report::Emitter::new(move |event, v| {
            if event != "install-progress" {
                return;
            }
            let mut stages = stages.lock().unwrap_or_else(|e| e.into_inner());
            let recent = stages.update(v["label"].as_str().unwrap_or_default());
            let weak = weak.clone();
            let cancel = cancel.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                // 旧任务的最后一次上报可能比下一次 start 更晚到达。
                let current = self.slot().lock().unwrap_or_else(|e| e.into_inner());
                if !current
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(&p.cancel, &cancel) && !p.cancelled())
                {
                    return;
                }
                drop(current);
                let mut task = self.task(&ui);
                apply_snapshot(&mut task, &v);
                task.recent = recent.into();
                self.set(&ui, task);
            });
        });
        (prog, emitter)
    }

    pub(crate) fn finish(self, ui: &AppWindow) {
        // 收尾清槽位，否则下次点取消会命中上一轮的残影
        *self.slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.set(ui, DownloadTask::default());
    }

    /// 仅在当前槽位仍属于 `expected_cancel` 对应任务时清空槽位与 UI 任务卡，
    /// 防止旧工作线程迟到收尾时误清下一次安装/修复任务。
    pub(crate) fn finish_if_owner(
        self,
        ui: &AppWindow,
        expected_cancel: &Arc<AtomicBool>,
    ) -> bool {
        if !clear_slot_if_owner(self.slot(), expected_cancel) {
            return false;
        }
        self.set(ui, DownloadTask::default());
        true
    }

    pub(crate) fn cancel(self, ui: &AppWindow) {
        let slot = self.slot().lock().unwrap_or_else(|e| e.into_inner());
        let Some(prog) = slot.as_ref() else { return };
        prog.cancel.store(true, Ordering::Relaxed);
        prog.set_label("正在取消…");
        drop(slot);
        let mut task = self.task(ui);
        task.cancelling = true;
        task.stage = "正在取消…".into();
        task.speed = SharedString::default();
        self.set(ui, task);
        let text = match self {
            Self::Install => {
                push_log(ui, "[Glaze] 已请求取消安装");
                "正在取消安装…"
            }
            Self::Resource => "正在取消下载…",
        };
        ui.set_toast_text(text.into());
        ui.set_show_toast(true);
    }
}

fn clear_slot_if_owner(
    slot: &Mutex<Option<net::Progress>>,
    expected_cancel: &Arc<AtomicBool>,
) -> bool {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let is_owner = guard
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, expected_cancel));
    if !is_owner {
        return false;
    }
    *guard = None;
    true
}

pub(crate) fn bind(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.on_cancel_install(move || {
        if let Some(ui) = weak.upgrade() {
            DownloadSlot::Install.cancel(&ui);
        }
    });
    ui.on_open_install_log(move || match crate::install_log::current_path().filter(|p| p.is_file()) {
        Some(path) => open_path(&path, true),
        None => open_path(&paths::logs_dir(), false),
    });
    // 打断当前这一份文件的下载（.part 留着，下次能续传）
    let weak = ui.as_weak();
    ui.on_res_dl_cancel(move || {
        if let Some(ui) = weak.upgrade() {
            if !ui.get_queue_active() {
                DownloadSlot::Resource.cancel(&ui);
            }
        }
    });
}

// 只展示上报中实际出现的阶段。安装器耗时、解压文件计数不算新阶段。
struct Stages {
    current: String,
    recent: VecDeque<String>,
}

impl Stages {
    fn new(stage: &str) -> Self {
        Self {
            current: stage.to_owned(),
            recent: VecDeque::new(),
        }
    }

    fn update(&mut self, label: &str) -> String {
        let stage = label.split('（').next().unwrap_or(label);
        let stage = stage
            .strip_prefix("解压")
            .and_then(|_| stage.split_once(' '))
            .map_or(stage, |(s, _)| s);
        if !stage.is_empty() && stage != self.current {
            if self.recent.len() == 3 {
                self.recent.pop_front();
            }
            self.recent
                .push_back(std::mem::replace(&mut self.current, stage.to_owned()));
        }
        self.recent
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("   ·   ")
    }
}

fn apply_snapshot(task: &mut DownloadTask, v: &Value) {
    let (label, _, pct) = progress_of(v);
    if !label.is_empty() {
        task.stage = label.into();
    }
    task.warning = task.stage.contains("疑似无响应");
    task.indeterminate = pct.is_none();
    task.progress = (pct.unwrap_or_default() / 100.0).clamp(0.0, 1.0) as f32;
    let count = |key: &str| v[key].as_u64().unwrap_or_default();
    let speed = count("speed");
    task.speed = if (1..1024).contains(&speed) {
        format!("{speed} B/s")
    } else {
        speed_text(speed)
    }
    .into();
    let files = count("files_total");
    task.remaining = if files > 0 {
        format!(
            "{} / {} 个",
            files.saturating_sub(count("files_done")),
            files
        )
        .into()
    } else {
        SharedString::default()
    };
    let total = count("bytes_total");
    let done = count("bytes_done");
    task.volume = if total > 0 {
        format!("{} / {}", human_size(done), human_size(total)).into()
    } else if done > 0 {
        format!("{} / —", human_size(done)).into()
    } else {
        SharedString::default()
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn batch_progress_and_unknown_stage_are_distinct() {
        let mut task = DownloadTask::default();
        apply_snapshot(
            &mut task,
            &json!({
                "label":"下载游戏文件", "files_done":2, "files_total":5,
                "bytes_done":1024, "bytes_total":4096, "speed":512
            }),
        );
        assert_eq!(task.progress, 0.25);
        assert_eq!(task.stage, "下载游戏文件");
        assert_eq!(task.remaining, "3 / 5 个");
        assert_eq!(task.volume, "1 KB / 4 KB");
        assert_eq!(task.speed, "512 B/s");
        apply_snapshot(&mut task, &json!({"label":"准备 Java"}));
        assert!(task.indeterminate);
        assert!(task.remaining.is_empty() && task.volume.is_empty() && task.speed.is_empty());
        apply_snapshot(
            &mut task,
            &json!({"percent":35, "files_total":1, "files_done":2}),
        );
        assert_eq!(task.progress, 0.35);
        assert!(!task.indeterminate);
        assert_eq!(task.remaining, "0 / 1 个");
    }

    #[test]
    fn snapshot_marks_suspected_hang_warning() {
        let mut task = DownloadTask::default();
        apply_snapshot(
            &mut task,
            &json!({
                "label":"Forge 安装器：Downloading libraries（疑似无响应 · 已用 05:00 · 最后进展 05:00 前）"
            }),
        );
        assert!(task.warning);
        assert!(task.indeterminate);
        assert!(task.stage.contains("疑似无响应"));
        apply_snapshot(
            &mut task,
            &json!({
                "label":"Forge 安装器：Downloading libraries（正在处理 · 已用 01:00 · 最后进展 00:05 前）"
            }),
        );
        assert!(!task.warning);
        apply_snapshot(&mut task, &json!({"percent": 25, "label":"下载游戏文件"}));
        assert!(!task.warning);
        assert_eq!(task.progress, 0.25);
    }

    #[test]
    fn recent_stages_exclude_timer_and_counter_updates() {
        let mut stages = Stages::new("准备");
        stages.update("下载游戏文件");
        stages.update("安装器（已用 00:01）");
        stages.update("安装器（已用 00:02）");
        stages.update("解压游戏本体 1/3");
        stages.update("解压游戏本体 3/3");
        assert_eq!(
            stages.update("生成目录"),
            "下载游戏文件   ·   安装器   ·   解压游戏本体"
        );
    }

    #[test]
    fn clear_slot_if_owner_only_clears_matching_progress() {
        let slot: Mutex<Option<net::Progress>> = Mutex::new(None);
        let prog_a = net::Progress::new("任务 A");
        let prog_b = net::Progress::new("任务 B");

        assert!(!clear_slot_if_owner(&slot, &prog_a.cancel));

        *slot.lock().unwrap() = Some(prog_b.clone());
        assert!(
            !clear_slot_if_owner(&slot, &prog_a.cancel),
            "旧任务句柄不得清掉新任务槽位"
        );
        assert!(slot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(&p.cancel, &prog_b.cancel)));

        assert!(
            clear_slot_if_owner(&slot, &prog_b.cancel),
            "当前所有者句柄应成功清空槽位"
        );
        assert!(slot.lock().unwrap().is_none());
    }
}
