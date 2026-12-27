//! 在资源下载任务中检查前置，确认前不写入实例。
use crate::mc::dependencies::{self, ModFile, Plan};
use crate::prelude::*;

pub(super) enum Source {
    Row {
        file: Box<ModFile>,
        previous: Vec<ModFile>,
    },
    Quick {
        project: String,
        cf: bool,
    },
}

struct Target {
    version: String,
    mc: String,
    loader: String,
    isolation: bool,
    dir: PathBuf,
}

impl Target {
    fn current(&self, u: &AppWindow) -> bool {
        self.version == u.get_sel_name().as_str()
            && self.isolation == settings::Settings::load().version_isolation
            && self.dir == modrinth::dest_dir(0, &self.version, self.isolation)
    }

    async fn confirm(
        &self,
        weak: &slint::Weak<AppWindow>,
        plan: &Plan,
        root: &ModFile,
        issue: Option<String>,
    ) -> Result<i32, String> {
        let blocked = issue.is_some();
        let target = if self.version.is_empty() || !self.isolation {
            "共享 mods 目录"
        } else {
            &self.version
        };
        let mut text = format!("安装位置  {target}\n主模组  {}", root.fname);
        if let Some(old) = &plan.old {
            text.push_str(&format!("\n将替换  {old}"));
        }
        let title = if let Some(error) = issue {
            text.push_str(&format!("\n\n{error}"));
            "无法自动补齐前置".to_owned()
        } else if plan.missing.is_empty() {
            "确认更换主模组".to_owned()
        } else {
            text.push_str("\n\n需要安装");
            for f in &plan.missing {
                text.push_str(&format!("\n  {}", f.fname));
            }
            format!("同时安装 {} 个必需前置？", plan.missing.len())
        };
        if !plan.reused.is_empty() {
            text.push_str(&format!(
                "\n\n已安装，保留原文件\n  {}",
                plan.reused.join("\n  ")
            ));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let w = weak.clone();
        let version = self.version.clone();
        let includes_deps = !plan.missing.is_empty() && !blocked;
        slint::invoke_from_event_loop(move || {
            let Some(u) = w.upgrade() else { return };
            if u.get_sel_name().as_str() != version {
                return;
            }
            u.set_mod_plan_title(title.into());
            u.set_mod_plan_text(text.into());
            u.set_mod_plan_blocked(blocked);
            u.set_mod_plan_includes_deps(includes_deps);
            let sender = RefCell::new(Some(tx));
            let win = u.as_weak();
            u.on_mod_plan_choice(move |choice| {
                if let Some(tx) = sender.take() {
                    if let Some(win) = win.upgrade() {
                        win.set_show_mod_plan(false);
                    }
                    let _ = tx.send(choice);
                }
            });
            u.set_show_mod_plan(true);
        })
        .map_err(|e| e.to_string())?;
        rx.await
            .map_err(|_| "目标实例已变化，已取消安装".to_owned())
    }

    async fn run(
        &self,
        source: Source,
        weak: &slint::Weak<AppWindow>,
        prog: &net::Progress,
        emitter: &report::Emitter,
    ) -> Result<String, String> {
        let _report = prog.keep_reporting(Some(emitter.clone()), "install-progress");
        let cfg = settings::Settings::load();
        let ua = modrinth_ua(&cfg);
        let mut plan = Plan::new(self.dir.clone())?;
        let (mut root, previous) = match source {
            Source::Row { file, previous } => (*file, previous),
            Source::Quick { project, cf } => {
                let files =
                    dependencies::versions(cf, &ua, &project, &self.mc, &self.loader).await?;
                let file = ModFile::preferred(&files).ok_or("没有适配当前实例的模组版本")?;
                (file, files)
            }
        };
        prog.ensure_not_cancelled()?;
        plan.check_main(&root, &previous)?;
        let cf = root.cf_id != 0;
        dependencies::ensure_url(&mut root).await?;
        let result = async {
            plan.resolve(&root, &self.mc, &self.loader, prog, async |id| {
                dependencies::versions(cf, &ua, id, &self.mc, &self.loader).await
            })
            .await?;
            for f in &mut plan.missing {
                prog.ensure_not_cancelled()?;
                dependencies::ensure_url(f).await?;
            }
            Ok::<_, String>(())
        }
        .await;
        prog.ensure_not_cancelled()?;
        let mut manual = false;
        if result.is_err() || !plan.missing.is_empty() || plan.old.is_some() {
            prog.set_label("等待确认安装");
            let blocked = result.is_err();
            match self.confirm(weak, &plan, &root, result.err()).await? {
                2 if !blocked => (),
                1 => {
                    manual = blocked || !plan.missing.is_empty();
                    plan.missing.clear();
                }
                _ => return Err("已取消安装".into()),
            }
        }
        if self.dir
            != modrinth::dest_dir(
                0,
                &self.version,
                settings::Settings::load().version_isolation,
            )
        {
            return Err("游戏目录已变化，请重新选择文件。".into());
        }
        plan.install(&root, prog, emitter, cfg.download_threads as usize)
            .await?;
        Ok(if manual {
            "已安装主模组，请手动检查前置".into()
        } else if plan.missing.is_empty() && plan.reused.is_empty() {
            format!("已安装 {}", root.fname)
        } else {
            format!(
                "已安装主模组，新增前置 {} 个，复用 {} 个",
                plan.missing.len(),
                plan.reused.len()
            )
        })
    }
}

pub(super) fn start(u: &AppWindow, state: &AppState, source: Source) {
    let candidate = u.get_resource_delivery_candidate();
    u.set_resource_delivery_candidate(Default::default());
    if u.get_res_dl_busy() {
        u.set_toast_text("已有资源下载正在进行".into());
        u.set_show_toast(true);
        return;
    }
    let version = res_version_of(state);
    let isolation = settings::Settings::load().version_isolation;
    let loader = state
        .sel
        .and_then(|i| state.versions.get(i))
        .map(|v| v.loader_kind.to_ascii_lowercase())
        .unwrap_or_default();
    let target = Target {
        dir: modrinth::dest_dir(0, &version, isolation),
        version,
        mc: res_mc_of(state, false),
        loader,
        isolation,
    };
    let (project, name, quick) = match &source {
        Source::Row { file, .. } => (file.project.clone(), file.fname.clone(), false),
        Source::Quick { project, .. } => (project.clone(), res_title_of(project), true),
    };
    let (prog, emitter) = DownloadSlot::Resource.start(u, &name, "模组安装", "检查已安装的前置");
    if !quick && candidate.project.as_str() == project && !project.is_empty() {
        u.invoke_deliver_resource_row(candidate);
    }
    u.set_toast_text("正在检查已安装的前置…".into());
    u.set_show_toast(true);
    let weak = u.as_weak();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(target.run(source, &weak, &prog, &emitter)));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            DownloadSlot::Resource.finish(&u);
            if result.is_ok() && target.current(&u) {
                if u.get_res_detail().as_str() == project {
                    refresh_installed(0, &target.version, target.isolation);
                    u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                }
                if quick {
                    set_res_state_of(&project, "已下载");
                    u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                }
            }
            let msg = match result {
                Ok(msg) => msg,
                Err(e) if e.contains("取消") => e,
                Err(e) => return show_error_brief(&u, e),
            };
            u.set_toast_text(msg.into());
            u.set_show_toast(true);
        });
    });
}
