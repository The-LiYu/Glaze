use super::*;
use crate::mc::install::cloning::{self, DirErr, FileId, StagingGuard};
use crate::net::{DlTask, Mirror, Progress, StagedDl};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

pub(super) fn preview_repair_impl(
    plan: &HealthPlan,
    selected: &[String],
) -> Result<RepairPreview, HealthError> {
    if selected.is_empty() {
        return Err(HealthError::InvalidSelection("未选择任何可修复项".into()));
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for key in selected {
        if !seen.insert(key.as_str()) {
            return Err(HealthError::InvalidSelection(format!(
                "选择包含重复项：{}",
                sanitize_text(key, 80)
            )));
        }
    }
    let mut targets: HashMap<&str, &RepairTarget> = HashMap::new();
    for t in &plan.snap.targets {
        targets.insert(t.key.as_str(), t);
    }
    let mut keys = Vec::with_capacity(selected.len());
    let mut files = Vec::with_capacity(selected.len());
    let mut total_bytes = 0u64;
    let mut shared_count = 0usize;
    for key in selected {
        let Some(target) = targets.get(key.as_str()) else {
            if plan.report().issues.iter().any(|i| &i.key == key) {
                return Err(HealthError::InvalidSelection(format!(
                    "选中项不可自动修复：{}",
                    sanitize_text(key, 80)
                )));
            }
            return Err(HealthError::InvalidSelection(format!(
                "未知的修复项：{}",
                sanitize_text(key, 80)
            )));
        };
        if target.bytes == 0
            || normalize_sha1(&target.sha1).as_deref() != Some(target.sha1.as_str())
        {
            return Err(HealthError::InvalidSelection(format!(
                "选中项缺少可靠摘要或大小：{}",
                sanitize_text(key, 80)
            )));
        }
        total_bytes = total_bytes
            .checked_add(target.bytes)
            .ok_or_else(|| HealthError::InvalidSelection("修复总大小溢出".into()))?;
        if target.shared {
            shared_count += 1;
        }
        keys.push(target.key.clone());
        files.push(target.rel.clone());
    }
    Ok(RepairPreview {
        keys,
        files,
        total_bytes,
        shared_count,
    })
}

pub(super) type DownloadFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
pub(super) type DownloadFn =
    Box<dyn FnOnce(Vec<StagedDl>, Progress) -> DownloadFuture + Send>;

pub(super) async fn repair_selected(
    plan: HealthPlan,
    selected: Vec<String>,
    options: RepairOptions,
    prog: &Progress,
) -> Result<RepairOutcome, HealthError> {
    let _ = &options.download_engine;
    let threads = options.download_threads.clamp(1, 64);
    let download: DownloadFn = Box::new(move |tasks, p| {
        Box::pin(async move {
            // G11 定向修复固定走安全句柄下载，不按路径创建/截断/续传。
            crate::net::download_staged_all(tasks, &p, threads).await
        })
    });
    repair_selected_with_download(plan, selected, options, prog, download).await
}

pub(super) async fn repair_selected_with_download(
    plan: HealthPlan,
    selected: Vec<String>,
    options: RepairOptions,
    prog: &Progress,
    download: DownloadFn,
) -> Result<RepairOutcome, HealthError> {
    #[cfg(not(windows))]
    {
        let _ = (&plan, &selected, &options, prog, &download);
        return Err(HealthError::Unsafe(
            "当前平台不支持安全句柄发布，已停止定向修复".into(),
        ));
    }
    #[cfg(windows)]
    {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    let preview = preview_repair_impl(&plan, &selected)?;
    let target_cfg = plan.target().clone();
    let snap = plan.snap;
    let version = target_cfg.version.clone();
    let isolated = target_cfg.isolated;

    let mut target_by_key: HashMap<String, RepairTarget> = HashMap::new();
    for t in &snap.targets {
        target_by_key.insert(t.key.clone(), t.clone());
    }
    let mut selected_targets: Vec<RepairTarget> = Vec::with_capacity(preview.keys.len());
    for key in &preview.keys {
        let Some(t) = target_by_key.get(key) else {
            return Err(HealthError::InvalidSelection(format!(
                "修复目标已不存在：{}",
                sanitize_text(key, 80)
            )));
        };
        selected_targets.push(t.clone());
    }

    // 预检：整批仅在这一步全部通过后才创建暂存目录与下载
    let _pins = verify_roots(&snap, &version, isolated)?;
    verify_metadata_basis(&snap, prog)?;
    verify_mods_snapshot(&snap, prog)?;
    for t in &selected_targets {
        verify_target_preflight(&snap, t)?;
    }
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    let sources = prepare_sources(&selected_targets, &options)?;
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }

    let (mut guard, stage_path, _stage_canonical, root_handle) = create_stage(&snap)?;
    let mut stage_handle = Some(root_handle);

    // 暂存目录创建之后的失败都通过 RepairOutcome 精确报告，并确保清理/残留可见
    let mut outcome = RepairOutcome {
        repaired: Vec::new(),
        failed: Vec::new(),
        skipped: Vec::new(),
        cancelled: false,
        residual: None,
    };
    let mut prepared: Vec<Prepared> = Vec::with_capacity(selected_targets.len());
    let mut publish_state = PublishState::default();

    if prog.cancelled() {
        outcome.cancelled = true;
        outcome.skipped = preview.keys.clone();
        let residual = cleanup_all(&mut guard, &mut stage_handle, &mut prepared, &mut publish_state);
        outcome.residual = residual.map(|p| p.to_string_lossy().to_string());
        return Ok(outcome);
    }

    // 先以 create_new 建立暂存文件并持有只读共享的安全句柄，只登记此刻获得的身份。
    for t in selected_targets {
        let name = format!(
            "file-{}.bin",
            token12(&format!("{}|{}", t.key, t.rel))
        );
        let stage_file = stage_path.join(&name);
        match create_stage_file(&stage_file) {
            Ok((file, id)) => {
                guard.owned.files.insert(name.clone(), id);
                let shared = Arc::new(Mutex::new(file));
                prepared.push(Prepared {
                    key: t.key.clone(),
                    target: t,
                    stage_path: stage_file,
                    stage_name: name,
                    file: Some(shared),
                    stage_id: Some(id),
                    verified: false,
                });
            }
            Err(e) => {
                let reason = sanitize_text(&format!("创建暂存文件失败：{e}"), 200);
                for p in &prepared {
                    outcome.failed.push((p.key.clone(), reason.clone()));
                }
                for key in &preview.keys {
                    if !outcome.failed.iter().any(|(k, _)| k == key) {
                        outcome.failed.push((key.clone(), reason.clone()));
                    }
                }
                let residual =
                    cleanup_all(&mut guard, &mut stage_handle, &mut prepared, &mut publish_state);
                outcome.residual = residual.map(|p| p.to_string_lossy().to_string());
                return Ok(outcome);
            }
        }
    }

    let mut tasks: Vec<StagedDl> = Vec::with_capacity(prepared.len());
    let mut preparation_error = None;
    for p in &prepared {
        let task = DlTask::new(
            &sources.mirror,
            &p.target.official_url,
            p.stage_path.clone(),
            Some(p.target.sha1.clone()),
            p.target.bytes,
        );
        if task.urls().iter().any(|url| !source_url_allowed(url, &p.target.official_url, sources.mirror_origin.as_deref())) {
            preparation_error = Some((p.key.clone(), "下载地址来源校验失败，已停止修复".to_string()));
            break;
        }
        let Some(file) = p.file.clone() else {
            preparation_error = Some((p.key.clone(), "暂存文件保护句柄缺失，已停止修复".to_string()));
            break;
        };
        tasks.push(StagedDl { task, file });
    }
    if let Some((key, error)) = preparation_error {
        drop(tasks);
        outcome.skipped.extend(preview.keys.iter().filter(|k| **k != key).cloned());
        outcome.failed.push((key, error));
        let residual = cleanup_all(&mut guard, &mut stage_handle, &mut prepared, &mut publish_state);
        outcome.residual = residual.map(|p| p.to_string_lossy().to_string());
        return Ok(outcome);
    }

    prog.disable_verify_cache();
    let download_err = download(tasks, prog.clone()).await.err();
    if let Some(err) = download_err {
        if prog.cancelled() || err.contains("取消") {
            outcome.cancelled = true;
            outcome.skipped = prepared.iter().map(|p| p.key.clone()).collect();
        } else {
            let reason = sanitize_text(&format!("下载失败：{err}"), 200);
            for p in &prepared {
                outcome.failed.push((p.key.clone(), reason.clone()));
            }
        }
        let residual = cleanup_all(&mut guard, &mut stage_handle, &mut prepared, &mut publish_state);
        outcome.residual = residual.map(|p| p.to_string_lossy().to_string());
        return Ok(outcome);
    }

    // 校验暂存文件大小与 SHA1（始终通过创建时持有的同一句柄）
    for p in &mut prepared {
        if prog.cancelled() {
            outcome.cancelled = true;
            break;
        }
        match digest_stage_file(&p.file, "暂存文件", prog) {
            Ok((len, sha, id, links)) => {
                if links != 1 {
                    outcome.failed.push((
                        p.key.clone(),
                        "暂存文件链接数异常，已拒绝发布".into(),
                    ));
                } else if Some(id) != p.stage_id {
                    outcome.failed.push((
                        p.key.clone(),
                        "暂存文件身份与创建时不符，已拒绝发布".into(),
                    ));
                } else if len != p.target.bytes {
                    outcome.failed.push((
                        p.key.clone(),
                        format!(
                            "暂存文件大小不符（{} / {}），已拒绝发布",
                            len, p.target.bytes
                        ),
                    ));
                } else if !sha.eq_ignore_ascii_case(&p.target.sha1) {
                    outcome.failed.push((
                        p.key.clone(),
                        "暂存文件 SHA1 不符，已拒绝发布".into(),
                    ));
                } else {
                    p.verified = true;
                }
            }
            Err(PlainErr::Cancelled) => {
                outcome.cancelled = true;
                break;
            }
            Err(e) => {
                let reason = match e {
                    PlainErr::Link(m)
                    | PlainErr::Missing(m)
                    | PlainErr::TooLarge(m)
                    | PlainErr::Other(m) => m,
                    PlainErr::Cancelled => unreachable!(),
                };
                outcome.failed.push((
                    p.key.clone(),
                    sanitize_text(&format!("暂存文件校验失败：{reason}"), 180),
                ));
            }
        }
    }

    let mut stop_publish = false;
    if !outcome.cancelled {
        for p in &mut prepared {
            if prog.cancelled() {
                outcome.cancelled = true;
                break;
            }
            if !p.verified {
                continue;
            }
            match publish_one(
                &snap,
                &version,
                isolated,
                p,
                &guard,
                stage_handle.as_ref(),
                &mut publish_state,
                prog,
            ) {
                Ok(()) => {
                    if let Some(id) = p.stage_id {
                        publish_state.repaired.insert(
                            p.target.rel.clone(),
                            RepairedFile {
                                id,
                                bytes: p.target.bytes,
                                sha1: p.target.sha1.clone(),
                            },
                        );
                    }
                    outcome.repaired.push(p.key.clone());
                    #[cfg(test)]
                    run_publish_hook(outcome.repaired.len());
                }
                Err(PublishErr::Continue(reason)) => {
                    outcome.failed.push((p.key.clone(), reason));
                }
                Err(PublishErr::Stop(reason)) => {
                    if prog.cancelled() {
                        outcome.cancelled = true;
                    } else {
                        outcome.failed.push((p.key.clone(), reason));
                    }
                    stop_publish = true;
                    break;
                }
            }
        }
    }

    // 未执行项：因取消、父目录/暂存目录/来源元数据异常而停止的已校验目标
    if outcome.cancelled || stop_publish {
        let done: HashSet<String> = outcome
            .repaired
            .iter()
            .cloned()
            .chain(outcome.failed.iter().map(|(k, _)| k.clone()))
            .collect();
        for p in &prepared {
            if !done.contains(p.key.as_str()) && (p.verified || outcome.cancelled) {
                outcome.skipped.push(p.key.clone());
            }
        }
    }

    let residual = cleanup_all(&mut guard, &mut stage_handle, &mut prepared, &mut publish_state);
    outcome.residual = residual.map(|p| p.to_string_lossy().to_string());
    Ok(outcome)
    }
}

