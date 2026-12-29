//! The UI thread owns ordering, history and the slot. Workers only see frozen
//! input. Join before handoff, including cancellation during metadata lookup.
use super::*;
use crate::mc::dependencies::ModFile;
use crate::QueueItem;
use std::thread::JoinHandle;

type Key = (i32, i32);
type Outcome = Result<Option<String>, String>;

#[derive(Clone)]
struct Work {
    job: Job,
    request: Option<mod_install::Request>,
}

struct Entry {
    row: QueueItem,
    session: Session,
    frozen: Arc<OnceLock<Result<Work, String>>>,
    lookup: Option<JoinHandle<Result<Work, String>>>,
    owner: Option<Arc<AtomicBool>>,
}

impl Entry {
    fn key(&self) -> Key {
        (self.row.task_id, self.row.attempt)
    }

    fn live(&self) -> bool {
        self.owner.is_some() || self.row.state == "waiting"
    }

    fn new(session: Session, name: String, mods: bool) -> Result<Self, String> {
        let id = token();
        if id == 0 {
            return Err("任务编号已耗尽，请重启启动器".into());
        }
        let target = format!(
            "{} · {}",
            if session.version.is_empty() {
                "共享目录"
            } else {
                &session.version
            },
            session.dir.display()
        );
        Ok(Self {
            row: QueueItem {
                task_id: id,
                attempt: 1,
                name: name.into(),
                kind: if mods { "模组安装" } else { "资源下载" }.into(),
                state: "waiting".into(),
                target: target.into(),
                message: Default::default(),
            },
            session,
            frozen: Arc::default(),
            lookup: None,
            owner: None,
        })
    }

    fn cancel_waiting(&mut self) {
        self.release();
        self.row.state = "cancelled".into();
    }

    fn release(&mut self) {
        self.lookup = None;
        self.frozen = Arc::default();
    }
}

#[cfg(test)]
mod tests;

thread_local! {
    static ITEMS: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
}

fn publish(u: &AppWindow) {
    let (rows, count, active) = ITEMS.with_borrow(|q| {
        (
            q.iter().map(|e| e.row.clone()).collect::<Vec<_>>(),
            q.iter().filter(|e| e.live()).count(),
            q.iter().any(|e| e.owner.is_some()),
        )
    });
    u.set_queue_count(count as i32);
    u.set_queue_active(active);
    u.set_queue_items(ModelRc::new(VecModel::from(rows)));
}

fn owns(expected: &Arc<AtomicBool>) -> bool {
    res_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, expected))
}

pub(super) fn conflict(u: &AppWindow) -> Option<String> {
    use crate::ui::{mods, update, version};
    if let Some(msg) = version::cloning::busy_message_if_busy(u)
        .or_else(|| version::saves::busy_message_if_busy(u))
        .or_else(|| version::upgrade::busy_message_if_busy(u))
        .or_else(|| version::health::busy_message_if_busy(u))
        .or_else(|| mods::bisect::busy_message_if_busy(u))
    {
        return Some(msg);
    }
    if u.get_del_busy()
        || version::missing::operation_active()
        || u.get_exp_busy()
        || u.get_mod_batch_busy()
        || mods::batch_is_busy()
        || update::is_installing(u)
        || u.get_launching()
        || u.get_game_running()
        || mc::launch::game_info().is_some()
    {
        return Some("游戏或实例操作正在进行，请稍后再下载".into());
    }
    let reserved = ITEMS.with_borrow(|q| q.iter().filter_map(|e| e.owner.as_ref()).any(owns));
    if !reserved
        && (u.get_res_dl_busy()
            || res_slot()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some())
    {
        return Some("已有资源下载正在进行".into());
    }
    None
}

pub(super) fn duplicate(s: &Session) -> bool {
    ITEMS.with_borrow(|q| {
        q.iter().any(|e| {
            let other = &e.session;
            e.live() && s.src == other.src && s.project == other.project && s.dir == other.dir
        })
    })
}

pub(super) fn enqueue(
    u: &AppWindow,
    job: Job,
    request: Option<mod_install::Request>,
    candidate: crate::ResDeliveryRow,
) -> Result<(), String> {
    if duplicate(&job.session) {
        toast(u, "该项目已在目标目录的下载队列中");
        return Ok(());
    }
    job.check()?;
    let entry = Entry::new(
        job.session.clone(),
        job.plan.new.name.clone(),
        request.is_some(),
    )?;
    let animate = candidate.project.as_str() == job.session.project;
    job.update(u, "已排队");
    let _ = entry.frozen.set(Ok(Work { job, request }));
    append(u, entry);
    if animate {
        u.invoke_deliver_resource_row(candidate);
    }
    Ok(())
}

