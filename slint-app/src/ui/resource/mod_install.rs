//! 在资源下载任务中检查前置，确认前不写入实例。
use super::download::{Job, Session};
use crate::mc::dependencies::{self, ModFile, Plan};
use crate::prelude::*;
use std::cell::Cell;
use std::collections::HashSet;

thread_local! {
    static ACTIVE_PLAN_GEN: Cell<u64> = const { Cell::new(0) };
}

pub(super) enum Source {
    Row {
        file: Box<ModFile>,
        previous: Vec<ModFile>,
        session: Session,
        single: Box<Result<Job, String>>,
    },
    Quick {
        project: String,
        cf: bool,
    },
}

enum PlanAction {
    Choice(i32),
    Toggle(String),
}

enum RunOutcome {
    Single {
        job: Box<Job>,
        result: Result<Option<String>, String>,
    },
    Batch(Result<String, String>),
}

struct RunInput {
    root: ModFile,
    previous: Vec<ModFile>,
    single: Option<Result<Job, String>>,
}

struct DialogView {
    title: String,
    text: String,
    hint: String,
    primary: String,
    blocked: bool,
    includes_deps: bool,
    options: Vec<crate::ModPlanOption>,
    toggleable: HashSet<String>,
}

#[derive(Default)]
struct ResolveState {
    selected: HashSet<String>,
    known_optional: Vec<String>,
    base_required: HashSet<String>,
    base_required_known: bool,
}

impl ResolveState {
    fn is_covered_in_plan(plan: &Plan, id: &str) -> bool {
        plan.missing.iter().any(|f| f.project == id)
    }

    fn record(&mut self, plan: &Plan, ok: bool) {
        if ok {
            // 成功重算后清除不可达的已选子项，只保留当前 plan.optional 可达项
            // 或确实被必需路径覆盖且仍实际存在于计划中的已选项。
            self.selected
                .retain(|id| plan.optional.contains(id) || Self::is_covered_in_plan(plan, id));
            self.known_optional.retain(|id| {
                plan.optional.contains(id)
                    || (self.selected.contains(id) && Self::is_covered_in_plan(plan, id))
            });
            // A reachable selected option can become required in this resolution.
            // Keep its disabled row even if it was not present in the previous dialog.
            let mut retained: Vec<_> = self.selected.iter().filter(|id| !self.known_optional.contains(id)).cloned().collect();
            retained.sort();
            self.known_optional.extend(retained);
            if self.selected.is_empty() {
                self.base_required = plan.missing.iter().map(|f| f.project.clone()).collect();
                self.base_required_known = true;
            }
        }
        for id in &plan.optional {
            if !self.known_optional.contains(id) {
                self.known_optional.push(id.clone());
            }
        }
    }

    fn visible_optional(&self, plan: &Plan, ok: bool) -> Vec<String> {
        let mut out = Vec::new();
        for id in &self.known_optional {
            let keep = !ok
                || plan.optional.contains(id)
                || (self.selected.contains(id) && Self::is_covered_in_plan(plan, id));
            if keep && !out.contains(id) {
                out.push(id.clone());
            }
        }
        for id in &plan.optional {
            if !out.contains(id) {
                out.push(id.clone());
            }
        }
        if !ok {
            for id in &self.selected {
                if !out.contains(id) {
                    out.push(id.clone());
                }
            }
        }
        out
    }

    fn dialog_view(
        &self,
        target: &Target,
        plan: &Plan,
        root: &ModFile,
        old_name: Option<&str>,
        issue: Option<String>,
    ) -> DialogView {
        let blocked = issue.is_some();
        let visible_optional = self.visible_optional(plan, !blocked);
        let has_optional = !visible_optional.is_empty();
        let mut options = Vec::with_capacity(visible_optional.len());
        let mut toggleable = HashSet::new();
        for id in &visible_optional {
            let is_selected = self.selected.contains(id);
            let missing_file = plan.missing.iter().find(|f| f.project == *id);
            let in_plan_optional = plan.optional.contains(id);
            let locked = self.base_required.contains(id)
                || (!blocked && missing_file.is_some() && (!is_selected || !in_plan_optional));
            let checked = locked || is_selected;
            let status = if locked {
                match missing_file {
                    Some(f) => format!("必需前置 · 将安装 {}", f.fname),
                    None => "必需前置 · 不可取消".to_owned(),
                }
            } else if is_selected {
                if blocked {
                    "已选 · 可取消勾选后重新解析".to_owned()
                } else if let Some(f) = missing_file {
                    format!("已选 · 将安装 {}", f.fname)
                } else if !plan.reused.is_empty() {
                    "已选 · 已安装，保留原文件".to_owned()
                } else {
                    "已选".to_owned()
                }
            } else {
                "可选 · 默认不安装".to_owned()
            };
            if !locked {
                toggleable.insert(id.clone());
            }
            options.push(crate::ModPlanOption {
                id: id.as_str().into(),
                label: id.as_str().into(),
                status: status.into(),
                checked,
                locked,
            });
        }

        let target_label = if target.version.is_empty() || !target.isolation {
            "共享 mods 目录"
        } else {
            &target.version
        };
        let mut text = format!("安装位置  {target_label}\n主模组  {}", root.fname);
        if let Some(old) = old_name {
            text.push_str(&format!("\n将替换  {old}"));
        }

        let (req_missing, opt_missing): (Vec<&ModFile>, Vec<&ModFile>) =
            if self.base_required_known {
                plan.missing
                    .iter()
                    .partition(|f| self.base_required.contains(&f.project))
            } else {
                (plan.missing.iter().collect(), Vec::new())
            };

        let (title, primary, hint) = if let Some(error) = issue {
            text.push_str(&format!("\n\n{error}"));
            let hint = if !self.selected.is_empty() {
                "部分已选可选前置解析失败，可取消勾选后重试，或仅安装主模组。"
            } else {
                "前置未补齐，游戏可能无法启动。"
            };
            ("无法自动补齐前置".to_owned(), String::new(), hint.to_owned())
        } else if plan.missing.is_empty() {
            if has_optional {
                text.push_str("\n\n无新增必需前置，可在下方按需选择可选前置。");
            }
            let title = if old_name.is_some() {
                if has_optional {
                    format!("确认更换主模组（含 {} 个可选前置）", options.len())
                } else {
                    "确认更换主模组".to_owned()
                }
            } else if has_optional {
                format!("确认安装主模组（含 {} 个可选前置）", options.len())
            } else {
                "确认安装主模组".to_owned()
            };
            let primary = if old_name.is_some() {
                "确认替换"
            } else {
                "确认安装"
            };
            let hint = if has_optional {
                "可选前置默认不安装，可在下方按需勾选；取消勾选不会删除已有文件。"
            } else {
                "已安装的兼容前置将保留，不会重复下载。"
            };
            (title, primary.to_owned(), hint.to_owned())
        } else {
            if !req_missing.is_empty() {
                text.push_str("\n\n必需前置（需要安装）");
                for f in &req_missing {
                    text.push_str(&format!("\n  {}", f.fname));
                }
            }
            if !opt_missing.is_empty() {
                text.push_str("\n\n已选可选前置及依赖（需要安装）");
                for f in &opt_missing {
                    if self.selected.contains(&f.project) {
                        text.push_str(&format!("\n  {}（可选）", f.fname));
                    } else {
                        text.push_str(&format!("\n  {}（由可选前置需要）", f.fname));
                    }
                }
            }
            let title = if !req_missing.is_empty() && opt_missing.is_empty() {
                format!("同时安装 {} 个必需前置？", req_missing.len())
            } else if req_missing.is_empty() {
                let has_transitive = opt_missing.iter().any(|f| !self.selected.contains(&f.project));
                if has_transitive {
                    format!("同时安装 {} 个可选前置及必需依赖？", opt_missing.len())
                } else {
                    format!("同时安装 {} 个可选前置？", opt_missing.len())
                }
            } else {
                format!(
                    "同时安装 {} 个前置（{} 个必需，{} 个可选相关）？",
                    plan.missing.len(),
                    req_missing.len(),
                    opt_missing.len()
                )
            };
            let hint = if has_optional {
                "已安装的兼容前置将保留，不会重复下载；取消勾选不会删除已有文件。"
            } else {
                "已安装的兼容前置将保留，不会重复下载。"
            };
            (title, "一起安装".to_owned(), hint.to_owned())
        };

        if !plan.reused.is_empty() {
            text.push_str(&format!(
                "\n\n已安装，保留原文件\n  {}",
                plan.reused.join("\n  ")
            ));
        }

        let includes_deps = !plan.missing.is_empty() && !blocked;
        DialogView {
            title,
            text,
            hint,
            primary,
            blocked,
            includes_deps,
            options,
            toggleable,
        }
    }
}