struct Prepared {
    key: String,
    target: RepairTarget,
    stage_path: PathBuf,
    #[allow(dead_code)]
    stage_name: String,
    file: Option<Arc<Mutex<fs::File>>>,
    stage_id: Option<FileId>,
    verified: bool,
}

#[derive(Default)]
struct PublishState {
    created_dirs: HashMap<String, CreatedDir>,
    repaired: HashMap<String, RepairedFile>,
}

struct CreatedDir {
    id: (u64, u64),
    canonical: PathBuf,
    #[allow(dead_code)]
    handle: fs::File,
}

struct RepairedFile {
    id: FileId,
    bytes: u64,
    sha1: String,
}

fn cleanup_all(
    guard: &mut StagingGuard,
    stage_handle: &mut Option<fs::File>,
    prepared: &mut [Prepared],
    state: &mut PublishState,
) -> Option<PathBuf> {
    // 清理前释放所有对外/对暂存的保护句柄，再按出生身份校验并删除自有条目。
    for p in prepared.iter_mut() {
        p.file = None;
    }
    state.created_dirs.clear();
    *stage_handle = None;
    cleanup_stage(guard)
}

enum PublishErr {
    Continue(String),
    Stop(String),
}

fn health_error_text(err: &HealthError) -> String {
    match err {
        HealthError::InvalidTarget(m)
        | HealthError::InvalidSelection(m)
        | HealthError::Changed(m)
        | HealthError::Busy(m)
        | HealthError::Unsafe(m)
        | HealthError::Failed(m) => sanitize_text(m, 200),
        HealthError::Cancelled => "已取消".into(),
    }
}

// ---------------------------------------------------------------------------
// 根、快照与来源校验
// ---------------------------------------------------------------------------