fn append(u: &AppWindow, entry: Entry) {
    ITEMS.with_borrow_mut(|q| q.push(entry));
    publish(u);
    pump(u);
}

fn next_waiting(q: &mut [Entry]) -> Option<&mut Entry> {
    if q.iter().any(|e| e.owner.is_some()) {
        return None;
    }
    q.iter_mut().find(|e| e.row.state == "waiting")
}

fn pump(u: &AppWindow) {
    let next = ITEMS.with_borrow_mut(|q| {
        let e = next_waiting(q)?;
        Some((e.key(), e.row.clone(), e.frozen.clone(), e.lookup.take()))
    });
    let Some((key, row, frozen, lookup)) = next else {
        return;
    };
    let (prog, emitter) = DownloadSlot::Resource.start(u, &row.name, &row.kind, "检查资源文件");
    let owner = prog.cancel.clone();
    ITEMS.with_borrow_mut(|q| {
        if let Some(e) = q.iter_mut().find(|e| e.key() == key) {
            e.owner = Some(owner.clone());
            e.row.state = "preparing".into();
        }
    });
    publish(u);
    let weak = u.as_weak();
    let worker = std::thread::Builder::new().spawn(move || {
        if let Some(handle) = lookup {
            let resolved = handle
                .join()
                .unwrap_or_else(|_| Err("资源文件查询异常退出".into()));
            let _ = frozen.set(resolved);
        }
        prog.ensure_not_cancelled()?;
        let Work { mut job, request } = frozen.get().ok_or("缺少已冻结的下载文件")?.clone()?;
        job.check()?;
        prog.ensure_not_cancelled()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async {
            if let Some(request) = request {
                request.run(job, &weak, &prog, &emitter).await
            } else {
                running(&weak, &prog);
                job.run(&prog, &emitter).await.map(|()| None)
            }
        })
    });
    match worker {
        Ok(worker) => observe(u.as_weak(), key, owner, worker),
        Err(e) => finish(u, key, &owner, Err(e.to_string())),
    }
}

fn observe(
    weak: slint::Weak<AppWindow>,
    key: Key,
    owner: Arc<AtomicBool>,
    worker: JoinHandle<Outcome>,
) {
    slint::Timer::single_shot(Duration::from_millis(30), move || {
        if !worker.is_finished() {
            observe(weak, key, owner, worker);
            return;
        }
        let result = worker
            .join()
            .unwrap_or_else(|_| Err("资源下载线程异常退出".into()));
        if let Some(u) = weak.upgrade() {
            finish(&u, key, &owner, result);
        }
    });
}

pub(in crate::ui::resource) fn running(weak: &slint::Weak<AppWindow>, prog: &net::Progress) {
    let owner = prog.cancel.clone();
    let _ = weak.upgrade_in_event_loop(move |u| {
        if !owns(&owner) || owner.load(Ordering::Relaxed) {
            return;
        }
        let changed = ITEMS.with_borrow_mut(|q| {
            let Some(e) = q
                .iter_mut()
                .find(|e| e.owner.as_ref().is_some_and(|o| Arc::ptr_eq(o, &owner)))
            else {
                return false;
            };
            if e.row.state != "preparing" {
                return false;
            }
            e.row.state = "running".into();
            if let Some(Ok(work)) = e.frozen.get() {
                e.row.name = work.job.plan.new.name.clone().into();
                work.job.update(&u, "下载中…");
            }
            true
        });
        if changed {
            publish(&u);
        }
    });
}

fn release_entry_handles(entry: &Entry) {
    if let Some(Ok(work)) = entry.frozen.get() {
        work.job.plan.release_handles();
        work.job.proof.release_handles();
    }
}