fn hash_matched_main_files(
    dir: &Path,
    root: &ModFile,
    previous: &[ModFile],
) -> Result<(Vec<String>, Vec<String>), String> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        other => other.map_err(|e| format!("读取 mods 目录失败：{e}"))?,
    };
    let mut same_root = Vec::new();
    let mut matched_prev = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".jar") && !lower.ends_with(".jar.disabled") {
            continue;
        }
        let meta = std::fs::metadata(entry.path()).map_err(|e| format!("{name}：{e}"))?;
        let size = meta.len();
        let may_match = |c: &ModFile| !c.sha1.is_empty() && (c.size == size || c.size == 0);
        if !may_match(root) && !previous.iter().any(may_match) {
            continue;
        }
        let hash = net::sha1_of(&entry.path()).ok_or_else(|| format!("无法校验 {name}"))?;
        if !root.sha1.is_empty() && root.sha1.eq_ignore_ascii_case(&hash) {
            same_root.push(name);
        } else if previous
            .iter()
            .any(|c| !c.sha1.is_empty() && c.sha1.eq_ignore_ascii_case(&hash))
        {
            matched_prev.push(name);
        }
    }
    same_root.sort();
    matched_prev.sort();
    Ok((same_root, matched_prev))
}

/// 确认前比对 G01 哈希识别结果与 G02 文件名候选：
/// 放行与 G02 候选完全一致的正常/中文前缀/禁用旧文件，阻断改名旧版、重复已装或不一致文件。
fn verify_detail_main_match(
    dir: &Path,
    root: &ModFile,
    previous: &[ModFile],
    g02_old: Option<&str>,
) -> Result<(), String> {
    let (same_root, matched_prev) = hash_matched_main_files(dir, root, previous)?;
    if let Some(existing) = same_root.first() {
        return Err(format!(
            "已存在相同主模组文件（{existing}），请先在 Mod 管理中核对，无需重复安装。"
        ));
    }
    match (matched_prev.as_slice(), g02_old) {
        ([], None) => Ok(()),
        ([name], Some(g02)) if name == g02 => Ok(()),
        ([name], None) => Err(format!(
            "检测到已安装的改名旧版主模组（{name}），与待替换目标不一致，已停止安装，请先在 Mod 管理中核对。"
        )),
        ([_, _, ..], _) => Err(format!(
            "发现多个已安装的旧版主模组（{}），已停止安装，请先在 Mod 管理中处理。",
            matched_prev.join("、")
        )),
        ([], Some(g02)) => Err(format!(
            "旧文件 {g02} 的校验值与历史版本不符，已保留原文件，请先在 Mod 管理中核对。"
        )),
        ([name], Some(g02)) => Err(format!(
            "本地旧文件 {name} 与待替换目标 {g02} 不一致，已停止安装，请先在 Mod 管理中核对。"
        )),
    }
}

fn reset_dialog(u: &AppWindow) {
    u.set_show_mod_plan(false);
    u.set_mod_plan_busy(false);
    u.set_mod_plan_options(ModelRc::new(VecModel::from(
        Vec::<crate::ModPlanOption>::new(),
    )));
}

fn close_dialog_if_active(weak: &slint::Weak<AppWindow>, generation: u64) {
    let w = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if ACTIVE_PLAN_GEN.get() != generation {
            return;
        }
        ACTIVE_PLAN_GEN.set(0);
        if let Some(u) = w.upgrade() {
            reset_dialog(&u);
        }
    });
}

struct DialogGuard {
    weak: slint::Weak<AppWindow>,
    generation: u64,
}

impl Drop for DialogGuard {
    fn drop(&mut self) {
        close_dialog_if_active(&self.weak, self.generation);
    }
}

#[derive(Clone)]
struct Target {
    generation: u64,
    root: PathBuf,
    version: String,
    mc: String,
    loader: String,
    isolation: bool,
    dir: PathBuf,
    threads: usize,
    session: Option<Session>,
}