fn open_verified_dir(
    path: &Path,
    expected_id: (u64, u64),
    expected_canonical: &Path,
    label: &str,
) -> Result<fs::File, HealthError> {
    match cloning::open_plain_dir_locked(path, label) {
        Ok((handle, id, canonical)) => {
            if id == expected_id && same_path(&canonical, expected_canonical) {
                Ok(handle)
            } else {
                Err(HealthError::Changed(format!(
                    "{label} 的身份或解析路径已变化"
                )))
            }
        }
        Err(DirErr::Gone(m)) => Err(HealthError::Changed(format!("{label} 已消失：{m}"))),
        Err(DirErr::Link(m)) => Err(HealthError::Unsafe(m)),
        Err(DirErr::Other(m)) => Err(HealthError::Failed(m)),
    }
}

fn verify_roots(
    snap: &PlanSnapshot,
    version: &str,
    isolated: bool,
) -> Result<Vec<fs::File>, HealthError> {
    let mut ancestor_pins = local_dir_pins(&snap.root_path).ok_or_else(|| HealthError::Unsafe("游戏根目录或上级路径不安全".into()))?;
    let root = open_verified_dir(
        &snap.root_path,
        snap.root_id,
        &snap.root_canonical,
        "游戏根目录",
    )?;
    let versions_path = snap.root_path.join("versions");
    let versions = open_verified_dir(
        &versions_path,
        snap.versions_id,
        &snap.versions_canonical,
        "版本目录",
    )?;
    let instance_path = versions_path.join(version);
    let instance = open_verified_dir(
        &instance_path,
        snap.instance_id,
        &snap.instance_canonical,
        "实例目录",
    )?;
    let game_path = crate::paths::instance_dir_at(&snap.root_path, version, isolated);
    let game = open_verified_dir(
        &game_path,
        snap.game_id,
        &snap.game_canonical,
        "实例游戏目录",
    )?;
    ancestor_pins.extend([root, versions, instance, game]);
    Ok(ancestor_pins)
}

fn verify_plan_file(
    snap: &PlanSnapshot,
    rel: &str,
    expected: &PathSnap,
    label: &str,
    prog: &Progress,
) -> Result<Vec<fs::File>, HealthError> {
    if rel.is_empty() { return Ok(Vec::new()); }
    let inspect = inspect_rel_target(&snap.root_path, &snap.root_canonical, rel)
        .map_err(|e| HealthError::Unsafe(format!("{label}路径不安全：{e}")))?;
    match expected {
        PathSnap::Unsafe => Err(HealthError::Unsafe(format!("{label}在扫描时状态不安全"))),
        PathSnap::Missing => {
            if inspect.exists {
                Err(HealthError::Changed(format!("{label} 已出现或发生变化")))
            } else {
                Ok(Vec::new())
            }
        }
        PathSnap::Present(expected_snap) => {
            if !inspect.exists {
                return Err(HealthError::Changed(format!("{label} 已消失")));
            }
            let path = join_rel(&snap.root_path, rel);
            let mut pins = path.parent().and_then(local_dir_pins)
                .ok_or_else(|| HealthError::Unsafe(format!("{label}父路径不安全")))?;
            let (mut file, length) = open_readonly_locked(&path, label).map_err(|e| match e {
                PlainErr::Cancelled => HealthError::Cancelled,
                PlainErr::Link(m) => HealthError::Unsafe(m),
                PlainErr::Missing(_) => HealthError::Changed(format!("{label} 已消失")),
                PlainErr::Other(m) | PlainErr::TooLarge(m) => HealthError::Failed(m),
            })?;
            let (id, links) = cloning::file_identity_links(&file)
                .map_err(|e| HealthError::Failed(e.to_string()))?;
            if links != 1 || id != expected_snap.id || length != expected_snap.size {
                return Err(HealthError::Changed(format!("{label} 身份、链接数或大小已变化")));
            }
            let mut digest = Sha256::new();
            let mut total = 0u64;
            let mut chunk = [0u8; 64 * 1024];
            loop {
                if prog.cancelled() { return Err(HealthError::Cancelled); }
                let n = file.read(&mut chunk).map_err(|e| HealthError::Failed(e.to_string()))?;
                if n == 0 { break; }
                total = total.checked_add(n as u64).ok_or_else(|| HealthError::Failed("元数据大小溢出".into()))?;
                if total > length { return Err(HealthError::Changed(format!("{label} 大小已变化"))); }
                digest.update(&chunk[..n]);
            }
            let sha: [u8; 32] = digest.finalize().into();
            if sha != expected_snap.sha || total != length {
                return Err(HealthError::Changed(format!("{label} 内容已变化")));
            }
            pins.push(file);
            Ok(pins)
        }
    }
}

fn verify_metadata_basis(snap: &PlanSnapshot, prog: &Progress) -> Result<(), HealthError> {
    verify_metadata_basis_with_repaired(snap, prog, &HashMap::new()).map(|_| ())
}

fn verify_metadata_basis_with_repaired(
    snap: &PlanSnapshot,
    prog: &Progress,
    repaired: &HashMap<String, RepairedFile>,
) -> Result<Vec<fs::File>, HealthError> {
    let mut declarations = Vec::new();
    for layer in &snap.layers {
        if layer.rel != format!("versions/{0}/{0}.json", layer.name) {
            return Err(HealthError::Unsafe("版本层声明路径不匹配".into()));
        }
        declarations.push((layer.rel.as_str(), &layer.state, "版本 JSON"));
    }
    declarations.push((snap.manifest.rel.as_str(), &snap.manifest.state, "安装清单"));
    declarations.push((snap.instance_config.rel.as_str(), &snap.instance_config.state, "实例配置"));
    let mut pins = Vec::new();
    if !snap.asset_index.rel.is_empty() {
        if let Some(own) = repaired.get(&snap.asset_index.rel) {
            pins.extend(verify_repaired_own_file(snap, &snap.asset_index.rel, own, "资源索引", prog)?);
        } else {
            declarations.push((snap.asset_index.rel.as_str(), &snap.asset_index.state, "资源索引"));
        }
    }
    // Hold every existing file and parent chain until publish completes.
    // Check declarations that were absent last, immediately before the rename.
    declarations.sort_by_key(|(_, state, _)| matches!(state, PathSnap::Missing));
    for (rel, state, label) in declarations {
        pins.extend(verify_plan_file(snap, rel, state, label, prog)?);
    }
    Ok(pins)
}