fn finish(u: &AppWindow, key: Key, owner: &Arc<AtomicBool>, result: Outcome) {
    if !owns(owner) {
        return;
    }
    let accepted = ITEMS.with_borrow_mut(|q| {
        let e = q
            .iter_mut()
            .find(|e| e.key() == key && e.owner.as_ref().is_some_and(|o| Arc::ptr_eq(o, owner)))?;
        let job = e
            .frozen
            .get()
            .and_then(|v| v.as_ref().ok())
            .map(|w| w.job.clone());
        release_entry_handles(e);
        e.owner = None;
        match &result {
            Ok(msg) => {
                e.row.state = "done".into();
                e.row.message = msg.as_deref().unwrap_or("已完成").into();
                e.release();
            }
            Err(err)
                if owner.load(Ordering::Relaxed)
                    && err.contains("取消")
                    && !err.contains("恢复失败") =>
            {
                e.row.state = "cancelled".into();
                e.release();
            }
            Err(err) => {
                e.row.state = "failed".into();
                e.row.message = crate::logging::scrub(err).into();
            }
        }
        Some((job, q.iter().any(Entry::live)))
    });
    let Some((job, more)) = accepted else { return };
    // Handoff replaces the owned slot synchronously. No empty task/slot pulse
    // between FIFO neighbours, even while the previous result is displayed.
    if more {
        pump(u);
    } else {
        DownloadSlot::Resource.finish_if_owner(u, owner);
        publish(u);
    }
    if let Some(job) = job {
        job.finish_ui(u, result);
    } else if let Err(e) = result {
        toast(u, e);
    }
}

fn cancel(u: &AppWindow, key: Key) {
    let changed = ITEMS.with_borrow_mut(|q| {
        let Some(e) = q.iter_mut().find(|e| e.key() == key) else {
            return false;
        };
        if e.row.state == "waiting" {
            if let Some(Ok(work)) = e.frozen.get() {
                work.job.update(u, "");
            }
            e.cancel_waiting();
        } else if let Some(owner) = &e.owner {
            if !owns(owner) || e.row.state == "cancelling" {
                return false;
            }
            e.row.state = "cancelling".into();
            DownloadSlot::Resource.cancel(u);
        } else {
            return false;
        }
        true
    });
    if changed {
        publish(u);
    }
}

fn take_retry(q: &mut Vec<Entry>, key: Key) -> Option<Entry> {
    let i = q
        .iter()
        .position(|e| e.key() == key && e.row.state == "failed")?;
    let attempt = key.1.checked_add(1)?;
    let mut e = q.remove(i);
    e.row.attempt = attempt;
    e.row.state = "waiting".into();
    e.row.message = Default::default();
    Some(e)
}

pub(super) fn retry(u: &AppWindow, key: Key, confirmed: bool) {
    if u.get_show_res_replace() || busy(u) {
        return;
    }
    let Some((session, frozen)) = ITEMS.with_borrow(|q| {
        q.iter()
            .find(|e| e.key() == key && e.row.state == "failed")
            .map(|e| (e.session.clone(), e.frozen.clone()))
    }) else {
        return;
    };
    if duplicate(&session) {
        toast(u, "该项目正在排队，请稍后重试");
        return;
    }
    let validation = frozen
        .get()
        .and_then(|r| r.as_ref().ok())
        .ok_or_else(|| "未锁定文件，请重新选择具体版本".to_string())
        .and_then(|work| {
            work.job.check()?;
            Ok(work)
        });
    if let Ok(work) = &validation {
        if !confirmed && work.request.is_none() {
            if let Some(original) = work.job.old_name() {
                let id = token();
                if id == 0 {
                    work.job.plan.release_handles();
                    work.job.proof.release_handles();
                    return;
                }
                work.job.plan.release_handles();
                work.job.proof.release_handles();
                PENDING.set(Some(Confirmation::Retry(key.0, key.1)));
                u.set_res_replace_token(id);
                u.set_res_replace_tip(
                    format!(
                        "旧版  {original}\n新版  {}\n目标  {}\n\n重试成功后将替换原文件。",
                        work.job.plan.new.name,
                        session.dir.display()
                    )
                    .into(),
                );
                u.set_show_res_replace(true);
                return;
            }
        }
    }
    let entry = ITEMS.with_borrow_mut(|q| take_retry(q, key));
    let Some(mut entry) = entry else { return };
    if let Err(e) = validation {
        entry.row.state = "failed".into();
        entry.row.message = e.into();
        release_entry_handles(&entry);
    }
    append(u, entry);
}

pub(super) fn bind(u: &AppWindow) {
    let weak = u.as_weak();
    u.on_queue_cancel(move |id, attempt| {
        if let Some(u) = weak.upgrade() {
            cancel(&u, (id, attempt));
        }
    });
    let weak = u.as_weak();
    u.on_queue_retry(move |id, attempt| {
        if let Some(u) = weak.upgrade() {
            retry(&u, (id, attempt), false);
        }
    });
}