impl Target {
    fn new(
        version: String,
        mc: String,
        loader: String,
        isolation: bool,
        threads: usize,
        session: Option<Session>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = modrinth::dest_dir(0, &version, isolation);
        Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            root: paths::game_dir(),
            version,
            mc,
            loader,
            isolation,
            dir,
            threads,
            session,
        }
    }

    fn current(&self, u: &AppWindow) -> bool {
        let base = self.root == paths::game_dir()
            && self.version == u.get_sel_name().as_str()
            && self.isolation == settings::Settings::load().version_isolation
            && self.dir == modrinth::dest_dir(0, &self.version, self.isolation);
        base && self.session.as_ref().is_none_or(|s| s.current(u))
    }

    async fn ensure_current(&self, weak: &slint::Weak<AppWindow>) -> Result<(), String> {
        let target = self.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        weak.upgrade_in_event_loop(move |u| {
            let _ = tx.send(target.current(&u));
        })
        .map_err(|e| e.to_string())?;
        if rx.await.unwrap_or(false) {
            Ok(())
        } else {
            Err("目标实例已变化，已取消安装".into())
        }
    }

    async fn confirm(
        &self,
        weak: &slint::Weak<AppWindow>,
        prog: &net::Progress,
        view: DialogView,
    ) -> Result<PlanAction, String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<PlanAction>();
        let w = weak.clone();
        let target = self.clone();
        let cancel = prog.cancel.clone();
        let generation = self.generation;
        slint::invoke_from_event_loop(move || {
            let Some(u) = w.upgrade() else { return };
            if !target.current(&u) {
                return;
            }
            ACTIVE_PLAN_GEN.set(generation);
            u.set_mod_plan_title(view.title.into());
            u.set_mod_plan_text(view.text.into());
            u.set_mod_plan_hint(view.hint.into());
            u.set_mod_plan_primary(view.primary.into());
            u.set_mod_plan_blocked(view.blocked);
            u.set_mod_plan_includes_deps(view.includes_deps);
            u.set_mod_plan_options(ModelRc::new(VecModel::from(view.options)));
            u.set_mod_plan_busy(false);
            let sender = Rc::new(RefCell::new(Some(tx)));
            {
                let sender = Rc::clone(&sender);
                let win = u.as_weak();
                let target_check = target.clone();
                let cancel = cancel.clone();
                u.on_mod_plan_choice(move |choice| {
                    if ACTIVE_PLAN_GEN.get() != generation {
                        return;
                    }
                    if choice == 0 {
                        cancel.store(true, Ordering::Relaxed);
                        ACTIVE_PLAN_GEN.set(0);
                        if let Some(win) = win.upgrade() {
                            reset_dialog(&win);
                        }
                        if let Some(tx) = sender.borrow_mut().take() {
                            let _ = tx.send(PlanAction::Choice(0));
                        }
                        return;
                    }
                    let Some(tx) = sender.borrow_mut().take() else {
                        return;
                    };
                    let Some(win) = win.upgrade() else { return };
                    ACTIVE_PLAN_GEN.set(0);
                    reset_dialog(&win);
                    if !target_check.current(&win) {
                        return;
                    }
                    let _ = tx.send(PlanAction::Choice(choice));
                });
            }
            {
                let win = u.as_weak();
                let toggleable = view.toggleable;
                let target_check = target;
                u.on_mod_plan_toggle(move |id| {
                    if ACTIVE_PLAN_GEN.get() != generation {
                        return;
                    }
                    let id = id.to_string();
                    if !toggleable.contains(&id) {
                        return;
                    }
                    let Some(win) = win.upgrade() else { return };
                    if !target_check.current(&win) {
                        ACTIVE_PLAN_GEN.set(0);
                        reset_dialog(&win);
                        sender.borrow_mut().take();
                        return;
                    }
                    if let Some(tx) = sender.borrow_mut().take() {
                        win.set_mod_plan_busy(true);
                        let _ = tx.send(PlanAction::Toggle(id));
                    }
                });
            }
            u.set_show_mod_plan(true);
        })
        .map_err(|e| e.to_string())?;
        tokio::pin!(rx);
        loop {
            tokio::select! {
                res = &mut rx => {
                    return res.map_err(|_| "目标实例已变化，已取消安装".to_owned());
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    if prog.cancelled() {
                        close_dialog_if_active(weak, generation);
                        return Err("已取消安装".into());
                    }
                }
            }
        }
    }

    async fn run(
        &self,
        source: Source,
        weak: &slint::Weak<AppWindow>,
        prog: &net::Progress,
        emitter: &report::Emitter,
    ) -> RunOutcome {
        let cfg = settings::Settings::load();
        let ua = modrinth_ua(&cfg);
        let input = match source {
            Source::Row {
                file,
                previous,
                single,
                ..
            } => RunInput {
                root: *file,
                previous,
                single: Some(*single),
            },
            Source::Quick { project, cf } => {
                let files =
                    match dependencies::versions(cf, &ua, &project, &self.mc, &self.loader).await {
                        Ok(files) => files,
                        Err(e) => return RunOutcome::Batch(Err(e)),
                    };
                let Some(file) = ModFile::preferred(&files) else {
                    return RunOutcome::Batch(Err("没有适配当前实例的模组版本".into()));
                };
                RunInput {
                    root: file,
                    previous: files,
                    single: None,
                }
            }
        };
        let cf = input.root.cf_id != 0;
        self.run_with(
            input,
            weak,
            prog,
            emitter,
            async |id| dependencies::versions(cf, &ua, id, &self.mc, &self.loader).await,
        )
        .await
    }

    async fn run_with(
        &self,
        input: RunInput,
        weak: &slint::Weak<AppWindow>,
        prog: &net::Progress,
        emitter: &report::Emitter,
        mut fetch: impl AsyncFnMut(&str) -> Result<Vec<ModFile>, String>,
    ) -> RunOutcome {
        let RunInput {
            mut root,
            previous,
            single,
        } = input;
        let report_guard = prog.keep_reporting(Some(emitter.clone()), "install-progress");
        let _dialog = DialogGuard {
            weak: weak.clone(),
            generation: self.generation,
        };
        let mut plan = match Plan::new(self.dir.clone()) {
            Ok(plan) => plan,
            Err(e) => return RunOutcome::Batch(Err(e)),
        };
        if let Err(e) = prog.ensure_not_cancelled() {
            return RunOutcome::Batch(Err(e));
        }
        if let Err(e) = self.ensure_current(weak).await {
            return RunOutcome::Batch(Err(e));
        }
        // 详情行带有 G02 安全单文件替换计划：确认前先比对 G01 哈希识别与 G02 候选，
        // 阻断改名旧版/重复已装/不一致文件，同时放行与 G02 候选一致的禁用文件或中文前缀。
        let single_old = match &single {
            Some(Ok(job)) => {
                let g02_old = job.old_name();
                if let Err(e) =
                    verify_detail_main_match(&self.dir, &root, &previous, g02_old.as_deref())
                {
                    return RunOutcome::Batch(Err(e));
                }
                g02_old
            }
            Some(Err(e)) => return RunOutcome::Batch(Err(e.clone())),
            None => {
                if let Err(e) = plan.check_main(&root, &previous) {
                    return RunOutcome::Batch(Err(e));
                }
                if let Err(e) = dependencies::ensure_url(&mut root).await {
                    return RunOutcome::Batch(Err(e));
                }
                None
            }
        };

        let mut resolve_state = ResolveState::default();
        let mut shown_dialog = false;

        let manual = loop {
            if let Err(e) = prog.ensure_not_cancelled() {
                return RunOutcome::Batch(Err(e));
            }
            if let Err(e) = self.ensure_current(weak).await {
                return RunOutcome::Batch(Err(e));
            }
            prog.set_label(if resolve_state.selected.is_empty() {
                "检查已安装的前置"
            } else {
                "重新解析已选前置"
            });
            let result = async {
                plan.resolve(
                    &root,
                    &self.mc,
                    &self.loader,
                    prog,
                    &mut fetch,
                    &resolve_state.selected,
                )
                .await?;
                for f in &mut plan.missing {
                    prog.ensure_not_cancelled()?;
                    dependencies::ensure_url(f).await?;
                }
                Ok::<_, String>(())
            }
            .await;
            if let Err(e) = prog.ensure_not_cancelled() {
                return RunOutcome::Batch(Err(e));
            }
            if let Err(e) = self.ensure_current(weak).await {
                return RunOutcome::Batch(Err(e));
            }

            let blocked = result.is_err();
            resolve_state.record(&plan, !blocked);
            let visible_optional = resolve_state.visible_optional(&plan, !blocked);
            let old_name = single_old.as_deref().or(plan.old.as_deref());
            let needs_confirm = shown_dialog
                || blocked
                || !plan.missing.is_empty()
                || !visible_optional.is_empty()
                || old_name.is_some()
                || !resolve_state.selected.is_empty();
            if !needs_confirm {
                break false;
            }

            shown_dialog = true;
            prog.set_label("等待确认安装");
            let view = resolve_state.dialog_view(self, &plan, &root, old_name, result.err());
            let action = match self.confirm(weak, prog, view).await {
                Ok(action) => action,
                Err(e) => return RunOutcome::Batch(Err(e)),
            };
            match action {
                PlanAction::Toggle(id) => {
                    if !resolve_state.selected.remove(&id) {
                        resolve_state.selected.insert(id);
                    }
                    continue;
                }
                PlanAction::Choice(2) if !blocked => break false,
                PlanAction::Choice(1) => {
                    let skipped_required = blocked
                        || !resolve_state.base_required_known
                        || plan
                            .missing
                            .iter()
                            .any(|f| resolve_state.base_required.contains(&f.project));
                    plan.missing.clear();
                    break skipped_required;
                }
                PlanAction::Choice(_) => return RunOutcome::Batch(Err("已取消安装".into())),
            }
        };

        if let Err(e) = prog.ensure_not_cancelled() {
            return RunOutcome::Batch(Err(e));
        }
        if let Err(e) = self.ensure_current(weak).await {
            return RunOutcome::Batch(Err(e));
        }

        // 详情行最终无新增前置（含仅可选未选、前置均已复用或明确选择“仅安装主模组”）：
        // 复用 G02 原有安全单文件替换路径，保留禁用状态、中文前缀与下载后提交前目标复核。
        if let Some(single_res) = single {
            if plan.missing.is_empty() {
                let mut job = match single_res {
                    Ok(job) => job,
                    Err(e) => return RunOutcome::Batch(Err(e)),
                };
                drop(report_guard);
                let result = job.run(weak, prog, emitter).await;
                let custom_ok = if manual {
                    Some("已安装主模组，请手动检查前置".to_owned())
                } else if !plan.reused.is_empty() {
                    Some(format!(
                        "已安装主模组，新增前置 0 个，复用 {} 个",
                        plan.reused.len()
                    ))
                } else {
                    None
                };
                return RunOutcome::Single {
                    job: Box::new(job),
                    result: result.map(|()| custom_ok),
                };
            }
            if let Err(e) = plan.check_main(&root, &previous) {
                return RunOutcome::Batch(Err(e));
            }
            if plan.old.as_deref() != single_old.as_deref() {
                return RunOutcome::Batch(Err(
                    "本地旧文件与已确认的替换目标不一致，已停止安装，请先在 Mod 管理中核对。"
                        .into(),
                ));
            }
            if let Err(e) = dependencies::ensure_url(&mut root).await {
                return RunOutcome::Batch(Err(e));
            }
            if let Err(e) = prog.ensure_not_cancelled() {
                return RunOutcome::Batch(Err(e));
            }
            if let Err(e) = self.ensure_current(weak).await {
                return RunOutcome::Batch(Err(e));
            }
        }

        if let Err(e) = plan.install(&root, prog, emitter, self.threads).await {
            return RunOutcome::Batch(Err(e));
        }
        RunOutcome::Batch(Ok(if manual {
            "已安装主模组，请手动检查前置".into()
        } else if plan.missing.is_empty() && plan.reused.is_empty() {
            format!("已安装 {}", root.fname)
        } else {
            format!(
                "已安装主模组，新增前置 {} 个，复用 {} 个",
                plan.missing.len(),
                plan.reused.len()
            )
        }))
    }
}