/// 本事务刚发布的资源索引：只接受“路径仍指向本事务创建的文件身份且内容摘要吻合”的状态。
fn verify_repaired_own_file(
    snap: &PlanSnapshot,
    rel: &str,
    own: &RepairedFile,
    label: &str,
    prog: &Progress,
) -> Result<Vec<fs::File>, HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    let inspect = inspect_rel_target(&snap.root_path, &snap.root_canonical, rel)
        .map_err(|e| HealthError::Unsafe(format!("{label}路径不安全：{e}")))?;
    if !inspect.exists {
        return Err(HealthError::Changed(format!("{label} 已消失")));
    }
    let path = join_rel(&snap.root_path, rel);
    let mut pins = path.parent().and_then(local_dir_pins).ok_or_else(|| HealthError::Unsafe(format!("{label}父路径不安全")))?;
    let (mut file, file_len) = match open_readonly_locked(&path, label) {
        Ok(v) => v,
        Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
        Err(PlainErr::Link(m)) => return Err(HealthError::Unsafe(m)),
        Err(PlainErr::Missing(_)) => return Err(HealthError::Changed(format!("{label} 已消失"))),
        Err(PlainErr::TooLarge(m)) | Err(PlainErr::Other(m)) => {
            return Err(HealthError::Failed(m))
        }
    };
    if file_len != own.bytes {
        return Err(HealthError::Changed(format!(
            "{label} 大小与本次修复结果不符"
        )));
    }
    let (len, sha, id, links) = match digest_handle_sha1(&mut file, label, prog) {
        Ok(v) => v,
        Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
        Err(PlainErr::Link(m)) => return Err(HealthError::Unsafe(m)),
        Err(PlainErr::Missing(_)) => return Err(HealthError::Changed(format!("{label} 已消失"))),
        Err(PlainErr::TooLarge(m)) | Err(PlainErr::Other(m)) => {
            return Err(HealthError::Failed(m))
        }
    };
    if links != 1 || id != own.id || len != own.bytes || !sha.eq_ignore_ascii_case(&own.sha1) {
        return Err(HealthError::Changed(format!(
            "{label} 身份或内容与本次修复结果不符"
        )));
    }
    pins.push(file);
    Ok(pins)
}

fn verify_mods_snapshot(snap: &PlanSnapshot, prog: &Progress) -> Result<(), HealthError> {
    if snap.mods.dir_rel.is_empty() {
        return Ok(());
    }
    if snap.mods.unsafe_state {
        return Err(HealthError::Unsafe(
            "扫描时 Mod 目录或入口状态不安全，无法确认计划依据".into(),
        ));
    }
    let rel = &snap.mods.dir_rel;
    let inspect = inspect_rel_target(&snap.root_path, &snap.root_canonical, rel)
        .map_err(|e| HealthError::Unsafe(format!("Mod 目录路径不安全：{e}")))?;
    match &snap.mods.dir_id {
        None => {
            if inspect.exists {
                Err(HealthError::Changed("Mod 目录已出现或发生变化".into()))
            } else {
                Ok(())
            }
        }
        Some(expected_id) => {
            if !inspect.exists {
                return Err(HealthError::Changed("Mod 目录已消失".into()));
            }
            let path = join_rel(&snap.root_path, rel);
            let (handle, id, canonical) =
                cloning::open_plain_dir_locked(&path, "Mod 目录").map_err(|e| match e {
                    DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => {
                        HealthError::Unsafe(m)
                    }
                })?;
            drop(handle);
            let expected_canonical = cloning::canonical_child(&snap.root_canonical, rel);
            if id != *expected_id
                || !snap
                    .mods
                    .dir_canonical
                    .as_ref()
                    .is_some_and(|c| same_path(&canonical, c) && same_path(c, &expected_canonical))
            {
                return Err(HealthError::Changed(
                    "Mod 目录身份或解析路径已变化".into(),
                ));
            }
            let mut entries: Vec<_> = fs::read_dir(&path)
                .map_err(|e| HealthError::Failed(format!("读取 Mod 目录失败：{e}")))?
                .flatten()
                .collect();
            entries.sort_by_key(|e| e.file_name());
            let mut current: Vec<ModFileSnap> = Vec::new();
            for entry in entries {
                if prog.cancelled() {
                    return Err(HealthError::Cancelled);
                }
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    return Err(HealthError::Unsafe(
                        "Mod 目录出现无法识别的文件名".into(),
                    ));
                };
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".jar.disabled") || !lower.ends_with(".jar") {
                    continue;
                }
                let p = entry.path();
                let meta = fs::symlink_metadata(&p)
                    .map_err(|e| HealthError::Failed(format!("检查 Mod 文件失败：{e}")))?;
                if cloning::is_reparse(&meta)
                    || meta.file_type().is_symlink()
                    || !meta.is_file()
                {
                    return Err(HealthError::Unsafe(format!(
                        "Mod 文件 {} 不是普通文件",
                        sanitize_text(&name, 80)
                    )));
                }
                let (now, links) = match snapshot_plain_stream(&p, "Mod 文件", prog) {
                    Ok(v) => v,
                    Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
                    Err(PlainErr::Link(m)) => return Err(HealthError::Unsafe(m)),
                    Err(PlainErr::Missing(_)) => {
                        return Err(HealthError::Changed("Mod 文件已消失".into()))
                    }
                    Err(PlainErr::TooLarge(m)) | Err(PlainErr::Other(m)) => {
                        return Err(HealthError::Failed(m))
                    }
                };
                if links != 1 {
                    return Err(HealthError::Unsafe(format!(
                        "Mod 文件 {} 链接数异常",
                        sanitize_text(&name, 80)
                    )));
                }
                current.push(ModFileSnap { name, snap: now });
            }
            if current.len() != snap.mods.files.len()
                || current
                    .iter()
                    .zip(snap.mods.files.iter())
                    .any(|(a, b)| a.name != b.name || a.snap != b.snap)
            {
                return Err(HealthError::Changed(
                    "启用 Mod 文件集合、内容或身份已变化".into(),
                ));
            }
            Ok(())
        }
    }
}

fn verify_target_preflight(
    snap: &PlanSnapshot,
    target: &RepairTarget,
) -> Result<(), HealthError> {
    validate_rel_path(&target.rel)
        .map_err(|e| HealthError::Unsafe(format!("修复目标路径不安全：{e}")))?;
    verify_parent_snaps(&snap.root_path, &snap.root_canonical, &target.parents)?;
    let abs = join_rel(&snap.root_path, &target.rel);
    match fs::symlink_metadata(&abs) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                Err(HealthError::Unsafe(format!(
                    "目标路径 {} 是符号链接或重解析点",
                    target.rel
                )))
            } else {
                Err(HealthError::Changed(format!(
                    "目标已被外部补齐：{}",
                    target.rel
                )))
            }
        }
        Err(e) => Err(HealthError::Failed(format!(
            "检查目标路径失败：{e}"
        ))),
    }
}

fn format_origin(scheme: &str, host: &str, port: Option<u16>) -> String {
    let mut out = format!("{scheme}://{host}");
    if let Some(p) = port {
        let default = (scheme == "https" && p == 443) || (scheme == "http" && p == 80);
        if !default {
            out.push_str(&format!(":{p}"));
        }
    }
    out.to_ascii_lowercase()
}

fn url_origin_https(url: &str) -> Option<String> {
    let (scheme, host, port, userinfo, path, query, fragment) =
        super::files::parse_https_url(url)?;
    if scheme != "https" || userinfo || query || fragment || host.is_empty() {
        return None;
    }
    if path
        .split('/')
        .skip(1)
        .any(|s| s == "." || s == "..")
    {
        return None;
    }
    Some(format_origin("https", &host, port))
}