// Quick has no file ID in the callback. Begin the read-only catalogue request
// on click. Only the FIFO owner can consume its single immutable result.
pub(super) fn quick(u: &AppWindow, s: &AppState, project: String) -> Result<(), String> {
    let cfg = settings::Settings::load();
    let version = res_version_of(s);
    if u.get_sel_name().as_str() != version
        || s.res_src != u.get_res_src()
        || s.res_cat != u.get_res_cat()
        || !matches!(s.res_src, 0 | 1)
    {
        return Err("目标或资源来源已变化，请刷新列表".into());
    }
    let mut session = Session::new(
        s.res_src,
        &project,
        s.res_cat,
        &version,
        cfg.version_isolation,
    );
    session.generation = res_gen().load(Ordering::Relaxed);
    if duplicate(&session) {
        toast(u, "该项目已在目标目录的下载队列中");
        return Ok(());
    }
    let proof = ResourceTarget::capture(&session.root, &version, session.isolation, &session.dir)?;
    let mods = session.cat == 0;
    let loader = if mods {
        s.sel
            .and_then(|i| s.versions.get(i))
            .map(|v| v.loader_kind.to_ascii_lowercase())
            .unwrap_or_default()
    } else {
        res_loader_of(s)
    };
    let mc = res_mc_of(s, !mods && s.res_all_mc);
    let title = res_title_of(&project);
    let mut entry = Entry::new(
        session.clone(),
        if title.is_empty() { project } else { title },
        mods,
    )?;
    #[cfg(test)]
    let fixture = tests::CATALOGUE.take();
    let ua = modrinth_ua(&cfg);
    let threads = cfg.download_threads as usize;
    entry.lookup = Some(
        std::thread::Builder::new()
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                let fetch = || rt.block_on(catalogue(&session, &ua, &mc, &loader));
                #[cfg(test)]
                let files = match fixture {
                    Some(files) => files,
                    None => fetch()?,
                };
                #[cfg(not(test))]
                let files = fetch()?;
                freeze_quick(session, proof, files, mc, loader, threads)
            })
            .map_err(|e| e.to_string())?,
    );
    append(u, entry);
    Ok(())
}

async fn catalogue(
    s: &Session,
    ua: &str,
    mc: &str,
    loader: &str,
) -> Result<Vec<(ModFile, Spec)>, String> {
    if s.src == 1 {
        Ok(curseforge::files(&s.project, mc, loader, s.cat)
            .await?
            .iter()
            .map(|f| (ModFile::cf(f), Spec::cf(f)))
            .collect())
    } else {
        Ok(modrinth::version_list(ua, &s.project, mc, loader, s.cat)
            .await?
            .iter()
            .filter_map(|v| modrinth::file_of(v).map(|f| (ModFile::mr(v, &f), Spec::mr(&f))))
            .collect())
    }
}

fn freeze_quick(
    session: Session,
    proof: Arc<ResourceTarget>,
    files: Vec<(ModFile, Spec)>,
    mc: String,
    loader: String,
    threads: usize,
) -> Result<Work, String> {
    proof.verify()?;
    if files.iter().any(|(f, _)| {
        f.project != session.project
            || f.version.is_empty()
            || f.version == "0"
            || (f.cf_id != 0) != (session.src == 1)
    }) {
        return Err("返回的项目或文件标识不匹配".into());
    }
    let (previous, specs): (Vec<_>, Vec<_>) = files.into_iter().unzip();
    let file = ModFile::preferred(&previous).ok_or("没有适配当前实例的文件")?;
    let selected = previous
        .iter()
        .position(|f| {
            f.version == file.version
                && f.fname == file.fname
                && f.url == file.url
                && f.sha1 == file.sha1
                && f.size == file.size
        })
        .ok_or("缺少所选文件的校验信息")?;
    let spec = specs[selected].clone();
    let names = specs
        .iter()
        .map(|s| s.name.to_ascii_lowercase())
        .collect::<Vec<_>>();
    // Quick never grants permission to replace a file discovered after the click.
    if !resource_file::candidates(&session.dir, &names)?.is_empty() {
        return Err("存在旧文件，请打开详情选择版本并确认替换".into());
    }
    let mut plan = Plan::new(session.dir.clone(), spec, None, names)?;
    plan.bind_target(&proof)?;
    let mods = session.cat == 0;
    let job = Job {
        proof,
        session,
        plan,
        file_id: file.version.clone(),
        url: file.url.clone(),
        quick: true,
    };
    let request = mods.then_some(mod_install::Request {
        file,
        previous,
        mc,
        loader,
        threads,
    });
    Ok(Work { job, request })
}