pub(super) fn start(u: &AppWindow, state: &AppState, source: Source) {
    let candidate = u.get_resource_delivery_candidate();
    u.set_resource_delivery_candidate(Default::default());
    if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(u)
        .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
    {
        u.set_toast_text(msg.into());
        u.set_show_toast(true);
        return;
    }
    if u.get_res_dl_busy() {
        u.set_toast_text("已有资源下载正在进行".into());
        u.set_show_toast(true);
        return;
    }
    let version = res_version_of(state);
    let cfg = settings::Settings::load();
    let isolation = cfg.version_isolation;
    let loader = state
        .sel
        .and_then(|i| state.versions.get(i))
        .map(|v| v.loader_kind.to_ascii_lowercase())
        .unwrap_or_default();
    let session = match &source {
        Source::Row { session, .. } => Some(session.clone()),
        Source::Quick { .. } => None,
    };
    let target = Target::new(
        version,
        res_mc_of(state, false),
        loader,
        isolation,
        cfg.download_threads as usize,
        session,
    );
    let list_gen = res_gen().load(Ordering::Relaxed);
    let list_src = u.get_res_src();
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
        let outcome = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt.block_on(target.run(source, &weak, &prog, &emitter)),
            Err(e) => RunOutcome::Batch(Err(e.to_string())),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            DownloadSlot::Resource.finish(&u);
            match outcome {
                RunOutcome::Single { job, result } => job.finish_ui(&u, result),
                RunOutcome::Batch(result) => {
                    if result.is_ok() && target.current(&u) && u.get_res_cat() == 0 {
                        if u.get_res_detail().as_str() == project {
                            refresh_installed(0, &target.version, target.isolation);
                            u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                        }
                        if quick
                            && res_gen().load(Ordering::Relaxed) == list_gen
                            && u.get_res_src() == list_src
                        {
                            set_res_state_of(&project, "已下载");
                            u.set_res_items(ModelRc::new(VecModel::from(res_items())));
                        }
                    }
                    let msg = match result {
                        Ok(msg) => msg,
                        Err(e) if e.contains("取消") && !e.contains("恢复失败") => e,
                        Err(e) => return show_error_brief(&u, e),
                    };
                    u.set_toast_text(msg.into());
                    u.set_show_toast(true);
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::resource_file::Spec;
    use sha1::{Digest, Sha1};
    use slint::Model;
    use std::collections::{BTreeMap, HashMap};
    use std::io::{Read, Write};
    use std::sync::{mpsc, Arc};
    use std::time::Instant;

    fn mr_mod(project: &str, ver: &str, body: &[u8], deps: &[(&str, &str)]) -> ModFile {
        let fname = format!("{project}-{ver}.jar");
        let sha1 = format!("{:x}", Sha1::digest(body));
        let mut hashes = HashMap::new();
        hashes.insert("sha1".to_owned(), sha1);
        let version = modrinth::Version {
            id: ver.to_owned(),
            project_id: project.to_owned(),
            version_type: "release".to_owned(),
            game_versions: vec!["1.21.1".to_owned()],
            loaders: vec!["fabric".to_owned()],
            dependencies: deps
                .iter()
                .map(|(id, kind)| modrinth::Dep {
                    project_id: Some((*id).to_owned()),
                    dependency_type: (*kind).to_owned(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let file = modrinth::File {
            url: format!("https://example.invalid/{fname}"),
            filename: fname,
            size: body.len() as u64,
            hashes,
            primary: true,
        };
        ModFile::mr(&version, &file)
    }

    fn res_ver_row(
        mod_file: ModFile,
        id: &str,
        body: &[u8],
        url: &str,
        installed: bool,
    ) -> ResVer {
        let name = mod_file.fname.clone();
        ResVer {
            mod_file: Some(mod_file),
            number: id.into(),
            kind: "release".into(),
            date: String::new(),
            loader: "fabric".into(),
            game: "1.21.1".into(),
            spec: Spec {
                name,
                size: body.len() as u64,
                sha1: format!("{:x}", Sha1::digest(body)),
                sha512: None,
            },
            url: url.into(),
            file_id: id.into(),
            state: String::new(),
            installed,
        }
    }

    fn snapshot_dir(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let data = std::fs::read(entry.path()).unwrap_or_default();
                out.insert(name, data);
            }
        }
        out
    }

    fn plan_options(ui: &AppWindow) -> Vec<crate::ModPlanOption> {
        let model = ui.get_mod_plan_options();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn wait_until<F>(ui: &AppWindow, predicate: F, timeout: Duration, message: &str)
    where
        F: Fn(&AppWindow) -> bool + 'static,
    {
        let predicate = Rc::new(predicate);
        if predicate(ui) {
            return;
        }
        let deadline = Instant::now() + timeout;
        let timer = slint::Timer::default();
        let weak = ui.as_weak();
        let pred_timer = Rc::clone(&predicate);
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(25), move || {
            if weak.upgrade().is_none_or(|u| pred_timer(&u)) || Instant::now() >= deadline {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(predicate(ui), "{message}");
    }

    fn spawn_plan_run(
        ui: &AppWindow,
        target: Target,
        input: RunInput,
        catalog: HashMap<String, Result<Vec<ModFile>, String>>,
    ) -> Arc<Mutex<Option<Result<String, String>>>> {
        let (prog, emitter) = DownloadSlot::Resource.start(ui, &input.root.fname, "模组安装", "测试");
        let weak = ui.as_weak();
        let outcome = Arc::new(Mutex::new(None));
        let out_bg = Arc::clone(&outcome);
        std::thread::spawn(move || {
            let run_outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(target.run_with(input, &weak, &prog, &emitter, async |id| {
                    catalog
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| Err(format!("未知测试项目 {id}")))
                })),
                Err(e) => RunOutcome::Batch(Err(e.to_string())),
            };
            let summary = match &run_outcome {
                RunOutcome::Single { result, .. } => match result {
                    Ok(msg) => Ok(msg.clone().unwrap_or_default()),
                    Err(e) => Err(e.clone()),
                },
                RunOutcome::Batch(res) => res.clone(),
            };
            *out_bg.lock().unwrap() = Some(summary);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(u) = weak.upgrade() else { return };
                DownloadSlot::Resource.finish(&u);
                if let RunOutcome::Single { job, result } = run_outcome {
                    job.finish_ui(&u, result);
                }
            });
        });
        outcome
    }

    #[test]
    fn prune_unreachable_optional_and_keep_failure_uncheck() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-opt-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let target = Target {
            generation: 1,
            root: dir.clone(),
            version: "Fabric-1.21.1".into(),
            mc: "1.21.1".into(),
            loader: "fabric".into(),
            isolation: true,
            dir: dir.clone(),
            threads: 2,
            session: None,
        };
        let root = mr_mod("main1", "1", b"main1", &[("opta", "optional")]);
        let opta = mr_mod("opta", "1", b"opta", &[("optb", "optional")]);
        let optb = mr_mod("optb", "1", b"optb", &[]);

        let mut state = ResolveState::default();
        // 1. 初始仅 A 可达
        let mut plan = Plan::new(dir.clone()).unwrap();
        plan.optional = vec!["opta".into()];
        state.record(&plan, true);
        let v1 = state.dialog_view(&target, &plan, &root, None, None);
        assert_eq!(v1.options.len(), 1);
        assert_eq!(v1.options[0].id.as_str(), "opta");
        assert!(!v1.options[0].checked);

        // 2. 勾选 A -> 暴露可选子 B，再勾选 B
        state.selected.insert("opta".into());
        plan.missing = vec![opta.clone()];
        plan.optional = vec!["opta".into(), "optb".into()];
        state.record(&plan, true);
        state.selected.insert("optb".into());
        plan.missing = vec![opta.clone(), optb.clone()];
        state.record(&plan, true);
        let v2 = state.dialog_view(&target, &plan, &root, None, None);
        assert_eq!(v2.options.len(), 2);
        assert!(v2.options.iter().all(|o| o.checked && !o.locked));

        // 3. 撤选 A -> 成功重算后 B 不再可达，必须从 selected 与选项中清除，不得误报已装
        state.selected.remove("opta");
        plan.missing.clear();
        plan.reused.clear();
        plan.optional = vec!["opta".into()];
        state.record(&plan, true);
        assert!(state.selected.is_empty(), "不可达的 optb 必须从 selected 清除");
        let v3 = state.dialog_view(&target, &plan, &root, None, None);
        assert_eq!(v3.options.len(), 1);
        assert_eq!(v3.options[0].id.as_str(), "opta");
        assert!(!v3.options[0].checked);
        assert!(!v3.options[0].status.contains("已安装"));

        // 4. 若 B 确实被必需路径覆盖且仍在 plan.missing 中，保留为锁定不可取消
        state.selected.insert("opta".into());
        state.selected.insert("optb".into());
        plan.missing = vec![opta, optb];
        plan.optional = vec!["opta".into()];
        state.record(&plan, true);
        let v4 = state.dialog_view(&target, &plan, &root, None, None);
        let b_opt = v4
            .options
            .iter()
            .find(|o| o.id.as_str() == "optb")
            .expect("被必需覆盖且在 missing 中的项应保留展示");
        assert!(b_opt.checked && b_opt.locked);
        assert!(!v4.toggleable.contains("optb"));

        // 5. 解析失败时保留撤选入口
        state.selected.insert("optbad".into());
        let mut failed_plan = Plan::new(dir.clone()).unwrap();
        failed_plan.optional.clear();
        state.record(&failed_plan, false);
        let v5 = state.dialog_view(&target, &failed_plan, &root, None, Some("失败".into()));
        assert!(v5
            .options
            .iter()
            .any(|o| o.id.as_str() == "optbad" && o.checked && !o.locked));
        assert!(v5.toggleable.contains("optbad"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detail_main_match_blocks_renamed_and_allows_g02_disabled() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-main-match-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let old_mod = mr_mod("optmod", "1", b"old-body", &[]);
        let new_mod = mr_mod("optmod", "2", b"new-body", &[("opta", "optional")]);
        let previous = vec![old_mod, new_mod.clone()];

        // 1. 空目录 + 无 G02 候选 -> 放行
        assert!(verify_detail_main_match(&dir, &new_mod, &previous, None).is_ok());

        // 2. 改名旧主模组 custom.jar，G02 未识别 -> 阻断并提示 custom.jar
        std::fs::write(dir.join("custom.jar"), b"old-body").unwrap();
        let err = verify_detail_main_match(&dir, &new_mod, &previous, None).unwrap_err();
        assert!(err.contains("custom.jar"), "应指出改名旧文件：{err}");
        std::fs::remove_file(dir.join("custom.jar")).unwrap();

        // 3. 改名的相同主模组 custom-same.jar -> 阻断重复安装
        std::fs::write(dir.join("custom-same.jar"), b"new-body").unwrap();
        let err = verify_detail_main_match(&dir, &new_mod, &previous, None).unwrap_err();
        assert!(err.contains("custom-same.jar"), "应阻止重复安装：{err}");
        std::fs::remove_file(dir.join("custom-same.jar")).unwrap();

        // 4. G02 正确匹配的禁用+中文前缀旧文件 -> 不提前拒绝，放行
        std::fs::write(dir.join("[中文] optmod-1.jar.disabled"), b"old-body").unwrap();
        assert!(verify_detail_main_match(
            &dir,
            &new_mod,
            &previous,
            Some("[中文] optmod-1.jar.disabled"),
        )
        .is_ok());

        // 5. 同时存在 G02 候选与另一改名旧版 -> 阻断多候选
        std::fs::write(dir.join("custom.jar"), b"old-body").unwrap();
        assert!(verify_detail_main_match(
            &dir,
            &new_mod,
            &previous,
            Some("[中文] optmod-1.jar.disabled"),
        )
        .is_err());
        std::fs::remove_file(dir.join("custom.jar")).unwrap();

        // 6. G02 候选内容被篡改 -> 哈希不匹配阻断
        std::fs::write(dir.join("[中文] optmod-1.jar.disabled"), b"tampered").unwrap();
        assert!(verify_detail_main_match(
            &dir,
            &new_mod,
            &previous,
            Some("[中文] optmod-1.jar.disabled"),
        )
        .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证可选前置选择与保护"]
    fn optional_dependencies_callbacks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-optional-{}", uuid::Uuid::new_v4()));
        let game_root = root.join("game");
        std::fs::create_dir_all(&game_root).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        paths::set_game_root(&game_root.to_string_lossy());
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = true;
        cfg.save().unwrap();

        let version = "Fabric-1.21.1";
        let mods_dir = modrinth::dest_dir(0, version, true);
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::write(mods_dir.join("[已装]optinst-renamed.jar"), b"optinst-body").unwrap();
        std::fs::write(mods_dir.join("player-keep.jar"), b"player-keep-body").unwrap();
        let initial_files = snapshot_dir(&mods_dir);

        let shared = mr_mod("shared1", "1", b"shared1-body", &[]);
        let optchild = mr_mod("optchild", "1", b"optchild-body", &[]);
        let opta = mr_mod(
            "opta",
            "1",
            b"opta-body",
            &[("shared1", "required"), ("optchild", "optional")],
        );
        let optb = mr_mod("optb", "1", b"optb-body", &[("shared1", "required")]);
        let optinst = mr_mod("optinst", "1", b"optinst-body", &[]);
        let req1 = mr_mod("req1", "1", b"req1-body", &[("shared1", "required")]);

        let mut catalog: HashMap<String, Result<Vec<ModFile>, String>> = HashMap::new();
        catalog.insert("shared1".into(), Ok(vec![shared]));
        catalog.insert("optchild".into(), Ok(vec![optchild]));
        catalog.insert("opta".into(), Ok(vec![opta]));
        catalog.insert("optb".into(), Ok(vec![optb]));
        catalog.insert("optinst".into(), Ok(vec![optinst]));
        catalog.insert("req1".into(), Ok(vec![req1]));
        catalog.insert("optbad".into(), Err("模拟解析失败".into()));

        let ui = AppWindow::new().unwrap();
        crate::ui::downloads::bind(&ui);
        ui.set_sel_name(version.into());

        // 1. 仅可选前置：默认全部关闭、勾选 A 及其可选子 B 再撤 A 清除 B、共依赖只展示一次、已装复用且撤选不删已有、失败可撤选恢复、取消不写盘
        let main_optional = mr_mod(
            "mainopt",
            "1",
            b"mainopt-body",
            &[
                ("opta", "optional"),
                ("optb", "optional"),
                ("optinst", "optional"),
                ("optbad", "optional"),
            ],
        );
        assert!(
            main_optional.has_deps(),
            "仅含可选前置的模组也应由 has_deps() 分流"
        );
        let target1 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            None,
        );
        let outcome1 = spawn_plan_run(
            &ui,
            target1,
            RunInput {
                root: main_optional.clone(),
                previous: Vec::new(),
                single: None,
            },
            catalog.clone(),
        );
        wait_until(
            &ui,
            |u| u.get_show_mod_plan() && !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "仅可选前置确认框打开超时",
        );
        assert!(ui.get_res_dl_busy());
        assert!(!ui.get_mod_plan_blocked());
        assert!(!ui.get_mod_plan_includes_deps());
        assert_eq!(ui.get_mod_plan_primary().as_str(), "确认安装");
        let opts = plan_options(&ui);
        assert_eq!(opts.len(), 4);
        assert!(opts.iter().all(|o| !o.checked && !o.locked));
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 勾选 opta -> 若后端暴露其可选子 optchild，勾选后再撤 opta 必须清除 optchild 且不误报已装
        ui.invoke_mod_plan_toggle("opta".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "勾选 opta 重算超时",
        );
        assert!(ui.get_mod_plan_includes_deps());
        assert_eq!(ui.get_mod_plan_primary().as_str(), "一起安装");
        let text = ui.get_mod_plan_text().to_string();
        assert!(text.contains("opta-1.jar") && text.contains("shared1-1.jar"));
        if plan_options(&ui)
            .iter()
            .any(|o| o.id.as_str() == "optchild" && !o.checked)
        {
            ui.invoke_mod_plan_toggle("optchild".into());
            wait_until(
                &ui,
                |u| !u.get_mod_plan_busy(),
                Duration::from_secs(15),
                "勾选可选子 optchild 重算超时",
            );
            assert!(ui.get_mod_plan_text().contains("optchild-1.jar"));
            ui.invoke_mod_plan_toggle("opta".into());
            wait_until(
                &ui,
                |u| !u.get_mod_plan_busy(),
                Duration::from_secs(15),
                "撤选 opta 清除不可达子项超时",
            );
            let after_uncheck = plan_options(&ui);
            assert!(
                !after_uncheck.iter().any(|o| o.id.as_str() == "optchild"),
                "撤选父项后不可达的 optchild 不得残留显示或误报已装"
            );
            assert!(!ui.get_mod_plan_text().contains("optchild-1.jar"));
            // 再次勾选 opta，验证 optchild 回到未勾选状态
            ui.invoke_mod_plan_toggle("opta".into());
            wait_until(
                &ui,
                |u| !u.get_mod_plan_busy(),
                Duration::from_secs(15),
                "重新勾选 opta 重算超时",
            );
            assert!(plan_options(&ui)
                .iter()
                .all(|o| o.id.as_str() != "optchild" || !o.checked));
        }
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 再勾选 optb -> 共用前置 shared1 只展示一次
        ui.invoke_mod_plan_toggle("optb".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "勾选 optb 重算超时",
        );
        let text = ui.get_mod_plan_text().to_string();
        assert!(text.contains("opta-1.jar") && text.contains("optb-1.jar"));
        assert_eq!(text.matches("shared1-1.jar").count(), 1, "共依赖必须只展示一次");
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 勾选已安装的可选前置 optinst -> 复用原文件；再撤选 -> 不删除玩家已有文件
        ui.invoke_mod_plan_toggle("optinst".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "勾选 optinst 重算超时",
        );
        let text = ui.get_mod_plan_text().to_string();
        assert!(text.contains("[已装]optinst-renamed.jar"));
        assert!(!text.contains("optinst-1.jar"));
        ui.invoke_mod_plan_toggle("optinst".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "取消勾选 optinst 重算超时",
        );
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 勾选解析失败的可选前置 optbad -> 进入 blocked，仍可撤选恢复
        ui.invoke_mod_plan_toggle("optbad".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "勾选 optbad 失败返回超时",
        );
        assert!(ui.get_show_mod_plan());
        assert!(ui.get_mod_plan_blocked());
        assert!(ui.get_mod_plan_text().contains("模拟解析失败"));
        assert!(plan_options(&ui)
            .iter()
            .any(|o| o.id.as_str() == "optbad" && o.checked && !o.locked));
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        ui.invoke_mod_plan_toggle("optbad".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "撤销 optbad 恢复超时",
        );
        assert!(!ui.get_mod_plan_blocked());
        assert_eq!(
            ui.get_mod_plan_text().matches("shared1-1.jar").count(),
            1
        );
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 取消安装 -> 关闭弹窗、释放下载槽、不写盘不删旧文件
        ui.invoke_mod_plan_choice(0);
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "取消安装释放槽位超时",
        );
        assert!(!ui.get_show_mod_plan());
        assert!(res_slot().lock().unwrap().is_none());
        let res1 = outcome1.lock().unwrap().take().unwrap();
        assert!(res1.unwrap_err().contains("取消"));
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 2. 失败状态下调用确认(2)不得默默确认残缺计划，且不写盘
        let target2 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            None,
        );
        let outcome2 = spawn_plan_run(
            &ui,
            target2,
            RunInput {
                root: main_optional,
                previous: Vec::new(),
                single: None,
            },
            catalog.clone(),
        );
        wait_until(
            &ui,
            |u| u.get_show_mod_plan() && !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "第二轮确认框打开超时",
        );
        ui.invoke_mod_plan_toggle("optbad".into());
        wait_until(
            &ui,
            |u| !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "第二轮失败重算超时",
        );
        assert!(ui.get_mod_plan_blocked());
        ui.invoke_mod_plan_choice(2);
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "失败态确认退出超时",
        );
        assert!(!ui.get_show_mod_plan());
        assert!(res_slot().lock().unwrap().is_none());
        assert!(outcome2.lock().unwrap().take().unwrap().is_err());
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        // 3. 必需路径覆盖可选前置不可取消；切换目标实例后确认拒绝且不写盘
        let main_required_overlap = mr_mod(
            "mainreq",
            "1",
            b"mainreq-body",
            &[
                ("req1", "required"),
                ("shared1", "optional"),
                ("opta", "optional"),
            ],
        );
        let target3 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            None,
        );
        let outcome3 = spawn_plan_run(
            &ui,
            target3,
            RunInput {
                root: main_required_overlap,
                previous: Vec::new(),
                single: None,
            },
            catalog,
        );
        wait_until(
            &ui,
            |u| u.get_show_mod_plan() && !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "必需覆盖确认框打开超时",
        );
        let text = ui.get_mod_plan_text().to_string();
        assert!(text.contains("req1-1.jar") && text.contains("shared1-1.jar"));
        let opts3 = plan_options(&ui);
        if let Some(shared_opt) = opts3.iter().find(|o| o.id.as_str() == "shared1") {
            assert!(shared_opt.checked && shared_opt.locked);
        }
        assert!(opts3
            .iter()
            .any(|o| o.id.as_str() == "opta" && !o.checked && !o.locked));
        ui.invoke_mod_plan_toggle("shared1".into());
        assert!(!ui.get_mod_plan_busy());

        ui.set_sel_name("Other-Instance".into());
        ui.invoke_mod_plan_choice(2);
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "目标变化取消退出超时",
        );
        assert!(!ui.get_show_mod_plan());
        assert!(res_slot().lock().unwrap().is_none());
        let res3 = outcome3.lock().unwrap().take().unwrap();
        assert!(res3.unwrap_err().contains("目标实例已变化"));
        assert_eq!(snapshot_dir(&mods_dir), initial_files);

        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调与本地 HTTP，验证仅可选详情替换复用 G02 路径"]
    fn optional_detail_single_replace_uses_g02_safely() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-g02-opt-{}", uuid::Uuid::new_v4()));
        let game_root = root.join("game");
        std::fs::create_dir_all(&game_root).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        paths::set_game_root(&game_root.to_string_lossy());
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = true;
        cfg.save().unwrap();

        let version = "Fabric-1.21.1";
        let mods_dir = modrinth::dest_dir(0, version, true);
        std::fs::create_dir_all(&mods_dir).unwrap();
        std::fs::write(mods_dir.join("[中文] optmod-1.jar.disabled"), b"old-body").unwrap();

        let hit = Arc::new(AtomicBool::new(false));
        let hit_srv = Arc::clone(&hit);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0; 4096];
                let _ = stream.read(&mut req);
                let body: &[u8] = if req.starts_with(b"GET /gated") {
                    hit_srv.store(true, Ordering::SeqCst);
                    let _ = release_rx.recv();
                    b"new2-body"
                } else if req.starts_with(b"GET /v3") {
                    b"new3-body"
                } else {
                    b"new2-body"
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });

        let ui = AppWindow::new().unwrap();
        crate::ui::downloads::bind(&ui);
        ui.set_res_cat(0);
        ui.set_sel_name(version.into());

        let old_mod = mr_mod("optmod", "1", b"old-body", &[]);
        let new2_mod = mr_mod("optmod", "2", b"new2-body", &[("opta", "optional")]);
        let new3_mod = mr_mod("optmod", "3", b"new3-body", &[("reqfail", "required")]);
        let mut catalog: HashMap<String, Result<Vec<ModFile>, String>> = HashMap::new();
        catalog.insert("opta".into(), Ok(vec![mr_mod("opta", "1", b"opta", &[])]));
        catalog.insert("reqfail".into(), Err("模拟必需前置解析失败".into()));

        // 1. 下载中切走详情项目：下载后提交前必须由 G02 目标复核拦截，旧禁用文件完好
        let session1 = super::super::download::open(&ui, 0, "optmod", 0, version, true);
        ui.set_res_detail("optmod".into());
        let job1 = {
            let mut rows = res_vers().lock().unwrap();
            *rows = vec![
                res_ver_row(old_mod.clone(), "v1", b"old-body", "", true),
                res_ver_row(
                    new2_mod.clone(),
                    "v2",
                    b"new2-body",
                    &format!("{server}/gated"),
                    false,
                ),
            ];
            super::super::download::build_row_job(session1.clone(), &rows, 1)
                .unwrap()
                .0
        };
        let target1 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            Some(session1),
        );
        let outcome1 = spawn_plan_run(
            &ui,
            target1,
            RunInput {
                root: new2_mod.clone(),
                previous: vec![old_mod.clone(), new2_mod.clone()],
                single: Some(Ok(job1)),
            },
            catalog.clone(),
        );
        wait_until(
            &ui,
            |u| u.get_show_mod_plan() && !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "禁用旧版仅可选确认框应正常弹出",
        );
        assert!(ui.get_mod_plan_text().contains("[中文] optmod-1.jar.disabled"));
        assert_eq!(ui.get_mod_plan_primary().as_str(), "确认替换");
        ui.invoke_mod_plan_choice(2);
        let hit_check = Arc::clone(&hit);
        wait_until(
            &ui,
            move |_| hit_check.load(Ordering::SeqCst),
            Duration::from_secs(10),
            "应已进入本地 HTTP 下载",
        );
        // 下载进行中切换到另一项目，随后放行响应
        let _ = super::super::download::open(&ui, 0, "other-mod", 0, version, true);
        ui.set_res_detail("other-mod".into());
        let _ = release_tx.send(());
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "下载中切项目后应退出并释放槽位",
        );
        assert!(outcome1.lock().unwrap().take().unwrap().is_err());
        assert_eq!(
            std::fs::read(mods_dir.join("[中文] optmod-1.jar.disabled")).unwrap(),
            b"old-body"
        );
        assert!(!mods_dir.join("[中文] optmod-2.jar.disabled").exists());
        assert!(!mods_dir.join("optmod-2.jar").exists());

        // 2. 仅可选未勾选确认替换：保留中文前缀与 .disabled
        let session2 = super::super::download::open(&ui, 0, "optmod", 0, version, true);
        ui.set_res_detail("optmod".into());
        let job2 = {
            let mut rows = res_vers().lock().unwrap();
            *rows = vec![
                res_ver_row(old_mod.clone(), "v1", b"old-body", "", true),
                res_ver_row(
                    new2_mod.clone(),
                    "v2",
                    b"new2-body",
                    &format!("{server}/v2"),
                    false,
                ),
            ];
            super::super::download::build_row_job(session2.clone(), &rows, 1)
                .unwrap()
                .0
        };
        let target2 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            Some(session2),
        );
        let outcome2 = spawn_plan_run(
            &ui,
            target2,
            RunInput {
                root: new2_mod.clone(),
                previous: vec![old_mod.clone(), new2_mod.clone()],
                single: Some(Ok(job2)),
            },
            catalog.clone(),
        );
        wait_until(
            &ui,
            |u| u.get_show_mod_plan() && !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "第二轮仅可选替换确认框打开超时",
        );
        ui.invoke_mod_plan_choice(2);
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "仅可选安全替换完成超时",
        );
        assert!(outcome2.lock().unwrap().take().unwrap().is_ok());
        assert!(!mods_dir.join("[中文] optmod-1.jar.disabled").exists());
        assert_eq!(
            std::fs::read(mods_dir.join("[中文] optmod-2.jar.disabled")).unwrap(),
            b"new2-body"
        );
        assert!(!mods_dir.join("optmod-2.jar").exists());
        assert!(res_vers().lock().unwrap()[1].installed);

        // 3. 解析受阻时明确点击“仅安装主模组”(1)：仍复用 G02 安全替换并保留明确仅主模组提示
        let session3 = super::super::download::open(&ui, 0, "optmod", 0, version, true);
        ui.set_res_detail("optmod".into());
        let job3 = {
            let mut rows = res_vers().lock().unwrap();
            *rows = vec![
                res_ver_row(new2_mod.clone(), "v2", b"new2-body", "", true),
                res_ver_row(
                    new3_mod.clone(),
                    "v3",
                    b"new3-body",
                    &format!("{server}/v3"),
                    false,
                ),
            ];
            super::super::download::build_row_job(session3.clone(), &rows, 1)
                .unwrap()
                .0
        };
        let target3 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            Some(session3),
        );
        let outcome3 = spawn_plan_run(
            &ui,
            target3,
            RunInput {
                root: new3_mod.clone(),
                previous: vec![new2_mod.clone(), new3_mod.clone()],
                single: Some(Ok(job3)),
            },
            catalog.clone(),
        );
        wait_until(
            &ui,
            |u| u.get_show_mod_plan() && !u.get_mod_plan_busy(),
            Duration::from_secs(15),
            "受阻仅主模组确认框打开超时",
        );
        assert!(ui.get_mod_plan_blocked());
        ui.invoke_mod_plan_choice(1);
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "受阻仅主模组替换完成超时",
        );
        let msg3 = outcome3.lock().unwrap().take().unwrap().unwrap();
        assert!(msg3.contains("仅") || msg3.contains("手动检查前置"));
        assert!(!mods_dir.join("[中文] optmod-2.jar.disabled").exists());
        assert_eq!(
            std::fs::read(mods_dir.join("[中文] optmod-3.jar.disabled")).unwrap(),
            b"new3-body"
        );
        assert!(res_slot().lock().unwrap().is_none());

        // 4 & 5. 改名旧主模组 custom.jar（G02 未识别、G01 哈希命中）：
        // 无论是单文件（仅可选）还是批量（含必需前置），均在确认前阻断，不删不重复下载
        std::fs::remove_file(mods_dir.join("[中文] optmod-3.jar.disabled")).unwrap();
        std::fs::write(mods_dir.join("custom.jar"), b"old-body").unwrap();
        let renamed_snap = snapshot_dir(&mods_dir);

        let session4 = super::super::download::open(&ui, 0, "optmod", 0, version, true);
        ui.set_res_detail("optmod".into());
        let job4 = {
            let mut rows = res_vers().lock().unwrap();
            *rows = vec![
                res_ver_row(old_mod.clone(), "v1", b"old-body", "", false),
                res_ver_row(
                    new2_mod.clone(),
                    "v2",
                    b"new2-body",
                    &format!("{server}/v2"),
                    false,
                ),
            ];
            super::super::download::build_row_job(session4.clone(), &rows, 1)
                .unwrap()
                .0
        };
        assert!(job4.old_name().is_none());
        let target4 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            Some(session4),
        );
        let outcome4 = spawn_plan_run(
            &ui,
            target4,
            RunInput {
                root: new2_mod.clone(),
                previous: vec![old_mod.clone(), new2_mod],
                single: Some(Ok(job4)),
            },
            catalog.clone(),
        );
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "改名旧版单文件阻断退出超时",
        );
        assert!(!ui.get_show_mod_plan());
        let err4 = outcome4.lock().unwrap().take().unwrap().unwrap_err();
        assert!(err4.contains("custom.jar"), "单文件应阻断并指出改名旧版：{err4}");
        assert_eq!(snapshot_dir(&mods_dir), renamed_snap);

        let req_ok = mr_mod("reqok", "1", b"reqok-body", &[]);
        let new4_batch = mr_mod("optmod", "4", b"new4-body", &[("reqok", "required")]);
        catalog.insert("reqok".into(), Ok(vec![req_ok]));
        let session5 = super::super::download::open(&ui, 0, "optmod", 0, version, true);
        ui.set_res_detail("optmod".into());
        let job5 = {
            let mut rows = res_vers().lock().unwrap();
            *rows = vec![
                res_ver_row(old_mod.clone(), "v1", b"old-body", "", false),
                res_ver_row(
                    new4_batch.clone(),
                    "v4",
                    b"new4-body",
                    &format!("{server}/v3"),
                    false,
                ),
            ];
            super::super::download::build_row_job(session5.clone(), &rows, 1)
                .unwrap()
                .0
        };
        assert!(job5.old_name().is_none());
        let target5 = Target::new(
            version.into(),
            "1.21.1".into(),
            "fabric".into(),
            true,
            2,
            Some(session5),
        );
        let outcome5 = spawn_plan_run(
            &ui,
            target5,
            RunInput {
                root: new4_batch.clone(),
                previous: vec![old_mod, new4_batch],
                single: Some(Ok(job5)),
            },
            catalog,
        );
        wait_until(
            &ui,
            |u| !u.get_res_dl_busy(),
            Duration::from_secs(15),
            "改名旧版批量阻断退出超时",
        );
        assert!(!ui.get_show_mod_plan());
        let err5 = outcome5.lock().unwrap().take().unwrap().unwrap_err();
        assert!(err5.contains("custom.jar"), "批量应阻断并指出改名旧版：{err5}");
        assert_eq!(snapshot_dir(&mods_dir), renamed_snap);
        assert!(res_slot().lock().unwrap().is_none());

        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