fn mirror_origin(mirror: &Mirror) -> Result<Option<String>, HealthError> {
    match mirror.kind.as_str() {
        "bmclapi" => {
            let origin = url_origin_https(crate::net::BMCLAPI)
                .ok_or_else(|| HealthError::Unsafe("内置镜像地址无效".into()))?;
            Ok(Some(origin))
        }
        "custom" if !mirror.custom.is_empty() => {
            let (scheme, host, port, userinfo, path, query, fragment) =
                super::files::parse_https_url(&mirror.custom)
                    .ok_or_else(|| HealthError::Unsafe("自定义镜像地址无法解析".into()))?;
            if scheme != "https" || userinfo || query || fragment || host.is_empty() {
                return Err(HealthError::Unsafe(
                    "自定义镜像必须是无凭据、无参数、无片段的 HTTPS 地址".into(),
                ));
            }
            if path != "/"
                && path
                    .split('/')
                    .skip(1)
                    .any(|s| s.is_empty() || s == "." || s == "..")
            {
                return Err(HealthError::Unsafe("自定义镜像路径不安全".into()));
            }
            Ok(Some(format_origin("https", &host, port)))
        }
        _ => Ok(None),
    }
}

fn validate_target_source(target: &RepairTarget) -> Result<(), HealthError> {
    let rel = validate_rel_path(&target.rel)
        .map_err(|e| HealthError::Unsafe(format!("修复目标路径不安全：{e}")))?;
    if rel != target.rel {
        return Err(HealthError::Unsafe("修复目标路径未规范化".into()));
    }
    let Some(sha1) = normalize_sha1(&target.sha1) else {
        return Err(HealthError::Unsafe("修复目标摘要无效".into()));
    };
    if sha1 != target.sha1 || target.bytes == 0 {
        return Err(HealthError::Unsafe("修复目标摘要或大小无效".into()));
    }
    if let Some(rest) = rel.strip_prefix("libraries/") {
        if rest.is_empty() || !super::files::allowed_library_url(&target.official_url, rest) {
            return Err(HealthError::Unsafe(format!(
                "依赖库 {} 的下载来源不是允许的官方 HTTPS 地址或与路径不匹配",
                sanitize_text(&rel, 120)
            )));
        }
        return Ok(());
    }
    if let Some(rest) = rel.strip_prefix("assets/objects/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 || parts[1] != sha1.as_str() || parts[0] != &sha1[..2] {
            return Err(HealthError::Unsafe(
                "资源对象目标路径与摘要不匹配".into(),
            ));
        }
        let expected = format!(
            "https://resources.download.minecraft.net/{}/{}",
            &sha1[..2],
            sha1
        );
        if target.official_url != expected {
            return Err(HealthError::Unsafe(
                "资源对象下载地址必须由合法哈希按规则生成".into(),
            ));
        }
        return Ok(());
    }
    if let Some(rest) = rel.strip_prefix("assets/indexes/") {
        if rest.contains('/') || !rest.ends_with(".json") {
            return Err(HealthError::Unsafe("资源索引目标路径无效".into()));
        }
        let id = &rest[..rest.len() - 5];
        crate::mc::modpack::missing::validate_segment(id)
            .map_err(|e| HealthError::Unsafe(format!("资源索引 ID 无效：{e}")))?;
        if !super::files::allowed_index_sha(&target.official_url, id, &sha1) {
            return Err(HealthError::Unsafe(
                "资源索引下载来源不是允许的官方 HTTPS 地址或与目标不匹配".into(),
            ));
        }
        return Ok(());
    }
    if let Some(rest) = rel.strip_prefix("versions/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 || !parts[1].ends_with(".jar") {
            return Err(HealthError::Unsafe("客户端 jar 目标路径无效".into()));
        }
        let name = &parts[1][..parts[1].len() - 4];
        if name != parts[0] {
            return Err(HealthError::Unsafe("客户端 jar 目标路径与版本不一致".into()));
        }
        crate::mc::modpack::missing::validate_segment(parts[0])
            .map_err(|e| HealthError::Unsafe(format!("版本目录名无效：{e}")))?;
        if !super::files::allowed_client_sha(&target.official_url, &sha1) {
            return Err(HealthError::Unsafe(
                "客户端 jar 下载来源不是允许的官方 HTTPS 地址".into(),
            ));
        }
        return Ok(());
    }
    Err(HealthError::Unsafe(format!(
        "{} 不属于允许自动修复的游戏文件类别",
        sanitize_text(&rel, 120)
    )))
}

struct Sources {
    mirror: Mirror,
    mirror_origin: Option<String>,
}

fn prepare_sources(
    targets: &[RepairTarget],
    options: &RepairOptions,
) -> Result<Sources, HealthError> {
    let mirror = Mirror::new(&options.mirror, &options.custom_mirror);
    let mirror_origin = mirror_origin(&mirror)?;
    for t in targets {
        validate_target_source(t)?;
        let official_origin = url_origin_https(&t.official_url)
            .ok_or_else(|| HealthError::Unsafe("官方下载地址无效".into()))?;
        let mapped = mirror.map(&t.official_url);
        let mapped_origin = url_origin_https(&mapped)
            .ok_or_else(|| HealthError::Unsafe("镜像映射后的下载地址无效".into()))?;
        if mapped != t.official_url {
            let Some(mo) = mirror_origin.as_deref() else {
                return Err(HealthError::Unsafe(
                    "镜像映射产生但镜像来源无效".into(),
                ));
            };
            if mapped_origin != mo {
                return Err(HealthError::Unsafe(
                    "镜像映射来源与配置的镜像主机不一致".into(),
                ));
            }
        } else if mapped_origin != official_origin {
            return Err(HealthError::Unsafe(
                "镜像映射来源与官方来源不一致".into(),
            ));
        }
    }
    Ok(Sources {
        mirror,
        mirror_origin,
    })
}

fn source_url_allowed(
    url: &str,
    official_url: &str,
    mirror_origin: Option<&str>,
) -> bool {
    let Some(official_origin) = url_origin_https(official_url) else {
        return false;
    };
    let Some(origin) = url_origin_https(url) else {
        return false;
    };
    origin == official_origin || mirror_origin == Some(origin.as_str())
}

// Atomic create + identity-bearing handle. A create_dir followed by reopening
// can adopt another directory that replaced ours before the first open.
#[cfg(windows)]
fn create_locked_directory(parent: &fs::File, path: &Path) -> std::io::Result<(fs::File, (u64, u64), PathBuf)> {
    use std::os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle}};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT};
    use windows_sys::Win32::Foundation::{HANDLE, RtlNtStatusToDosError, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows_sys::Win32::System::IO::{IO_STATUS_BLOCK, IO_STATUS_BLOCK_0};
    let name = path.file_name().ok_or_else(|| std::io::Error::other("missing directory name"))?;
    crate::mc::modpack::missing::validate_segment(name.to_str().ok_or_else(|| std::io::Error::other("invalid directory name"))?)
        .map_err(std::io::Error::other)?;
    let mut wide: Vec<u16> = name.encode_wide().collect();
    let len = u16::try_from(wide.len().checked_mul(2).ok_or_else(|| std::io::Error::other("directory name overflow"))?)
        .map_err(std::io::Error::other)?;
    let unicode = UNICODE_STRING { Length: len, MaximumLength: len, Buffer: wide.as_mut_ptr() };
    let attrs = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle() as HANDLE,
        ObjectName: &unicode,
        Attributes: 0x40, // OBJ_CASE_INSENSITIVE, consistent with the launcher's paths.
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut raw: HANDLE = std::ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK { Anonymous: IO_STATUS_BLOCK_0 { Status: 0 }, Information: 0 };
    // FILE_CREATE never opens an existing entry; no DELETE sharing. The root is
    // the already pinned parent, with one validated component as the name.
    let status = unsafe { NtCreateFile(
        &mut raw, FILE_GENERIC_READ, &attrs, &mut status_block, std::ptr::null(),
        FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_CREATE,
        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        std::ptr::null(), 0,
    ) };
    if status < 0 {
        return Err(std::io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32));
    }
    if raw.is_null() { return Err(std::io::Error::other("no new directory handle")); }
    // SAFETY: successful NT create returned an owned, synchronous file handle.
    let handle = unsafe { fs::File::from_raw_handle(raw as _) };
    let metadata = handle.metadata()?;
    if !metadata.is_dir() || cloning::is_reparse(&metadata) || status_block.Information != 2 {
        return Err(std::io::Error::other("unverified new directory"));
    }
    let id = cloning::directory_id(&handle)?;
    let (probe, probe_id, canonical) = cloning::open_plain_dir_locked(path, "new directory")
        .map_err(|e| std::io::Error::other(dir_err_message(e)))?;
    if probe_id != id {
        return Err(std::io::Error::other("directory identity changed"));
    }
    drop(probe);
    Ok((handle, id, canonical))
}

#[cfg(not(windows))]
fn create_locked_directory(_parent: &fs::File, _path: &Path) -> std::io::Result<(fs::File, (u64, u64), PathBuf)> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "safe directory creation unavailable"))
}

fn create_stage(
    snap: &PlanSnapshot,
) -> Result<(StagingGuard, PathBuf, PathBuf, fs::File), HealthError> {
    let (root, id, canon) = cloning::open_plain_dir_locked(&snap.root_path, "游戏根目录")
        .map_err(|e| HealthError::Failed(dir_err_message(e)))?;
    if id != snap.root_id || !same_path(&canon, &snap.root_canonical) {
        return Err(HealthError::Changed("游戏根目录身份已变化".into()));
    }
    for _ in 0..32 {
        let name = format!(".glaze-health-{}", uuid::Uuid::new_v4().simple());
        let path = snap.root_path.join(&name);
        let (handle, id, canonical) = match create_locked_directory(&root, &path) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(HealthError::Failed(format!("创建或核验暂存目录失败（未清理不确定路径）：{e}"))),
        };
        let expected_canonical = cloning::canonical_child(&snap.root_canonical, &name);
        if !same_path(&canonical, &expected_canonical) || canonical.starts_with(&snap.versions_canonical) {
            // Do not remove an unverified path even if it happens to be empty.
            return Err(HealthError::Failed("暂存目录路径异常，已保留以供检查".into()));
        }
        let guard = StagingGuard::new(path.clone(), canonical.clone(), id);
        return Ok((guard, path, canonical, handle));
    }
    Err(HealthError::Failed("无法创建唯一的暂存目录".into()))
}

#[cfg(windows)]
fn create_stage_file(path: &Path) -> Result<(fs::File, FileId), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    let mut options = fs::OpenOptions::new();
    options.create_new(true);
    options.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE);
    options.share_mode(FILE_SHARE_READ);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options
        .open(path)
        .map_err(|e| format!("{e}"))?;
    let meta = file.metadata().map_err(|e| format!("{e}"))?;
    if cloning::is_reparse(&meta) || !meta.is_file() {
        return Err("新建暂存文件不是普通文件".into());
    }
    let (id, links) = cloning::file_identity_links(&file).map_err(|e| format!("{e}"))?;
    if links != 1 {
        return Err("新建暂存文件链接数异常".into());
    }
    Ok((file, id))
}

#[cfg(not(windows))]
fn create_stage_file(_path: &Path) -> Result<(fs::File, FileId), String> {
    Err("当前平台不支持安全暂存文件创建".into())
}

#[cfg(windows)]
fn open_readonly_locked(path: &Path, what: &str) -> Result<(fs::File, u64), PlainErr> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(PlainErr::Missing(format!(
                "找不到{what}：{}",
                path.display()
            )))
        }
        Err(e) => return Err(PlainErr::Other(format!("检查{what}失败：{e}"))),
    };
    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
        return Err(PlainErr::Link(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(PlainErr::Other(format!("{what} {} 不是普通文件", path.display())));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    options.share_mode(FILE_SHARE_READ);
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(PlainErr::Missing(format!(
                "找不到{what}：{}",
                path.display()
            )))
        }
        Err(e) => return Err(PlainErr::Other(format!("打开{what}失败：{e}"))),
    };
    let meta2 = file
        .metadata()
        .map_err(|e| PlainErr::Other(format!("检查{what}失败：{e}")))?;
    if cloning::is_reparse(&meta2) || !meta2.is_file() {
        return Err(PlainErr::Link(format!(
            "{what} {} 不是普通文件或重解析点，已拒绝",
            path.display()
        )));
    }
    Ok((file, meta2.len()))
}

#[cfg(not(windows))]
fn open_readonly_locked(path: &Path, what: &str) -> Result<(fs::File, u64), PlainErr> {
    cloning::open_plain_file(path, what).map_err(|e| match e {
        cloning::FsErr::Cancelled => PlainErr::Cancelled,
        cloning::FsErr::Link(m) => PlainErr::Link(m),
        cloning::FsErr::Missing(m) => PlainErr::Missing(m),
        cloning::FsErr::Other(m) => PlainErr::Other(m),
    })
}

fn digest_handle_sha1(
    file: &mut fs::File,
    what: &str,
    prog: &Progress,
) -> Result<(u64, String, FileId, u32), PlainErr> {
    use std::io::{Read, Seek, SeekFrom};
    if prog.cancelled() {
        return Err(PlainErr::Cancelled);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| PlainErr::Other(format!("定位{what}失败：{e}")))?;
    let mut hasher = Sha1::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if prog.cancelled() {
            return Err(PlainErr::Cancelled);
        }
        let n = file
            .read(&mut chunk)
            .map_err(|e| PlainErr::Other(format!("读取{what}失败：{e}")))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| PlainErr::Other(format!("{what}大小溢出")))?;
        hasher.update(&chunk[..n]);
    }
    let (id, links) = cloning::file_identity_links(file)
        .map_err(|e| PlainErr::Other(format!("读取{what}身份失败：{e}")))?;
    Ok((total, format!("{:x}", hasher.finalize()), id, links))
}

fn digest_stage_file(
    file: &Option<Arc<Mutex<fs::File>>>,
    what: &str,
    prog: &Progress,
) -> Result<(u64, String, FileId, u32), PlainErr> {
    let Some(arc) = file else {
        return Err(PlainErr::Missing(format!("{what}保护句柄缺失")));
    };
    let mut guard = arc
        .lock()
        .map_err(|_| PlainErr::Other(format!("{what}句柄锁失效")))?;
    digest_handle_sha1(&mut guard, what, prog)
}

// ---------------------------------------------------------------------------
// 发布与清理
// ---------------------------------------------------------------------------

fn verify_stage_root(
    guard: &StagingGuard,
    stage_handle: Option<&fs::File>,
    prog: &Progress,
) -> Result<(), String> {
    if prog.cancelled() {
        return Err("已取消".into());
    }
    let Some(expected) = guard.owned.root else {
        return Err("暂存目录身份缺失".into());
    };
    let Some(handle) = stage_handle else {
        return Err("暂存目录保护句柄缺失".into());
    };
    let held_id = cloning::directory_id(handle)
        .map_err(|e| format!("读取暂存目录句柄身份失败：{e}"))?;
    if held_id != expected {
        return Err("暂存目录句柄身份已变化，已停止发布".into());
    }
    let (probe, id, canonical) = cloning::open_plain_dir_locked(&guard.path, "暂存目录")
        .map_err(|e| match e {
            DirErr::Link(m) | DirErr::Gone(m) | DirErr::Other(m) => m,
        })?;
    drop(probe);
    if id != expected || !same_path(&canonical, &guard.canonical) {
        return Err("暂存目录身份已变化，已停止发布".into());
    }
    Ok(())
}

fn prepare_target_parents(
    snap: &PlanSnapshot,
    parents: &[ParentDirSnap],
    state: &mut PublishState,
) -> Result<Vec<fs::File>, PublishErr> {
    let mut current = snap.root_path.clone();
    let mut held: Vec<fs::File> = Vec::new();
    for parent in parents {
        let seg = parent
            .prefix
            .rsplit('/')
            .next()
            .ok_or_else(|| PublishErr::Stop("父目录记录异常".into()))?;
        current.push(seg);
        let expected_canonical = cloning::canonical_child(&snap.root_canonical, &parent.prefix);
        match parent.id {
            Some(expected_id) => {
                match fs::symlink_metadata(&current) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(PublishErr::Stop(format!(
                            "父目录 {} 已消失",
                            parent.prefix
                        )));
                    }
                    Err(e) => {
                        return Err(PublishErr::Stop(format!(
                            "检查父目录 {} 失败：{e}",
                            parent.prefix
                        )));
                    }
                    Ok(meta) => {
                        if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                            return Err(PublishErr::Stop(format!(
                                "父目录 {} 被替换为链接或联接点",
                                parent.prefix
                            )));
                        }
                        if !meta.is_dir() {
                            return Err(PublishErr::Stop(format!(
                                "父目录 {} 不再是目录",
                                parent.prefix
                            )));
                        }
                    }
                }
                let (handle, id, canonical) =
                    match cloning::open_plain_dir_locked(&current, "目标父目录") {
                        Ok(v) => v,
                        Err(e) => {
                            return Err(PublishErr::Stop(format!(
                                "父目录 {} 无法安全打开：{}",
                                parent.prefix,
                                dir_err_message(e)
                            )));
                        }
                    };
                if id != expected_id || !same_path(&canonical, &expected_canonical) {
                    return Err(PublishErr::Stop(format!(
                        "父目录 {} 身份或解析路径已变化，已停止发布",
                        parent.prefix
                    )));
                }
                held.push(handle);
            }
            None => {
                if let Some(entry) = state.created_dirs.get(&parent.prefix) {
                    // 本批次自建的缺失父链：身份必须与创建时一致，可在后续选中项间共用。
                    let held_id = cloning::directory_id(&entry.handle).map_err(|e| {
                        PublishErr::Stop(format!(
                            "读取新建父目录 {} 句柄身份失败：{e}",
                            parent.prefix
                        ))
                    })?;
                    if held_id != entry.id || !same_path(&entry.canonical, &expected_canonical) {
                        return Err(PublishErr::Stop(format!(
                            "本批次新建父目录 {} 身份异常，已停止发布",
                            parent.prefix
                        )));
                    }
                    match fs::symlink_metadata(&current) {
                        Ok(meta) => {
                            if cloning::is_reparse(&meta)
                                || meta.file_type().is_symlink()
                                || !meta.is_dir()
                            {
                                return Err(PublishErr::Stop(format!(
                                    "本批次新建父目录 {} 被替换为链接或非目录",
                                    parent.prefix
                                )));
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            return Err(PublishErr::Stop(format!(
                                "本批次新建父目录 {} 已消失",
                                parent.prefix
                            )));
                        }
                        Err(e) => {
                            return Err(PublishErr::Stop(format!(
                                "检查父目录 {} 失败：{e}",
                                parent.prefix
                            )));
                        }
                    }
                    let (probe, probe_id, probe_canonical) =
                        match cloning::open_plain_dir_locked(&current, "目标父目录") {
                            Ok(v) => v,
                            Err(e) => {
                                return Err(PublishErr::Stop(format!(
                                    "本批次新建父目录 {} 无法安全打开：{}",
                                    parent.prefix,
                                    dir_err_message(e)
                                )));
                            }
                        };
                    drop(probe);
                    if probe_id != entry.id
                        || !same_path(&probe_canonical, &entry.canonical)
                        || !same_path(&probe_canonical, &expected_canonical)
                    {
                        return Err(PublishErr::Stop(format!(
                            "本批次新建父目录 {} 路径被替换，已停止发布",
                            parent.prefix
                        )));
                    }
                } else {
                    match fs::symlink_metadata(&current) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Ok(meta) => {
                            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                                return Err(PublishErr::Stop(format!(
                                    "原本缺失的父目录 {} 被外部创建为链接",
                                    parent.prefix
                                )));
                            }
                            return Err(PublishErr::Stop(format!(
                                "原本缺失的父目录 {} 已被外部创建",
                                parent.prefix
                            )));
                        }
                        Err(e) => {
                            return Err(PublishErr::Stop(format!(
                                "检查父目录 {} 失败：{e}",
                                parent.prefix
                            )));
                        }
                    }
                    let parent_path = current.parent().ok_or_else(|| PublishErr::Stop("目标父路径缺失".into()))?;
                    let (parent_handle, _, parent_canonical) = cloning::open_plain_dir_locked(parent_path, "目标上级目录")
                        .map_err(|e| PublishErr::Stop(dir_err_message(e)))?;
                    if !expected_canonical.parent().is_some_and(|p| same_path(p, &parent_canonical)) {
                        return Err(PublishErr::Stop("目标上级路径解析异常".into()));
                    }
                    let (handle, id, canonical) = create_locked_directory(&parent_handle, &current)
                        .map_err(|e| PublishErr::Stop(format!("创建或核验父目录 {} 失败：{e}", parent.prefix)))?;
                    if !same_path(&canonical, &expected_canonical) {
                        return Err(PublishErr::Stop(format!(
                            "新建父目录 {} 解析路径异常",
                            parent.prefix
                        )));
                    }
                    state.created_dirs.insert(
                        parent.prefix.clone(),
                        CreatedDir {
                            id,
                            canonical,
                            handle,
                        },
                    );
                }
            }
        }
    }
    Ok(held)
}

#[allow(clippy::too_many_arguments)]
fn publish_one(
    snap: &PlanSnapshot,
    version: &str,
    isolated: bool,
    prepared: &mut Prepared,
    guard: &StagingGuard,
    stage_handle: Option<&fs::File>,
    state: &mut PublishState,
    prog: &Progress,
) -> Result<(), PublishErr> {
    let target = &prepared.target;
    let _pins = verify_roots(snap, version, isolated).map_err(|e| {
        PublishErr::Stop(format!("复核目录身份失败：{}", health_error_text(&e)))
    })?;
    let parent_handles = prepare_target_parents(snap, &target.parents, state)?;
    if prog.cancelled() {
        return Err(PublishErr::Stop("已取消".into()));
    }

    let target_abs = join_rel(&snap.root_path, &target.rel);
    match fs::symlink_metadata(&target_abs) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(meta) => {
            if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                return Err(PublishErr::Stop(format!(
                    "目标路径 {} 被替换为链接或重解析点",
                    target.rel
                )));
            }
            return Err(PublishErr::Continue(format!(
                "目标 {} 已被外部补齐，拒绝覆盖",
                target.rel
            )));
        }
        Err(e) => {
            return Err(PublishErr::Continue(format!(
                "检查目标 {} 失败：{e}",
                target.rel
            )))
        }
    }
    if prog.cancelled() {
        return Err(PublishErr::Stop("已取消".into()));
    }
    verify_stage_root(guard, stage_handle, prog).map_err(PublishErr::Stop)?;

    let expected_id = prepared
        .stage_id
        .ok_or_else(|| PublishErr::Continue("暂存文件身份缺失".into()))?;
    let Some(arc) = prepared.file.clone() else {
        return Err(PublishErr::Continue("暂存文件保护句柄缺失".into()));
    };
    let rename_result = {
        let mut file = arc
            .lock()
            .map_err(|_| PublishErr::Continue("暂存文件句柄锁失效".into()))?;
        // 发布前对同一持有句柄重新哈希
        match digest_handle_sha1(&mut file, "暂存文件", prog) {
            Ok((len, sha, id, links)) => {
                if links != 1
                    || id != expected_id
                    || len != target.bytes
                    || !sha.eq_ignore_ascii_case(&target.sha1)
                {
                    return Err(PublishErr::Continue(
                        "暂存文件在发布前发生变化，已拒绝发布".into(),
                    ));
                }
            }
            Err(PlainErr::Cancelled) => return Err(PublishErr::Stop("已取消".into())),
            Err(e) => {
                let reason = match e {
                    PlainErr::Link(m)
                    | PlainErr::Missing(m)
                    | PlainErr::TooLarge(m)
                    | PlainErr::Other(m) => m,
                    PlainErr::Cancelled => unreachable!(),
                };
                return Err(PublishErr::Continue(format!(
                    "发布前复核暂存文件失败：{}",
                    sanitize_text(&reason, 160)
                )));
            }
        }
        if prog.cancelled() {
            return Err(PublishErr::Stop("已取消".into()));
        }
        #[cfg(test)]
        run_before_publish_hook();
        // The full staged payload has now been hashed. Revalidate and keep
        // parent and declaration handles through the actual publication.
        let _basis_pins = verify_metadata_basis_with_repaired(snap, prog, &state.repaired)
            .map_err(|e| PublishErr::Stop(health_error_text(&e)))?;
        if prog.cancelled() { return Err(PublishErr::Stop("已取消".into())); }
        // 句柄级无覆盖重命名：不再按路径重新打开暂存文件，避免 TOCTOU。
        rename_handle_noreplace(&file, &target_abs)
    };
    let _parent_handles = parent_handles;
    match rename_result {
        Ok(()) => {
            // 校验实际发布身份与创建时一致
            match cloning::open_plain_file(&target_abs, "发布目标") {
                Ok((check, _len)) => match cloning::file_identity_links(&check) {
                    Ok((id, links)) if id == expected_id && links == 1 => {}
                    _ => {
                        return Err(PublishErr::Continue(
                            "发布后的目标身份校验失败".into(),
                        ));
                    }
                },
                Err(_) => {
                    return Err(PublishErr::Continue(
                        "发布后无法校验目标身份".into(),
                    ));
                }
            }
            prepared.file = None;
            Ok(())
        }
        Err(e) => {
            let target_exists = fs::symlink_metadata(&target_abs).is_ok();
            let raw = e.raw_os_error();
            let already = target_exists
                || e.kind() == std::io::ErrorKind::AlreadyExists
                || matches!(raw, Some(80) | Some(183));
            if already {
                Err(PublishErr::Continue(format!(
                    "目标 {} 已被外部补齐，拒绝覆盖",
                    target.rel
                )))
            } else {
                Err(PublishErr::Continue(format!(
                    "发布 {} 失败：{e}",
                    target.rel
                )))
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn rename_handle_noreplace(file: &fs::File, target_abs: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    let mut wide: Vec<u16> = target_abs.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "目标路径无效",
        ));
    }
    wide.push(0);
    let name_bytes = (wide.len() - 1) * 2;
    let ptr_size = std::mem::size_of::<usize>();
    let root_off = 4_usize.div_ceil(ptr_size) * ptr_size;
    let len_off = root_off + ptr_size;
    let name_off = len_off + 4;
    let total = name_off + wide.len() * 2;
    let mut buf = vec![0u8; total];
    // Flags/ReplaceIfExists = 0：目标已存在时重命名必须失败，绝不覆盖。
    buf[len_off..len_off + 4].copy_from_slice(&(name_bytes as u32).to_le_bytes());
    for (i, &w) in wide.iter().enumerate() {
        let pos = name_off + i * 2;
        buf[pos..pos + 2].copy_from_slice(&w.to_le_bytes());
    }
    // SAFETY: buf 长度覆盖完整 FILE_RENAME_INFO 与宽字符文件名，句柄由调用方持有。
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            3,
            buf.as_ptr() as *const core::ffi::c_void,
            total as u32,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn rename_handle_noreplace(_file: &fs::File, _target_abs: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持句柄级安全重命名",
    ))
}

#[cfg(windows)]
fn cleanup_stage(guard: &mut StagingGuard) -> Option<PathBuf> {
    // 只按 create_new 时登记的身份清理自有条目；未知条目会让清理停下并报告残留。
    guard.cleanup_owned()
}

#[cfg(not(windows))]
fn cleanup_stage(guard: &mut StagingGuard) -> Option<PathBuf> {
    guard.armed = false;
    Some(guard.path.clone())
}

#[cfg(test)]
type PublishHook = Box<dyn FnMut(usize)>;

#[cfg(test)]
thread_local! {
    pub(super) static PUBLISH_HOOK: std::cell::RefCell<Option<PublishHook>> =
        std::cell::RefCell::new(None);
    pub(super) static BEFORE_PUBLISH_HOOK: std::cell::RefCell<Option<PublishHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_before_publish_hook() {
    BEFORE_PUBLISH_HOOK.with(|h| { if let Some(f) = h.borrow_mut().as_mut() { f(0); } });
}

#[cfg(test)]
fn run_publish_hook(count: usize) {
    PUBLISH_HOOK.with(|h| {
        let mut borrowed = h.borrow_mut();
        if let Some(f) = borrowed.as_mut() {
            f(count);
        }
    });
}
