//! G07：批量更新与可回滚事务。
//!
//! `preview` 只读核对来源、依赖、锁、目录身份与全量快照，生成一次性计划；
//! `apply` 在同卷独立事务目录内暂存下载、校验、落盘清单后才逐项移动原件。
//! 失败或取消时逆序恢复原件，成功记录保留最近一份供重启后 `undo` 使用；
//! `recover` 只处理当前实例的未完成批次，绝不触碰其他实例。

use super::rename_without_overwrite;
use super::updates;
use super::ModEntry;
use crate::mc::dependencies::{self, ModFile, Plan as DepPlan};
use crate::mc::resource_file::{Plan as FilePlan, Spec};
use crate::{modrinth, net, report};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};

const SCHEMA: u32 = 1;
const BATCH_DIR: &str = "mod-batches";
const MANIFEST: &str = "manifest.json";
const BACKUP_DIR: &str = "backup";
const STAGE_DIR: &str = "stage";
const REJECTED_DIR: &str = "rejected";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub instance_dir: PathBuf,
    pub mods_dir: PathBuf,
    pub mc: String,
    pub loader: String,
}

#[derive(Clone, Debug)]
pub struct Pick {
    pub path: PathBuf,
    pub project_id: String,
    pub version_id: String,
    pub lock_key: String,
}

pub struct Preview {
    pub added: Vec<String>,
    pub replaced: Vec<String>,
    pub conflicts: Vec<String>,
    pub plan: Option<BatchPlan>,
}

pub struct BatchPlan {
    target: Target,
    mc: String,
    loader: String,
    identity_instance: DirIdentity,
    identity_mods: DirIdentity,
    instance_key: String,
    mods_key: String,
    locks: updates::Locks,
    lock_raw: Option<String>,
    snapshot: BatchSnapshot,
    dep_plan: DepPlan,
    adds: Vec<AddPlan>,
    replaces: Vec<ReplacePlan>,
    tx_id: String,
}

struct AddPlan {
    project_id: String,
    version_id: String,
    dest_name: String,
    spec: Spec,
    url: String,
    staged: String,
}

struct ReplacePlan {
    #[allow(dead_code)]
    project_id: String,
    version_id: String,
    #[allow(dead_code)]
    lock_key: String,
    old_name: String,
    old_sha1: String,
    old_size: u64,
    old_spec: Spec,
    dest_name: String,
    new_spec: Spec,
    url: String,
    staged: String,
}

// ---------------------------------------------------------------- 网络来源

pub(crate) type BoxFut<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, String>> + 'a>>;

pub(crate) trait Source {
    fn lookup<'a>(
        &'a self,
        ua: &'a str,
        hashes: &'a [String],
    ) -> BoxFut<'a, HashMap<String, modrinth::Version>>;

    fn version_list<'a>(
        &'a self,
        ua: &'a str,
        project: &'a str,
        mc: &'a str,
        loader: &'a str,
    ) -> BoxFut<'a, Vec<modrinth::Version>>;

    fn dep_versions<'a>(
        &'a self,
        ua: &'a str,
        project: &'a str,
        mc: &'a str,
        loader: &'a str,
    ) -> BoxFut<'a, Vec<ModFile>>;

    fn ensure_url<'a>(&'a self, file: &'a mut ModFile) -> BoxFut<'a, ()>;

    fn download<'a>(
        &'a self,
        tasks: Vec<net::DlTask>,
        prog: &'a net::Progress,
        emitter: &'a report::Emitter,
    ) -> BoxFut<'a, ()>;
}

struct LiveSource;

impl Source for LiveSource {
    fn lookup<'a>(
        &'a self,
        ua: &'a str,
        hashes: &'a [String],
    ) -> BoxFut<'a, HashMap<String, modrinth::Version>> {
        Box::pin(async move { crate::mc::export::lookup_batch(hashes, ua).await })
    }

    fn version_list<'a>(
        &'a self,
        ua: &'a str,
        project: &'a str,
        mc: &'a str,
        loader: &'a str,
    ) -> BoxFut<'a, Vec<modrinth::Version>> {
        Box::pin(async move { crate::modrinth::version_list(ua, project, mc, loader, 0).await })
    }

    fn dep_versions<'a>(
        &'a self,
        ua: &'a str,
        project: &'a str,
        mc: &'a str,
        loader: &'a str,
    ) -> BoxFut<'a, Vec<ModFile>> {
        Box::pin(async move { dependencies::versions(false, ua, project, mc, loader).await })
    }

    fn ensure_url<'a>(&'a self, file: &'a mut ModFile) -> BoxFut<'a, ()> {
        Box::pin(async move { dependencies::ensure_url(file).await })
    }

    fn download<'a>(
        &'a self,
        tasks: Vec<net::DlTask>,
        prog: &'a net::Progress,
        emitter: &'a report::Emitter,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let threads = (crate::settings::Settings::load().download_threads as usize).max(1);
            net::download_all(Some(emitter.clone()), tasks, prog, threads).await
        })
    }
}

// ---------------------------------------------------------------- 公开入口

pub async fn preview(
    target: Target,
    picks: Vec<Pick>,
    ua: &str,
    prog: &net::Progress,
) -> Result<Preview, String> {
    preview_core(&LiveSource, target, picks, ua, prog).await
}

pub async fn apply(
    plan: BatchPlan,
    prog: &net::Progress,
    emitter: &report::Emitter,
) -> Result<(), String> {
    apply_core(&LiveSource, plan, prog, emitter).await
}

pub fn can_undo(target: &Target) -> Result<bool, String> {
    check_instance_dir(&target.instance_dir)?;
    let Some(batches) = open_batches_dir(&target.instance_dir, false)? else {
        return Ok(false);
    };
    let dirs = list_tx_dirs(&batches)?;
    if !dirs.iter().any(|d| tx_dir_name(d).is_some()) {
        return Ok(false);
    }
    let checked = validate_target(target)?;
    let Some((_, manifest)) = latest_manifest(&checked, &batches)? else {
        return Ok(false);
    };
    Ok(matches!(
        manifest.status.as_str(),
        "committed" | "undoing" | "undo_failed"
    ))
}

pub fn undo(target: &Target) -> Result<(), String> {
    let checked = validate_target(target)?;
    let _guard = ActiveGuard::acquire(&checked)?;
    let Some(batches) = open_batches_dir(&target.instance_dir, false)? else {
        return Err("没有可撤销的批量更新".into());
    };
    let Some((tx_dir, mut manifest)) = latest_manifest(&checked, &batches)? else {
        return Err("没有可撤销的批量更新".into());
    };
    if !matches!(
        manifest.status.as_str(),
        "committed" | "undoing" | "undo_failed"
    ) {
        return Err("存在未完成的批量操作，请先恢复".into());
    }
    check_tx_links(&tx_dir)?;
    verify_undo_locks(&target.instance_dir, &manifest)?;

    let backup_dir = tx_dir.join(BACKUP_DIR);
    let rejected_dir = tx_dir.join(REJECTED_DIR);
    if manifest.status == "committed" {
        let current = snapshot_vec(&batch_snapshot(&target.mods_dir)?);
        if current != manifest.after {
            return Err("更新后 mods 目录有外部改动，无法撤销".into());
        }
        for item in &manifest.items {
            match item {
                Item::Replace {
                    old_name,
                    old_sha1,
                    old_size,
                    old_sha512,
                    new_name,
                    new_sha1,
                    new_size,
                    new_sha512,
                    ..
                } => {
                    let backup = backup_dir.join(old_name);
                    if !path_exists_file(&backup, "原件备份")?
                        || !file_matches(&backup, old_sha1, *old_size, old_sha512.as_deref())?
                    {
                        return Err(format!(
                            "原件备份 {} 缺失或摘要不符，无法撤销",
                            backup.display()
                        ));
                    }
                    let current = target.mods_dir.join(new_name);
                    if !path_exists_file(&current, "当前文件")?
                        || !file_matches(
                            &current,
                            new_sha1,
                            *new_size,
                            new_sha512.as_deref(),
                        )?
                    {
                        return Err(format!(
                            "{} 已被外部修改，无法撤销",
                            current.display()
                        ));
                    }
                    if old_name != new_name && fs::symlink_metadata(target.mods_dir.join(old_name)).is_ok() {
                        return Err(format!(
                            "原文件位置 {} 已被占用，无法撤销",
                            target.mods_dir.join(old_name).display()
                        ));
                    }
                }
                Item::Added {
                    name,
                    sha1,
                    size,
                    sha512,
                    ..
                } => {
                    let current = target.mods_dir.join(name);
                    if !path_exists_file(&current, "新增文件")?
                        || !file_matches(&current, sha1, *size, sha512.as_deref())?
                    {
                        return Err(format!(
                            "{} 已被外部修改，无法撤销",
                            current.display()
                        ));
                    }
                }
            }
        }
        manifest.status = "undoing".into();
        save_manifest(&tx_dir, &manifest)?;
    } else {
        manifest.status = "undoing".into();
        save_manifest(&tx_dir, &manifest)?;
    }

    let restore = restore_items(&mut manifest, &tx_dir, &target.mods_dir, &backup_dir, &rejected_dir);
    match restore {
        Ok(()) => {
            manifest.status = "undone".into();
            let _ = save_manifest(&tx_dir, &manifest);
            if let Err(e) = fs::remove_dir_all(&tx_dir) {
                crate::log_warn!("撤销完成但清理事务目录失败 {}：{e}", tx_dir.display());
            }
            Ok(())
        }
        Err(e) => {
            manifest.status = "undo_failed".into();
            let _ = save_manifest(&tx_dir, &manifest);
            Err(format!(
                "撤销失败：{e}；原件备份与事务清单保留在 {}",
                tx_dir.display()
            ))
        }
    }
}

pub fn recover(target: &Target) -> Result<(), String> {
    check_instance_dir(&target.instance_dir)?;
    let Some(batches) = open_batches_dir(&target.instance_dir, false)? else {
        return Ok(());
    };
    let dirs = list_tx_dirs(&batches)?;
    if !dirs.iter().any(|d| tx_dir_name(d).is_some()) {
        return Ok(());
    }
    let checked = validate_target(target)?;
    let _guard = ActiveGuard::acquire(&checked)?;
    let instance_key = checked.identity_instance.canonical.to_string_lossy().into_owned();
    let mods_key = checked.identity_mods.canonical.to_string_lossy().into_owned();
    let mut errors: Vec<String> = Vec::new();
    for dir in dirs {
        let Some(dir_name) = tx_dir_name(&dir) else {
            continue;
        };
        let manifest_path = dir.join(MANIFEST);
        match fs::symlink_metadata(&manifest_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Err(e) = cleanup_own_orphan(&dir, &dir_name) {
                    errors.push(e);
                }
                continue;
            }
            Err(e) => {
                errors.push(format!("检查事务清单失败 {}：{e}", manifest_path.display()));
                continue;
            }
            Ok(meta) => {
                if is_link(&meta) || !meta.is_file() {
                    errors.push(format!("事务清单不是普通文件：{}", manifest_path.display()));
                    continue;
                }
            }
        }
        let mut manifest = match load_manifest(&dir) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}：{e}", dir.display()));
                continue;
            }
        };
        if manifest.tx_id != dir_name {
            continue;
        }
        if manifest.instance != instance_key || manifest.mods_dir != mods_key {
            continue;
        }
        if let Err(e) = check_tx_links(&dir) {
            errors.push(e);
            continue;
        }
        let backup_dir = dir.join(BACKUP_DIR);
        let rejected_dir = dir.join(REJECTED_DIR);
        match manifest.status.as_str() {
            "committed" => continue,
            "prepared" | "applying" | "rolling_back" | "rollback_failed" | "undoing"
            | "undo_failed" => {
                let restoring_undo =
                    matches!(manifest.status.as_str(), "undoing" | "undo_failed");
                if restoring_undo {
                    if let Err(e) = verify_undo_locks(&target.instance_dir, &manifest) {
                        errors.push(format!(
                            "{}：{e}；原件备份与事务清单保留在 {}",
                            dir_name,
                            dir.display()
                        ));
                        continue;
                    }
                }
                match restore_items(
                    &mut manifest,
                    &dir,
                    &target.mods_dir,
                    &backup_dir,
                    &rejected_dir,
                ) {
                    Ok(()) => {
                        manifest.status = if restoring_undo {
                            "undone".into()
                        } else {
                            "rolled_back".into()
                        };
                        let _ = save_manifest(&dir, &manifest);
                        if let Err(e) = fs::remove_dir_all(&dir) {
                            errors.push(format!(
                                "清理事务目录失败 {}：{e}",
                                dir.display()
                            ));
                        }
                    }
                    Err(e) => {
                        manifest.status = if restoring_undo {
                            "undo_failed".into()
                        } else {
                            "rollback_failed".into()
                        };
                        let _ = save_manifest(&dir, &manifest);
                        errors.push(format!(
                            "恢复失败：{e}；原件备份与事务清单保留在 {}",
                            dir.display()
                        ));
                    }
                }
            }
            "rolled_back" | "undone" => {
                let _ = fs::remove_dir_all(&dir);
            }
            other => errors.push(format!("{}：未知事务状态 {other}", dir.display())),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

// ---------------------------------------------------------------- 预览核心

struct CheckedPick {
    project_id: String,
    version_id: String,
    lock_key: String,
    path: PathBuf,
    old_name: String,
    old_sha1: String,
    old_size: u64,
    old_spec: Spec,
    installed: updates::Installed,
}

struct ReadyPick {
    project_id: String,
    version_id: String,
    lock_key: String,
    old_name: String,
    old_sha1: String,
    old_size: u64,
    old_spec: Spec,
    dest_name: String,
    new_spec: Spec,
    root_mod: ModFile,
}

pub(crate) async fn preview_core(
    source: &dyn Source,
    target: Target,
    picks: Vec<Pick>,
    ua: &str,
    prog: &net::Progress,
) -> Result<Preview, String> {
    prog.ensure_not_cancelled()?;
    let checked_target = validate_target(&target)?;
    if is_active(&checked_target) {
        return Err("有正在进行的批量操作，请稍后再试".into());
    }
    let mc = target.mc.trim().to_string();
    let loader = target.loader.trim().to_ascii_lowercase();
    if mc.is_empty() || loader.is_empty() {
        return Err("缺少 Minecraft 版本或加载器，无法检查更新".into());
    }
    if !matches!(loader.as_str(), "fabric" | "quilt" | "forge" | "neoforge") {
        return Err(format!("不支持的加载器：{}", target.loader.trim()));
    }
    let mut target = target;
    target.mc = mc.clone();
    target.loader = loader.clone();
    let instance_key = checked_target
        .identity_instance
        .canonical
        .to_string_lossy()
        .into_owned();
    let mods_key = checked_target
        .identity_mods
        .canonical
        .to_string_lossy()
        .into_owned();
    if has_incomplete(
        &target.instance_dir,
        &instance_key,
        &mods_key,
    )? {
        return Err("存在未完成的批量操作，请先恢复".into());
    }

    let (locks, raw_bytes) = updates::lock_snapshot(&target.instance_dir)?;
    let lock_raw = match raw_bytes {
        Some(bytes) => Some(
            String::from_utf8(bytes).map_err(|_| "锁定文件编码无效".to_string())?,
        ),
        None => None,
    };
    let snapshot = batch_snapshot(&target.mods_dir)?;
    if picks.is_empty() {
        return Ok(Preview {
            added: Vec::new(),
            replaced: Vec::new(),
            conflicts: vec!["未选择要更新的 Mod".into()],
            plan: None,
        });
    }

    let mods_dir = target.mods_dir.clone();
    let mut conflicts: Vec<String> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut seen_projects: HashSet<String> = HashSet::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_dests: HashSet<String> = HashSet::new();
    let mut parsed: Vec<ParsedPick> = Vec::new();
    for pick in picks {
        let project_id = pick.project_id.trim().to_string();
        let version_id = pick.version_id.trim().to_string();
        let lock_key = pick.lock_key.trim().to_string();
        if project_id.is_empty() || version_id.is_empty() || lock_key.is_empty() {
            conflicts.push(format!(
                "选择项 {} 缺少项目、版本或锁定标识",
                pick.path.display()
            ));
            continue;
        }
        let Some(fname) = pick
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            conflicts.push(format!("无法读取文件名：{}", pick.path.display()));
            continue;
        };
        if pick.path.parent() != Some(mods_dir.as_path()) {
            conflicts.push(format!("文件位置越界：{}", pick.path.display()));
            continue;
        }
        if !safe_name(&fname) {
            conflicts.push(format!("非法文件名：{fname}"));
            continue;
        }
        let lower = fname.to_ascii_lowercase();
        let disabled = lower.ends_with(".jar.disabled");
        let stem_len = if disabled {
            ".jar.disabled".len()
        } else if lower.ends_with(".jar") {
            4
        } else {
            conflicts.push(format!("不是可更新的 Mod 文件：{fname}"));
            continue;
        };
        if lower.len() <= stem_len {
            conflicts.push(format!("不是可更新的 Mod 文件：{fname}"));
            continue;
        }
        let path = mods_dir.join(&fname);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                conflicts.push(format!("{fname} 不存在或无法访问：{e}"));
                continue;
            }
        };
        if is_link(&meta) || !meta.is_file() {
            conflicts.push(format!("{fname} 不是普通文件或包含链接"));
            continue;
        }
        let Some(snap) = snapshot.get(&fname) else {
            conflicts.push(format!("{fname} 未被完整快照收录"));
            continue;
        };
        if snap.dir || snap.sha1.is_empty() {
            conflicts.push(format!("{fname} 无法读取完整摘要"));
            continue;
        }
        if !seen_paths.insert(fname.to_lowercase()) {
            conflicts.push(format!("重复选择文件：{fname}"));
            continue;
        }
        if !seen_projects.insert(project_id.clone()) {
            conflicts.push(format!("重复选择项目：{project_id}"));
            continue;
        }
        if !seen_keys.insert(lock_key.clone()) {
            conflicts.push(format!("重复锁定标识：{lock_key}"));
            continue;
        }
        let entry = ModEntry {
            id: super::mod_id(&path),
            file: fname.clone(),
            path: path.clone(),
            disabled,
            ..Default::default()
        };
        let computed_key = updates::lock_key(&entry);
        if computed_key != lock_key {
            conflicts.push(format!(
                "{fname} 的锁定标识与文件不符，请重新检查更新"
            ));
            continue;
        }
        if locks.contains(&lock_key) || locks.contains(&computed_key) {
            conflicts.push(format!("{fname} 已锁定，不会更新"));
            continue;
        }
        parsed.push(ParsedPick {
            project_id,
            version_id,
            lock_key: computed_key,
            path,
            old_name: fname,
            old_sha1: snap.sha1.clone(),
            old_size: snap.size,
        });
    }
    let all_old_names: Vec<String> = parsed.iter().map(|p| p.old_name.clone()).collect();
    if conflicts.is_empty() && parsed.is_empty() {
        conflicts.push("没有可更新的 Mod".into());
    }
    if !conflicts.is_empty() {
        return Ok(Preview {
            added: Vec::new(),
            replaced: all_old_names,
            conflicts,
            plan: None,
        });
    }

    let unique_hashes: Vec<String> = parsed
        .iter()
        .map(|p| p.old_sha1.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let found = source
        .lookup(ua, &unique_hashes)
        .await
        .map_err(|e| format!("查询 Modrinth 来源失败：{e}"))?;
    let mut checked: Vec<CheckedPick> = Vec::new();
    for p in parsed {
        let Some(version) = found.get(&p.old_sha1) else {
            conflicts.push(format!(
                "{} 无法确认来源（Modrinth 未收录）",
                p.old_name
            ));
            continue;
        };
        let installed = match updates::inspect_installed(
            &p.old_sha1,
            version,
            &mc,
            &loader,
        ) {
            Ok(inst) => inst,
            Err(row) => {
                conflicts.push(format!(
                    "{} 无法确认来源：{}",
                    p.old_name,
                    status_text(&row.status)
                ));
                continue;
            }
        };
        if installed.project_id() != p.project_id.as_str() {
            conflicts.push(format!(
                "{} 来源项目与所选不一致",
                p.old_name
            ));
            continue;
        }
        let Some(old_file) = updates::primary_jar(version) else {
            conflicts.push(format!(
                "{} 的已安装版本缺少主文件信息",
                p.old_name
            ));
            continue;
        };
        let old_spec = Spec::mr(old_file);
        if !old_spec.matches(&p.path) {
            conflicts.push(format!(
                "{} 与来源完整摘要不符或已被修改",
                p.old_name
            ));
            continue;
        }
        checked.push(CheckedPick {
            project_id: p.project_id,
            version_id: p.version_id,
            lock_key: p.lock_key,
            path: p.path,
            old_name: p.old_name,
            old_sha1: p.old_sha1,
            old_size: p.old_size,
            old_spec,
            installed,
        });
    }
    if !conflicts.is_empty() {
        return Ok(Preview {
            added: Vec::new(),
            replaced: all_old_names,
            conflicts,
            plan: None,
        });
    }

    let mut ready: Vec<ReadyPick> = Vec::new();
    for p in checked {
        prog.ensure_not_cancelled()?;
        let list = source
            .version_list(ua, &p.project_id, &mc, &loader)
            .await
            .map_err(|e| format!("查询项目 {} 版本失败：{e}", p.project_id))?;
        let Some(selected) = list
            .iter()
            .find(|v| v.id.trim() == p.version_id && v.project_id.trim() == p.project_id)
        else {
            conflicts.push(format!(
                "{} 所选版本 {} 不存在或与项目不符，请刷新更新列表",
                p.old_name, p.version_id
            ));
            continue;
        };
        match updates::pick_update(&p.installed, &mc, &loader, &list) {
            updates::Status::Available { version_id, .. } if version_id == p.version_id => {}
            updates::Status::Available { version_id, .. } => {
                conflicts.push(format!(
                    "{} 已有其他可用更新 {}，不会自动改选，请刷新更新列表",
                    p.old_name, version_id
                ));
                continue;
            }
            updates::Status::Current => {
                conflicts.push(format!("{} 已是最新版本，请刷新更新列表", p.old_name));
                continue;
            }
            updates::Status::NoCompatible => {
                conflicts.push(format!("{} 没有兼容的正式版本", p.old_name));
                continue;
            }
            updates::Status::Unknown(reason) => {
                conflicts.push(format!("{} 无法确认更新：{}", p.old_name, reason));
                continue;
            }
        }
        let Some(new_file) = updates::primary_jar(selected) else {
            conflicts.push(format!(
                "目标版本 {} 缺少有效的 JAR 主文件",
                p.version_id
            ));
            continue;
        };
        let new_spec = Spec::mr(new_file);
        if new_spec.sha1.eq_ignore_ascii_case(&p.old_sha1) {
            conflicts.push(format!("{} 目标版本与已安装文件相同", p.old_name));
            continue;
        }
        let names = vec![
            p.old_spec.name.to_ascii_lowercase(),
            new_spec.name.to_ascii_lowercase(),
        ];
        let file_plan = match FilePlan::new(
            mods_dir.clone(),
            new_spec.clone(),
            Some((p.path.clone(), p.old_spec.clone())),
            names,
        ) {
            Ok(plan) => plan,
            Err(e) => {
                conflicts.push(format!("{}：{e}", p.old_name));
                continue;
            }
        };
        let Some(dest_name) = file_plan
            .dest
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            conflicts.push(format!("{}：目标文件名无效", p.old_name));
            continue;
        };
        if !safe_name(&dest_name) {
            conflicts.push(format!("{}：目标文件名无效", p.old_name));
            continue;
        }
        let lower_dest = dest_name.to_lowercase();
        if !seen_dests.insert(lower_dest.clone()) {
            conflicts.push(format!("多个更新目标同名：{dest_name}"));
            continue;
        }
        if lower_dest != p.old_name.to_lowercase()
            && snapshot.keys().any(|k| k.to_lowercase() == lower_dest)
        {
            conflicts.push(format!("目标文件 {dest_name} 已存在，请手动核对"));
            continue;
        }
        let root_mod = ModFile::mr(selected, new_file);
        ready.push(ReadyPick {
            project_id: p.project_id,
            version_id: p.version_id,
            lock_key: p.lock_key,
            old_name: p.old_name,
            old_sha1: p.old_sha1,
            old_size: p.old_size,
            old_spec: p.old_spec,
            dest_name,
            new_spec,
            root_mod,
        });
    }
    if !conflicts.is_empty() {
        return Ok(Preview {
            added: Vec::new(),
            replaced: all_old_names,
            conflicts,
            plan: None,
        });
    }

    for r in &mut ready {
        prog.ensure_not_cancelled()?;
        if let Err(e) = source.ensure_url(&mut r.root_mod).await {
            conflicts.push(format!("{}：{e}", r.old_name));
        }
    }
    if !conflicts.is_empty() {
        return Ok(Preview {
            added: Vec::new(),
            replaced: all_old_names,
            conflicts,
            plan: None,
        });
    }

    let mut dep_plan = DepPlan::new(mods_dir.clone())?;
    dep_plan.exclude_installed(all_old_names.iter().cloned());
    let roots: Vec<ModFile> = ready.iter().map(|r| r.root_mod.clone()).collect();
    let empty_selected: HashSet<String> = HashSet::new();
    let disabled_roots: HashSet<String> = ready
        .iter()
        .filter(|r| r.old_name.to_ascii_lowercase().ends_with(".jar.disabled"))
        .map(|r| r.project_id.clone())
        .collect();
    let fetch_mc = mc.clone();
    let fetch_loader = loader.clone();
    let resolved = dep_plan
        .resolve_roots(
            dependencies::ResolveOptions {
                roots: &roots,
                mc: &mc,
                loader: &loader,
                selected: &empty_selected,
                disabled_roots: &disabled_roots,
                allow_optional: false,
            },
            prog,
            async |id: &str| source.dep_versions(ua, id, &fetch_mc, &fetch_loader).await,
        )
        .await;
    if let Err(e) = resolved {
        // 依赖冲突也可能包含“取消选择”，只有真实取消才退出预览。
        prog.ensure_not_cancelled()?;
        if e == "已取消" {
            return Err(e);
        }
        conflicts.push(e);
        return Ok(Preview {
            added: Vec::new(),
            replaced: all_old_names,
            conflicts,
            plan: None,
        });
    }

    let mut adds: Vec<AddPlan> = Vec::new();
    for f in &mut dep_plan.missing {
        prog.ensure_not_cancelled()?;
        if let Err(e) = source.ensure_url(f).await {
            conflicts.push(format!("{}：{e}", f.fname));
            continue;
        }
        let spec = Spec {
            name: f.fname.clone(),
            size: f.size,
            sha1: f.sha1.trim().to_ascii_lowercase(),
            sha512: None,
        };
        let file_plan = match FilePlan::new(
            mods_dir.clone(),
            spec.clone(),
            None,
            vec![spec.name.to_ascii_lowercase()],
        ) {
            Ok(plan) => plan,
            Err(e) => {
                conflicts.push(format!("{}：{e}", f.fname));
                continue;
            }
        };
        let Some(dest_name) = file_plan
            .dest
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            conflicts.push(format!("{}：目标文件名无效", f.fname));
            continue;
        };
        if !safe_name(&dest_name) {
            conflicts.push(format!("{}：目标文件名无效", f.fname));
            continue;
        }
        let lower_dest = dest_name.to_lowercase();
        if !seen_dests.insert(lower_dest.clone()) {
            conflicts.push(format!("多个项目使用相同目标文件名 {dest_name}"));
            continue;
        }
        if snapshot.keys().any(|k| k.to_lowercase() == lower_dest) {
            conflicts.push(format!("目标文件 {dest_name} 已存在，请手动核对"));
            continue;
        }
        adds.push(AddPlan {
            project_id: f.project.clone(),
            version_id: f.version.clone(),
            dest_name,
            spec,
            url: f.url.clone(),
            staged: String::new(),
        });
    }
    if !conflicts.is_empty() {
        return Ok(Preview {
            added: Vec::new(),
            replaced: all_old_names,
            conflicts,
            plan: None,
        });
    }

    let add_count = adds.len();
    for (i, a) in adds.iter_mut().enumerate() {
        a.staged = format!("{i:04}.jar");
    }
    let mut replaces: Vec<ReplacePlan> = Vec::new();
    for (j, r) in ready.into_iter().enumerate() {
        replaces.push(ReplacePlan {
            project_id: r.project_id,
            version_id: r.version_id,
            lock_key: r.lock_key,
            old_name: r.old_name,
            old_sha1: r.old_sha1,
            old_size: r.old_size,
            old_spec: r.old_spec,
            dest_name: r.dest_name,
            new_spec: r.new_spec,
            url: r.root_mod.url.clone(),
            staged: format!("{:04}.jar", add_count + j),
        });
    }
    let added_names: Vec<String> = adds.iter().map(|a| a.dest_name.clone()).collect();
    let replaced_names: Vec<String> = replaces.iter().map(|r| r.old_name.clone()).collect();
    let plan = BatchPlan {
        target: target.clone(),
        mc,
        loader,
        identity_instance: checked_target.identity_instance.clone(),
        identity_mods: checked_target.identity_mods.clone(),
        instance_key,
        mods_key,
        locks,
        lock_raw,
        snapshot,
        dep_plan,
        adds,
        replaces,
        tx_id: uuid::Uuid::new_v4().to_string(),
    };
    Ok(Preview {
        added: added_names,
        replaced: replaced_names,
        conflicts: Vec::new(),
        plan: Some(plan),
    })
}

struct ParsedPick {
    project_id: String,
    version_id: String,
    lock_key: String,
    path: PathBuf,
    old_name: String,
    old_sha1: String,
    old_size: u64,
}

fn status_text(status: &updates::Status) -> String {
    match status {
        updates::Status::Available { version, .. } => format!("有可用更新 {version}"),
        updates::Status::Current => "已是最新版本".into(),
        updates::Status::NoCompatible => "没有兼容版本".into(),
        updates::Status::Unknown(reason) => reason.clone(),
    }
}

// ---------------------------------------------------------------- 提交与回滚

async fn apply_core(
    source: &dyn Source,
    plan: BatchPlan,
    prog: &net::Progress,
    emitter: &report::Emitter,
) -> Result<(), String> {
    prog.ensure_not_cancelled()?;
    let checked = validate_target(&plan.target)?;
    if checked.identity_instance != plan.identity_instance
        || checked.identity_mods != plan.identity_mods
    {
        return Err("预览后实例或 mods 目录身份已变化，请重新预览".into());
    }
    let _guard = ActiveGuard::acquire(&checked)?;
    if has_incomplete(&plan.target.instance_dir, &plan.instance_key, &plan.mods_key)? {
        return Err("存在未完成的批量操作，请先恢复".into());
    }
    verify_plan_state(&plan, &plan.target)?;
    let batches = open_batches_dir(&plan.target.instance_dir, true)?
        .ok_or_else(|| "无法创建批量事务目录".to_string())?;
    let tx_dir = batches.join(&plan.tx_id);
    fs::create_dir(&tx_dir).map_err(|e| format!("创建事务目录失败：{e}"))?;
    let stage_dir = tx_dir.join(STAGE_DIR);
    let backup_dir = tx_dir.join(BACKUP_DIR);
    let rejected_dir = tx_dir.join(REJECTED_DIR);
    let result = apply_in_tx(
        source,
        &plan,
        &checked,
        &tx_dir,
        &stage_dir,
        &backup_dir,
        &rejected_dir,
        prog,
        emitter,
    )
    .await;
    // 持有一个目录句柄直到事务结束，避免目录身份在提交期间被替换。
    drop(checked);
    result
}

#[allow(clippy::too_many_arguments)]
async fn apply_in_tx(
    source: &dyn Source,
    plan: &BatchPlan,
    _checked: &CheckedTarget,
    tx_dir: &Path,
    stage_dir: &Path,
    backup_dir: &Path,
    rejected_dir: &Path,
    prog: &net::Progress,
    emitter: &report::Emitter,
) -> Result<(), String> {
    for dir in [stage_dir, backup_dir, rejected_dir] {
        if let Err(e) = ensure_plain_dir(dir, "事务暂存目录") {
            let _ = fs::remove_dir_all(tx_dir);
            return Err(e);
        }
    }
    let tasks = build_tasks(plan, stage_dir);
    prog.set_label("下载批量更新文件");
    if let Err(e) = source.download(tasks, prog, emitter).await {
        let _ = fs::remove_dir_all(tx_dir);
        return Err(e);
    }
    if let Err(e) = verify_staged(plan, stage_dir) {
        let _ = fs::remove_dir_all(tx_dir);
        return Err(e);
    }
    if let Err(e) = prog.ensure_not_cancelled() {
        let _ = fs::remove_dir_all(tx_dir);
        return Err(e);
    }
    if let Err(e) = check_mod_ids(plan, stage_dir) {
        let _ = fs::remove_dir_all(tx_dir);
        return Err(e);
    }
    if let Err(e) = verify_plan_state(plan, &plan.target) {
        let _ = fs::remove_dir_all(tx_dir);
        return Err(e);
    }
    prog.set_label("提交批量更新");
    let mut manifest = build_manifest(plan);
    if let Err(e) = save_manifest(tx_dir, &manifest) {
        let _ = fs::remove_dir_all(tx_dir);
        return Err(e);
    }
    let commit = commit_items(
        &mut manifest,
        plan,
        tx_dir,
        stage_dir,
        backup_dir,
        prog,
    );
    if let Err(e) = commit {
        return Err(finish_rollback(
            &mut manifest,
            plan,
            tx_dir,
            backup_dir,
            rejected_dir,
            e,
        ));
    }
    if let Err(e) = prog.ensure_not_cancelled() {
        return Err(finish_rollback(
            &mut manifest,
            plan,
            tx_dir,
            backup_dir,
            rejected_dir,
            e,
        ));
    }
    let after = match batch_snapshot(&plan.target.mods_dir) {
        Ok(snap) => snapshot_vec(&snap),
        Err(e) => {
            return Err(finish_rollback(
                &mut manifest,
                plan,
                tx_dir,
                backup_dir,
                rejected_dir,
                format!("核对更新结果失败：{e}"),
            ));
        }
    };
    if let Err(e) = prog.ensure_not_cancelled() {
        return Err(finish_rollback(
            &mut manifest,
            plan,
            tx_dir,
            backup_dir,
            rejected_dir,
            e,
        ));
    }
    manifest.after = after;
    manifest.status = "committed".into();
    if let Err(e) = save_manifest(tx_dir, &manifest) {
        return Err(finish_rollback(
            &mut manifest,
            plan,
            tx_dir,
            backup_dir,
            rejected_dir,
            format!("保存更新记录失败：{e}"),
        ));
    }
    let _ = fs::remove_dir_all(stage_dir);
    let _ = fs::remove_dir_all(rejected_dir);
    cleanup_old_history(&plan.target, &plan.tx_id, &plan.instance_key, &plan.mods_key);
    Ok(())
}

fn finish_rollback(
    manifest: &mut Manifest,
    plan: &BatchPlan,
    tx_dir: &Path,
    backup_dir: &Path,
    rejected_dir: &Path,
    orig: String,
) -> String {
    manifest.status = "rolling_back".into();
    let _ = save_manifest(tx_dir, manifest);
    match restore_items(manifest, tx_dir, &plan.target.mods_dir, backup_dir, rejected_dir) {
        Ok(()) => {
            manifest.status = "rolled_back".into();
            let _ = save_manifest(tx_dir, manifest);
            let _ = fs::remove_dir_all(tx_dir);
            orig
        }
        Err(e) => {
            manifest.status = "rollback_failed".into();
            let _ = save_manifest(tx_dir, manifest);
            format!(
                "{orig}；回滚失败：{e}，原件备份与事务清单保留在 {}",
                tx_dir.display()
            )
        }
    }
}

fn verify_plan_state(plan: &BatchPlan, target: &Target) -> Result<(), String> {
    let checked = validate_target(target)?;
    if checked.identity_instance != plan.identity_instance
        || checked.identity_mods != plan.identity_mods
    {
        return Err("预览后实例或 mods 目录身份已变化，请重新预览".into());
    }
    let (locks, raw_bytes) = updates::lock_snapshot(&target.instance_dir)?;
    let raw = match raw_bytes {
        Some(bytes) => Some(
            String::from_utf8(bytes).map_err(|_| "锁定文件编码无效".to_string())?,
        ),
        None => None,
    };
    if locks != plan.locks || raw != plan.lock_raw {
        return Err("预览后实例锁定状态已变化，请重新预览".into());
    }
    let snapshot = batch_snapshot(&target.mods_dir)?;
    if snapshot != plan.snapshot {
        return Err("预览后 mods 目录有变化，请重新预览".into());
    }
    plan.dep_plan.check_snapshot()?;
    for r in &plan.replaces {
        let old_path = target.mods_dir.join(&r.old_name);
        if !r.old_spec.matches(&old_path) {
            return Err(format!(
                "原文件 {} 已被修改或无法核实，请重新预览",
                r.old_name
            ));
        }
    }
    Ok(())
}

fn build_tasks(plan: &BatchPlan, stage_dir: &Path) -> Vec<net::DlTask> {
    let mirror = net::Mirror::new("official", "");
    let mut tasks = Vec::new();
    for a in &plan.adds {
        let mut task = net::DlTask::new(
            &mirror,
            &a.url,
            stage_dir.join(&a.staged),
            Some(a.spec.sha1.clone()),
            a.spec.size,
        );
        task.sha512.clone_from(&a.spec.sha512);
        tasks.push(task);
    }
    for r in &plan.replaces {
        let mut task = net::DlTask::new(
            &mirror,
            &r.url,
            stage_dir.join(&r.staged),
            Some(r.new_spec.sha1.clone()),
            r.new_spec.size,
        );
        task.sha512.clone_from(&r.new_spec.sha512);
        tasks.push(task);
    }
    tasks
}

fn verify_staged(plan: &BatchPlan, stage_dir: &Path) -> Result<(), String> {
    for a in &plan.adds {
        let path = stage_dir.join(&a.staged);
        if !a.spec.matches(&path) {
            return Err(format!(
                "{} 下载校验失败（大小或摘要不符）",
                a.dest_name
            ));
        }
    }
    for r in &plan.replaces {
        let path = stage_dir.join(&r.staged);
        if !r.new_spec.matches(&path) {
            return Err(format!(
                "{} 下载校验失败（大小或摘要不符）",
                r.dest_name
            ));
        }
    }
    Ok(())
}

fn check_mod_ids(plan: &BatchPlan, stage_dir: &Path) -> Result<(), String> {
    let mods_dir = &plan.target.mods_dir;
    let old_names: BTreeSet<String> = plan.replaces.iter().map(|r| r.old_name.clone()).collect();
    let mut ids: HashMap<String, String> = HashMap::new();
    for (name, snap) in &plan.snapshot {
        if snap.dir || old_names.contains(name) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with(".jar") || lower.ends_with(".jar.disabled")) {
            continue;
        }
        let id = super::mod_id(&mods_dir.join(name));
        if !id.is_empty() {
            ids.insert(id, name.clone());
        }
    }
    for a in &plan.adds {
        check_staged_id(&stage_dir.join(&a.staged), &a.dest_name, &mut ids)?;
    }
    for r in &plan.replaces {
        check_staged_id(&stage_dir.join(&r.staged), &r.dest_name, &mut ids)?;
    }
    Ok(())
}

fn check_staged_id(
    path: &Path,
    display: &str,
    ids: &mut HashMap<String, String>,
) -> Result<(), String> {
    let id = super::mod_id(path);
    if id.is_empty() {
        return Ok(());
    }
    if let Some(other) = ids.insert(id.clone(), display.to_string()) {
        return Err(format!(
            "{display} 与 {other} 的 Mod ID 相同（{id}），已停止更新"
        ));
    }
    Ok(())
}

fn commit_items(
    manifest: &mut Manifest,
    plan: &BatchPlan,
    tx_dir: &Path,
    stage_dir: &Path,
    backup_dir: &Path,
    prog: &net::Progress,
) -> Result<(), String> {
    ensure_plain_dir(backup_dir, "原件备份目录")?;
    let mods_dir = &plan.target.mods_dir;
    let items = manifest.items.clone();
    for (seq, item) in items.into_iter().enumerate() {
        prog.ensure_not_cancelled()?;
        match item {
            Item::Replace {
                old_name,
                old_sha1,
                old_size,
                old_sha512,
                new_name,
                staged,
                ..
            } => {
                let old_path = mods_dir.join(&old_name);
                let backup = backup_dir.join(&old_name);
                if !file_matches(&old_path, &old_sha1, old_size, old_sha512.as_deref())? {
                    return Err(format!("原文件 {old_name} 在提交前发生变化，已停止"));
                }
                rename_without_overwrite(&old_path, &backup).map_err(|e| {
                    format!("移走旧文件 {old_name} 失败（可能被占用）：{e}")
                })?;
                manifest.items[seq].set_state("old_backed");
                save_manifest(tx_dir, manifest)?;
                let new_path = mods_dir.join(&new_name);
                rename_without_overwrite(&stage_dir.join(&staged), &new_path)
                    .map_err(|e| format!("放置新文件 {new_name} 失败：{e}"))?;
                manifest.items[seq].set_state("applied");
                save_manifest(tx_dir, manifest)?;
            }
            Item::Added { name, staged, .. } => {
                let dest = mods_dir.join(&name);
                rename_without_overwrite(&stage_dir.join(&staged), &dest)
                    .map_err(|e| format!("放置新增文件 {name} 失败：{e}"))?;
                manifest.items[seq].set_state("applied");
                save_manifest(tx_dir, manifest)?;
            }
        }
        notify_test_item(tx_dir, seq);
    }
    Ok(())
}

// ---------------------------------------------------------------- 清单与恢复

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Item {
    Replace {
        state: String,
        old_name: String,
        old_sha1: String,
        old_size: u64,
        #[serde(default)]
        old_sha512: Option<String>,
        new_name: String,
        new_sha1: String,
        new_size: u64,
        #[serde(default)]
        new_sha512: Option<String>,
        staged: String,
        project_id: String,
        version_id: String,
    },
    Added {
        state: String,
        name: String,
        sha1: String,
        size: u64,
        #[serde(default)]
        sha512: Option<String>,
        staged: String,
        project_id: String,
        version_id: String,
    },
}

impl Item {
    fn set_state(&mut self, next: &str) {
        match self {
            Item::Replace { state, .. } | Item::Added { state, .. } => {
                *state = next.to_string();
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Manifest {
    schema: u32,
    tx_id: String,
    instance: String,
    mods_dir: String,
    mc: String,
    loader: String,
    status: String,
    created_at: u64,
    locks: Vec<String>,
    #[serde(default)]
    lock_raw: Option<String>,
    items: Vec<Item>,
    #[serde(default)]
    after: Vec<SnapRecord>,
}

fn build_manifest(plan: &BatchPlan) -> Manifest {
    let mut items = Vec::new();
    for a in &plan.adds {
        items.push(Item::Added {
            state: "pending".into(),
            name: a.dest_name.clone(),
            sha1: a.spec.sha1.to_ascii_lowercase(),
            size: a.spec.size,
            sha512: a.spec.sha512.clone(),
            staged: a.staged.clone(),
            project_id: a.project_id.clone(),
            version_id: a.version_id.clone(),
        });
    }
    for r in &plan.replaces {
        items.push(Item::Replace {
            state: "pending".into(),
            old_name: r.old_name.clone(),
            old_sha1: r.old_sha1.to_ascii_lowercase(),
            old_size: r.old_size,
            old_sha512: r.old_spec.sha512.clone(),
            new_name: r.dest_name.clone(),
            new_sha1: r.new_spec.sha1.to_ascii_lowercase(),
            new_size: r.new_spec.size,
            new_sha512: r.new_spec.sha512.clone(),
            staged: r.staged.clone(),
            project_id: r.project_id.clone(),
            version_id: r.version_id.clone(),
        });
    }
    Manifest {
        schema: SCHEMA,
        tx_id: plan.tx_id.clone(),
        instance: plan.instance_key.clone(),
        mods_dir: plan.mods_key.clone(),
        mc: plan.mc.clone(),
        loader: plan.loader.clone(),
        status: "prepared".into(),
        created_at: now_millis(),
        locks: plan.locks.iter().cloned().collect(),
        lock_raw: plan.lock_raw.clone(),
        items,
        after: Vec::new(),
    }
}

fn load_manifest(tx_dir: &Path) -> Result<Manifest, String> {
    let path = tx_dir.join(MANIFEST);
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| format!("读取事务清单失败 {}：{e}", path.display()))?;
    if is_link(&meta) || !meta.is_file() {
        return Err(format!("事务清单不是普通文件：{}", path.display()));
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("读取事务清单失败：{e}"))?;
    let manifest: Manifest =
        serde_json::from_str(&text).map_err(|e| format!("事务清单损坏：{e}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &Manifest) -> Result<(), String> {
    if manifest.schema != SCHEMA {
        return Err(format!("不支持的事务清单 schema：{}", manifest.schema));
    }
    if !safe_name(&manifest.tx_id) {
        return Err("事务清单编号无效".into());
    }
    for item in &manifest.items {
        match item {
            Item::Replace {
                old_name,
                new_name,
                old_sha1,
                new_sha1,
                staged,
                ..
            } => {
                if !safe_name(old_name) || !safe_name(new_name) || !safe_name(staged) {
                    return Err("事务清单包含非法路径".into());
                }
                if !valid_sha1(old_sha1) || !valid_sha1(new_sha1) {
                    return Err("事务清单摘要无效".into());
                }
            }
            Item::Added {
                name,
                sha1,
                staged,
                ..
            } => {
                if !safe_name(name) || !safe_name(staged) {
                    return Err("事务清单包含非法路径".into());
                }
                if !valid_sha1(sha1) {
                    return Err("事务清单摘要无效".into());
                }
            }
        }
    }
    Ok(())
}

fn save_manifest(tx_dir: &Path, manifest: &Manifest) -> Result<(), String> {
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("序列化事务清单失败：{e}"))?;
    let tmp = tx_dir.join(format!(".manifest-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("创建临时清单失败：{e}"))?;
        f.write_all(text.as_bytes())
            .map_err(|e| format!("写入临时清单失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步临时清单失败：{e}"))?;
        drop(f);
        fs::rename(&tmp, tx_dir.join(MANIFEST))
            .map_err(|e| format!("替换事务清单失败：{e}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn restore_items(
    manifest: &mut Manifest,
    tx_dir: &Path,
    mods_dir: &Path,
    backup_dir: &Path,
    rejected_dir: &Path,
) -> Result<(), String> {
    ensure_plain_dir(backup_dir, "原件备份目录")?;
    let stage_dir = tx_dir.join(STAGE_DIR);
    let mut errors: Vec<String> = Vec::new();
    let items = manifest.items.clone();
    for (idx, item) in items.into_iter().enumerate().rev() {
        match restore_one(&item, idx, mods_dir, backup_dir, rejected_dir, &stage_dir) {
            Ok(state) => {
                manifest.items[idx].set_state(&state);
                if let Err(e) = save_manifest(tx_dir, manifest) {
                    errors.push(format!("保存事务清单失败：{e}"));
                    break;
                }
            }
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

fn restore_one(
    item: &Item,
    idx: usize,
    mods_dir: &Path,
    backup_dir: &Path,
    rejected_dir: &Path,
    stage_dir: &Path,
) -> Result<String, String> {
    match item {
        Item::Replace {
            state,
            old_name,
            old_sha1,
            old_size,
            old_sha512,
            new_name,
            new_sha1,
            new_size,
            new_sha512,
            staged,
            ..
        } => {
            let old_dest = mods_dir.join(old_name);
            let new_dest = mods_dir.join(new_name);
            let backup = backup_dir.join(old_name);
            let backup_exists = path_exists_file(&backup, "原件备份")?;
            let new_exists = path_exists_file(&new_dest, "新文件")?;
            let stage_exists =
                path_exists_file(&stage_dir.join(staged), "暂存文件")?;
            if state == "restored" {
                if backup_exists {
                    return Err(format!(
                        "{old_name} 已标记恢复但仍有原件备份，无法确认现场（备份保留在 {}）",
                        backup.display()
                    ));
                }
                if path_exists_file(&old_dest, "原文件")?
                    && file_matches(
                        &old_dest,
                        old_sha1,
                        *old_size,
                        old_sha512.as_deref(),
                    )?
                {
                    return Ok("restored".into());
                }
                return Err(format!(
                    "原文件 {} 标记为已恢复但状态不符，无法确认现场",
                    old_dest.display()
                ));
            }
            // 结合持久化状态与暂存文件是否存在，确认新文件确由本批放置。
            let new_is_ours = match state.as_str() {
                "pending" => false,
                "old_backed" => !stage_exists && new_exists,
                "applied" => {
                    if stage_exists {
                        return Err(format!(
                            "{} 状态为已放置但暂存仍在，无法确认现场（备份保留在 {}）",
                            new_dest.display(),
                            backup.display()
                        ));
                    }
                    true
                }
                other => {
                    return Err(format!(
                        "{} 状态未知（{other}），无法确认现场（备份保留在 {}）",
                        old_name,
                        backup.display()
                    ));
                }
            };
            if backup_exists {
                if !file_matches(
                    &backup,
                    old_sha1,
                    *old_size,
                    old_sha512.as_deref(),
                )? {
                    return Err(format!(
                        "原件备份 {} 摘要不符，已保留",
                        backup.display()
                    ));
                }
                if new_is_ours && new_exists {
                    if !file_matches(
                        &new_dest,
                        new_sha1,
                        *new_size,
                        new_sha512.as_deref(),
                    )? {
                        return Err(format!(
                            "{} 已被外部修改，已保留原件备份 {}",
                            new_dest.display(),
                            backup.display()
                        ));
                    }
                    ensure_plain_dir(rejected_dir, "恢复暂存目录")?;
                    let reject_to = unique_child(
                        rejected_dir,
                        &format!("{idx:04}-{new_name}"),
                    );
                    rename_without_overwrite(&new_dest, &reject_to).map_err(|e| {
                        format!(
                            "无法移走 {}（可能被占用）：{e}；原件备份保留在 {}",
                            new_dest.display(),
                            backup.display()
                        )
                    })?;
                }
                if fs::symlink_metadata(&old_dest).is_ok() {
                    return Err(format!(
                        "原文件位置 {} 已被占用，无法恢复（备份保留在 {}）",
                        old_dest.display(),
                        backup.display()
                    ));
                }
                rename_without_overwrite(&backup, &old_dest).map_err(|e| {
                    format!(
                        "恢复 {old_name} 失败：{e}；原件备份保留在 {}",
                        backup.display()
                    )
                })?;
                Ok("restored".into())
            } else if path_exists_file(&old_dest, "原文件")? {
                if file_matches(
                    &old_dest,
                    old_sha1,
                    *old_size,
                    old_sha512.as_deref(),
                )? {
                    Ok("restored".into())
                } else {
                    Err(format!(
                        "原文件 {} 状态不明，未找到原件备份",
                        old_dest.display()
                    ))
                }
            } else {
                Err(format!(
                    "缺少 {old_name} 的原件备份，原位置也没有该文件，无法恢复"
                ))
            }
        }
        Item::Added {
            state,
            name,
            sha1,
            size,
            sha512,
            staged,
            ..
        } => {
            let dest = mods_dir.join(name);
            let stage_exists = path_exists_file(&stage_dir.join(staged), "暂存文件")?;
            let dest_exists = path_exists_file(&dest, "新增文件")?;
            match state.as_str() {
                "restored" => return Ok("restored".into()),
                "pending" => {
                    if stage_exists {
                        // 暂存仍在说明本批尚未发布该新增项；外部同名同摘要文件不得移走。
                        return Ok("restored".into());
                    }
                    if dest_exists {
                        return Err(format!(
                            "新增文件 {} 在未记录发布时已存在且暂存缺失，无法确认是否由本批发布，已保留现场",
                            dest.display()
                        ));
                    }
                    return Ok("restored".into());
                }
                "applied" => {
                    if stage_exists {
                        return Err(format!(
                            "新增文件 {} 状态为已发布但暂存仍在，无法确认现场",
                            dest.display()
                        ));
                    }
                }
                other => {
                    return Err(format!(
                        "新增文件 {} 状态未知（{other}），无法确认现场",
                        dest.display()
                    ));
                }
            }
            if !dest_exists {
                return Ok("restored".into());
            }
            if !file_matches(&dest, sha1, *size, sha512.as_deref())? {
                return Err(format!("新增文件 {} 已被外部修改，未删除", dest.display()));
            }
            ensure_plain_dir(rejected_dir, "恢复暂存目录")?;
            let reject_to = unique_child(rejected_dir, &format!("{idx:04}-{name}"));
            rename_without_overwrite(&dest, &reject_to)
                .map_err(|e| format!("无法移走新增文件 {}：{e}", dest.display()))?;
            Ok("restored".into())
        }
    }
}

fn check_instance_dir(instance: &Path) -> Result<(), String> {
    open_checked_dir(instance, "实例目录").map(|_| ())
}

fn verify_undo_locks(instance: &Path, manifest: &Manifest) -> Result<(), String> {
    let (locks, raw_bytes) = updates::lock_snapshot(instance)?;
    let raw = match raw_bytes {
        Some(bytes) => Some(
            String::from_utf8(bytes).map_err(|_| "锁定文件编码无效".to_string())?,
        ),
        None => None,
    };
    let manifest_locks: updates::Locks = manifest.locks.iter().cloned().collect();
    if locks != manifest_locks || raw != manifest.lock_raw {
        return Err("更新后实例锁定状态已变化，无法撤销".into());
    }
    Ok(())
}

fn is_tx_dir_name(name: &str) -> bool {
    uuid::Uuid::parse_str(name).is_ok_and(|id| id.to_string() == name)
}

fn tx_dir_name(dir: &Path) -> Option<String> {
    dir.file_name()
        .and_then(|s| s.to_str())
        .filter(|name| is_tx_dir_name(name))
        .map(str::to_string)
}

fn is_staged_file_name(name: &str) -> bool {
    let stem = name.strip_suffix(".part").unwrap_or(name);
    let Some(stem) = stem.strip_suffix(".jar") else {
        return false;
    };
    stem.len() == 4 && stem.bytes().all(|b| b.is_ascii_digit())
}

fn looks_like_own_orphan(dir: &Path, dir_name: &str) -> Result<bool, String> {
    if !is_tx_dir_name(dir_name) {
        return Ok(false);
    }
    let mut saw_known = false;
    for entry in fs::read_dir(dir).map_err(|e| format!("读取 {} 失败：{e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            return Ok(false);
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("检查 {} 失败：{e}", path.display()))?;
        if is_link(&meta) || !meta.is_dir() {
            return Ok(false);
        }
        if name.as_str() != STAGE_DIR && name.as_str() != BACKUP_DIR && name.as_str() != REJECTED_DIR {
            return Ok(false);
        }
        saw_known = true;
    }
    if !saw_known {
        return Ok(false);
    }
    for sub in [BACKUP_DIR, REJECTED_DIR] {
        let path = dir.join(sub);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if is_link(&meta) || !meta.is_dir() {
                    return Ok(false);
                }
                let has_any = fs::read_dir(&path)
                    .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?
                    .next()
                    .is_some();
                if has_any {
                    return Ok(false);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("检查 {} 失败：{e}", path.display())),
        }
    }
    let stage = dir.join(STAGE_DIR);
    match fs::symlink_metadata(&stage) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Ok(false);
            }
            for entry in
                fs::read_dir(&stage).map_err(|e| format!("读取 {} 失败：{e}", stage.display()))?
            {
                let entry = entry.map_err(|e| e.to_string())?;
                let meta = fs::symlink_metadata(entry.path())
                    .map_err(|e| format!("检查 {} 失败：{e}", entry.path().display()))?;
                if is_link(&meta) || !meta.is_file() {
                    return Ok(false);
                }
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    return Ok(false);
                };
                if !is_staged_file_name(&name) {
                    return Ok(false);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("检查 {} 失败：{e}", stage.display())),
    }
    Ok(true)
}

fn cleanup_own_orphan(dir: &Path, dir_name: &str) -> Result<(), String> {
    if !looks_like_own_orphan(dir, dir_name)? {
        return Ok(());
    }
    check_tx_links(dir)?;
    fs::remove_dir_all(dir)
        .map_err(|e| format!("清理孤立事务目录失败 {}：{e}", dir.display()))
}

fn latest_manifest(
    checked: &CheckedTarget,
    batches: &Path,
) -> Result<Option<(PathBuf, Manifest)>, String> {
    let instance_key = checked.identity_instance.canonical.to_string_lossy().into_owned();
    let mods_key = checked.identity_mods.canonical.to_string_lossy().into_owned();
    let mut best: Option<(u64, String, PathBuf, Manifest)> = None;
    for dir in list_tx_dirs(batches)? {
        let Some(dir_name) = tx_dir_name(&dir) else {
            continue;
        };
        let manifest_path = dir.join(MANIFEST);
        match fs::symlink_metadata(&manifest_path) {
            Ok(meta) => {
                if is_link(&meta) || !meta.is_file() {
                    return Err(format!(
                        "事务清单不是普通文件：{}",
                        manifest_path.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("检查事务清单失败：{e}")),
        }
        let manifest = load_manifest(&dir)?;
        if manifest.tx_id != dir_name {
            continue;
        }
        if manifest.instance != instance_key || manifest.mods_dir != mods_key {
            continue;
        }
        if matches!(manifest.status.as_str(), "rolled_back" | "undone") {
            continue;
        }
        let better = match &best {
            None => true,
            Some((created, tx_id, _, _)) => {
                manifest.created_at > *created
                    || (manifest.created_at == *created && manifest.tx_id > *tx_id)
            }
        };
        if better {
            best = Some((
                manifest.created_at,
                manifest.tx_id.clone(),
                dir.clone(),
                manifest,
            ));
        }
    }
    Ok(best.map(|(_, _, dir, manifest)| (dir, manifest)))
}

fn cleanup_old_history(target: &Target, keep_tx: &str, instance_key: &str, mods_key: &str) {
    let Ok(Some(batches)) = open_batches_dir(&target.instance_dir, false) else {
        return;
    };
    let Ok(dirs) = list_tx_dirs(&batches) else {
        return;
    };
    for dir in dirs {
        let name = dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !is_tx_dir_name(name) || name == keep_tx {
            continue;
        }
        let Ok(manifest) = load_manifest(&dir) else {
            continue;
        };
        if manifest.tx_id.as_str() == name
            && manifest.instance == instance_key
            && manifest.mods_dir == mods_key
            && manifest.status == "committed"
        {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn has_incomplete(
    instance: &Path,
    instance_key: &str,
    mods_key: &str,
) -> Result<bool, String> {
    let Some(batches) = open_batches_dir(instance, false)? else {
        return Ok(false);
    };
    for dir in list_tx_dirs(&batches)? {
        let Some(dir_name) = tx_dir_name(&dir) else {
            continue;
        };
        let manifest_path = dir.join(MANIFEST);
        match fs::symlink_metadata(&manifest_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if looks_like_own_orphan(&dir, &dir_name)? {
                    return Ok(true);
                }
                continue;
            }
            Err(e) => return Err(format!("检查事务清单失败：{e}")),
            Ok(meta) => {
                if is_link(&meta) || !meta.is_file() {
                    return Err(format!(
                        "事务清单不是普通文件：{}",
                        manifest_path.display()
                    ));
                }
            }
        }
        let manifest = load_manifest(&dir)?;
        if manifest.tx_id != dir_name {
            continue;
        }
        if manifest.instance != instance_key || manifest.mods_dir != mods_key {
            continue;
        }
        if !matches!(
            manifest.status.as_str(),
            "committed" | "rolled_back" | "undone"
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 只读检查实例是否存在未完成或需要恢复的批量事务；不执行任何恢复动作。
pub(crate) fn has_unfinished_transaction(instance_dir: &Path) -> Result<bool, String> {
    check_instance_dir(instance_dir)?;
    let Some(batches) = open_batches_dir(instance_dir, false)? else {
        return Ok(false);
    };
    let dirs = list_tx_dirs(&batches)?;
    let instance_key = fs::canonicalize(instance_dir)
        .map_err(|e| format!("无法确认实例目录 {}：{e}", instance_dir.display()))?
        .to_string_lossy()
        .into_owned();
    for dir in dirs {
        let Some(dir_name) = tx_dir_name(&dir) else {
            continue;
        };
        let manifest_path = dir.join(MANIFEST);
        match fs::symlink_metadata(&manifest_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if looks_like_own_orphan(&dir, &dir_name)? {
                    return Ok(true);
                }
                continue;
            }
            Err(e) => return Err(format!("检查事务清单失败 {}：{e}", manifest_path.display())),
            Ok(meta) => {
                if is_link(&meta) || !meta.is_file() {
                    return Err(format!(
                        "事务清单不是普通文件：{}",
                        manifest_path.display()
                    ));
                }
            }
        }
        let manifest = load_manifest(&dir)?;
        if manifest.tx_id != dir_name {
            continue;
        }
        if manifest.instance != instance_key {
            continue;
        }
        if !matches!(
            manifest.status.as_str(),
            "committed" | "rolled_back" | "undone"
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_tx_links(tx_dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(tx_dir)
        .map_err(|e| format!("检查事务目录失败 {}：{e}", tx_dir.display()))?;
    if is_link(&meta) || !meta.is_dir() {
        return Err(format!("事务目录不是普通目录：{}", tx_dir.display()));
    }
    check_tree_no_links(tx_dir)
}

fn check_tree_no_links(dir: &Path) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("读取 {} 失败：{e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let meta = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("检查 {} 失败：{e}", entry.path().display()))?;
        if is_link(&meta) {
            return Err(format!(
                "事务目录包含链接或联接点：{}",
                entry.path().display()
            ));
        }
        if meta.is_dir() {
            check_tree_no_links(&entry.path())?;
        }
    }
    Ok(())
}

fn open_batches_dir(instance: &Path, create: bool) -> Result<Option<PathBuf>, String> {
    let glaze = instance.join("glaze");
    match fs::symlink_metadata(&glaze) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Err("glaze 目录不是普通目录或包含链接".into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            ensure_plain_dir(&glaze, "glaze 目录")?;
        }
        Err(e) => return Err(format!("检查 glaze 目录失败：{e}")),
    }
    check_no_link_components(&glaze)?;
    let batches = glaze.join(BATCH_DIR);
    match fs::symlink_metadata(&batches) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Err("批量事务目录不是普通目录或包含链接".into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            ensure_plain_dir(&batches, "批量事务目录")?;
        }
        Err(e) => return Err(format!("检查批量事务目录失败：{e}")),
    }
    check_no_link_components(&batches)?;
    Ok(Some(batches))
}

fn list_tx_dirs(batches: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(batches)
        .map_err(|e| format!("读取批量事务目录失败：{e}"))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("检查 {} 失败：{e}", path.display()))?;
        if is_link(&meta) {
            return Err(format!(
                "批量事务目录包含链接或联接点：{}",
                path.display()
            ));
        }
        if meta.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

// ---------------------------------------------------------------- 快照与路径检查

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SnapRecord {
    name: String,
    #[serde(default)]
    dir: bool,
    size: u64,
    sha1: String,
}

type BatchSnapshot = BTreeMap<String, SnapRecord>;

fn batch_snapshot(dir: &Path) -> Result<BatchSnapshot, String> {
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(dir)
        .map_err(|e| format!("读取 mods 目录失败 {}：{e}", dir.display()))?
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("检查 {name} 失败：{e}"))?;
        if is_link(&meta) {
            return Err(format!("mods 目录包含链接或联接点：{name}"));
        }
        if meta.is_dir() {
            out.insert(
                name.clone(),
                SnapRecord {
                    name,
                    dir: true,
                    size: 0,
                    sha1: String::new(),
                },
            );
        } else if meta.is_file() {
            let sha1 = net::sha1_of(&entry.path())
                .ok_or_else(|| format!("无法读取 {name} 计算完整摘要"))?
                .to_ascii_lowercase();
            out.insert(
                name.clone(),
                SnapRecord {
                    name,
                    dir: false,
                    size: meta.len(),
                    sha1,
                },
            );
        } else {
            return Err(format!("mods 目录包含不支持的文件类型：{name}"));
        }
    }
    Ok(out)
}

fn snapshot_vec(snapshot: &BatchSnapshot) -> Vec<SnapRecord> {
    snapshot.values().cloned().collect()
}

fn file_matches(
    path: &Path,
    sha1: &str,
    size: u64,
    sha512: Option<&str>,
) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("检查 {} 失败：{e}", path.display())),
    };
    if is_link(&meta) {
        return Err(format!("{} 是链接或联接点，已拒绝", path.display()));
    }
    if !meta.is_file() {
        return Ok(false);
    }
    if size != 0 && meta.len() != size {
        return Ok(false);
    }
    let Some(actual) = net::sha1_of(path) else {
        return Ok(false);
    };
    if !actual.eq_ignore_ascii_case(sha1) {
        return Ok(false);
    }
    if let Some(expected) = sha512.filter(|s| !s.is_empty()) {
        let Some(actual) = sha512_of(path) else {
            return Ok(false);
        };
        if !actual.eq_ignore_ascii_case(expected) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn sha512_of(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut file = fs::File::open(path).ok()?;
    let mut hash = sha2::Sha512::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    Some(format!("{:x}", hash.finalize()))
}

fn path_exists_file(path: &Path, what: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link(&meta) {
                Err(format!("{what} {} 是链接或联接点，已拒绝", path.display()))
            } else if !meta.is_file() {
                Err(format!("{what} {} 不是普通文件", path.display()))
            } else {
                Ok(true)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("检查{what}失败 {}：{e}", path.display())),
    }
}

fn unique_child(dir: &Path, base: &str) -> PathBuf {
    let first = dir.join(base);
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for i in 1..1000 {
        let candidate = dir.join(format!("{base}.{i}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    dir.join(format!("{base}.{}", uuid::Uuid::new_v4()))
}

fn ensure_plain_dir(path: &Path, what: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_link(&meta) || !meta.is_dir() {
                return Err(format!(
                    "{what} {} 不是普通目录或包含链接",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(path)
                    .map_err(|e| format!("检查{what}失败：{e}"))?;
                if is_link(&meta) || !meta.is_dir() {
                    Err(format!("{what} {} 不是普通目录或包含链接", path.display()))
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(format!("创建{what}失败 {}：{e}", path.display())),
        },
        Err(e) => Err(format!("检查{what}失败 {}：{e}", path.display())),
    }
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '\0'])
}

fn valid_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn check_no_link_components(path: &Path) -> Result<(), String> {
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let mut cur = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::Prefix(prefix) => {
                cur.push(prefix.as_os_str());
                continue;
            }
            std::path::Component::RootDir => {
                let mut raw = cur.as_os_str().to_os_string();
                raw.push(sep);
                cur = PathBuf::from(raw);
            }
            _ => cur.push(comp.as_os_str()),
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_link(&meta) {
                    return Err(format!(
                        "路径包含链接或联接点：{}",
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("检查路径失败：{e}")),
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirIdentity {
    canonical: PathBuf,
    volume: u64,
    index: u64,
}

struct CheckedTarget {
    identity_instance: DirIdentity,
    identity_mods: DirIdentity,
    _inst_guard: fs::File,
    _mods_guard: fs::File,
}

#[cfg(windows)]
fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file 在调用期间持有有效句柄，成功时系统完整填充信息结构。
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(unix)]
fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

fn open_checked_dir(path: &Path, what: &str) -> Result<(fs::File, DirIdentity), String> {
    check_no_link_components(path)?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("检查{what}失败 {}：{e}", path.display()))?;
    if is_link(&meta) {
        return Err(format!("{what} {} 是链接或联接点，已拒绝", path.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{what} {} 不是目录", path.display()));
    }
    let canonical =
        fs::canonicalize(path).map_err(|e| format!("解析{what}路径失败：{e}"))?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("打开{what}失败 {}：{e}", path.display()))?;
    let (volume, index) = directory_id(&file)
        .map_err(|e| format!("读取{what}身份失败 {}：{e}", path.display()))?;
    Ok((
        file,
        DirIdentity {
            canonical,
            volume,
            index,
        },
    ))
}

fn validate_target(target: &Target) -> Result<CheckedTarget, String> {
    if target.instance_dir.as_os_str().is_empty() || target.mods_dir.as_os_str().is_empty() {
        return Err("目标目录为空".into());
    }
    let (inst_guard, identity_instance) =
        open_checked_dir(&target.instance_dir, "实例目录")?;
    let (mods_guard, identity_mods) = open_checked_dir(&target.mods_dir, "mods 目录")?;
    if identity_instance.volume != identity_mods.volume {
        return Err("实例目录与 mods 目录不在同一卷，无法安全更新".into());
    }
    Ok(CheckedTarget {
        identity_instance,
        identity_mods,
        _inst_guard: inst_guard,
        _mods_guard: mods_guard,
    })
}

// ---------------------------------------------------------------- 并发保护与测试钩子

static ACTIVE: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();

fn active_set() -> &'static Mutex<BTreeSet<String>> {
    ACTIVE.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn active_keys(checked: &CheckedTarget) -> Vec<String> {
    vec![
        format!(
            "i:{}",
            checked
                .identity_instance
                .canonical
                .to_string_lossy()
                .to_lowercase()
        ),
        format!(
            "m:{}",
            checked
                .identity_mods
                .canonical
                .to_string_lossy()
                .to_lowercase()
        ),
    ]
}

fn is_active(checked: &CheckedTarget) -> bool {
    let keys = active_keys(checked);
    let set = active_set().lock().unwrap_or_else(|e| e.into_inner());
    keys.iter().any(|k| set.contains(k))
}

struct ActiveGuard {
    keys: Vec<String>,
}

impl ActiveGuard {
    fn acquire(checked: &CheckedTarget) -> Result<Self, String> {
        let keys = active_keys(checked);
        let mut set = active_set().lock().unwrap_or_else(|e| e.into_inner());
        if keys.iter().any(|k| set.contains(k)) {
            return Err("有正在进行的批量操作，请稍后再试".into());
        }
        for key in &keys {
            set.insert(key.clone());
        }
        Ok(Self { keys })
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut set = active_set().lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            set.remove(key);
        }
    }
}

#[cfg(test)]
type TestItemHook = Box<dyn FnMut(&Path, usize)>;

#[cfg(test)]
thread_local! {
    static TEST_ITEM_HOOK: std::cell::RefCell<Option<TestItemHook>> =
        const { std::cell::RefCell::new(None) };
}

fn notify_test_item(tx_dir: &Path, seq: usize) {
    #[cfg(test)]
    {
        TEST_ITEM_HOOK.with(|hook| {
            if let Some(f) = hook.borrow_mut().as_mut() {
                f(tx_dir, seq);
            }
        });
    }
    #[cfg(not(test))]
    {
        let _ = (tx_dir, seq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modrinth as mr;
    use sha1::Sha1;
    use std::io::Cursor;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex as StdMutex};

    fn sha1_hex(bytes: &[u8]) -> String {
        use sha1::Digest as _;
        let mut h = Sha1::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    fn sha512_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        let mut h = sha2::Sha512::new();
        h.update(bytes);
        format!("{:x}", h.finalize())
    }

    fn jar(id: &str, version: &str, extra: &str) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file("fabric.mod.json", opts).unwrap();
            w.write_all(format!(r#"{{"id":"{id}","version":"{version}"}}"#).as_bytes())
                .unwrap();
            w.start_file("payload.txt", opts).unwrap();
            w.write_all(format!("{id}-{version}-{extra}").as_bytes())
                .unwrap();
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    fn mr_file(name: &str, bytes: &[u8], url: &str) -> mr::File {
        let mut hashes = HashMap::new();
        hashes.insert("sha1".to_string(), sha1_hex(bytes));
        hashes.insert("sha512".to_string(), sha512_hex(bytes));
        mr::File {
            url: url.to_string(),
            filename: name.to_string(),
            size: bytes.len() as u64,
            hashes,
            primary: true,
        }
    }

    fn version_of(
        project: &str,
        id: &str,
        number: &str,
        date: &str,
        files: Vec<mr::File>,
        deps: Vec<mr::Dep>,
    ) -> mr::Version {
        mr::Version {
            id: id.to_string(),
            project_id: project.to_string(),
            name: number.to_string(),
            version_number: number.to_string(),
            version_type: "release".to_string(),
            date_published: date.to_string(),
            game_versions: vec!["1.21.1".to_string()],
            loaders: vec!["fabric".to_string()],
            files,
            dependencies: deps,
        }
    }

    fn old_version(
        project: &str,
        id: &str,
        number: &str,
        date: &str,
        remote_name: &str,
        bytes: &[u8],
    ) -> mr::Version {
        version_of(
            project,
            id,
            number,
            date,
            vec![mr_file(remote_name, bytes, "")],
            Vec::new(),
        )
    }

    fn dep_required(project: &str, version: Option<&str>) -> mr::Dep {
        mr::Dep {
            version_id: version.map(str::to_string),
            project_id: Some(project.to_string()),
            file_name: None,
            dependency_type: "required".to_string(),
        }
    }

    fn dep_optional(project: &str, version: Option<&str>) -> mr::Dep {
        mr::Dep {
            version_id: version.map(str::to_string),
            project_id: Some(project.to_string()),
            file_name: None,
            dependency_type: "optional".to_string(),
        }
    }

    fn primary_sha(v: &mr::Version) -> String {
        v.files
            .iter()
            .find(|f| f.primary)
            .and_then(|f| f.hashes.get("sha1"))
            .cloned()
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    type ServerFiles = Arc<StdMutex<HashMap<String, Vec<u8>>>>;

    struct TestServer {
        base: String,
        files: ServerFiles,
    }

    impl TestServer {
        async fn start() -> Self {
            let files: ServerFiles = Arc::new(StdMutex::new(HashMap::new()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let shared = files.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let files = shared.clone();
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = [0u8; 4096];
                        let mut req = Vec::new();
                        loop {
                            let Ok(n) = socket.read(&mut buf).await else {
                                return;
                            };
                            if n == 0 {
                                break;
                            }
                            req.extend_from_slice(&buf[..n]);
                            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                            if req.len() > 65536 {
                                break;
                            }
                        }
                        if req.is_empty() {
                            return;
                        }
                        let line_end = req
                            .iter()
                            .position(|&b| b == b'\r' || b == b'\n')
                            .unwrap_or(req.len());
                        let line = String::from_utf8_lossy(&req[..line_end]);
                        let mut parts = line.split_whitespace();
                        let _method = parts.next().unwrap_or("");
                        let raw_path = parts.next().unwrap_or("/");
                        let key = raw_path
                            .trim_start_matches('/')
                            .split('?')
                            .next()
                            .unwrap_or("")
                            .to_string();
                        let body = files.lock().unwrap().get(&key).cloned();
                        let response = match body {
                            Some(bytes) => {
                                let mut out = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    bytes.len()
                                )
                                .into_bytes();
                                out.extend_from_slice(&bytes);
                                out
                            }
                            None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec(),
                        };
                        let _ = socket.write_all(&response).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self {
                base: format!("http://{addr}"),
                files,
            }
        }

        fn put(&self, key: &str, bytes: Vec<u8>) {
            self.files
                .lock()
                .unwrap()
                .insert(key.to_string(), bytes);
        }

        fn url(&self, key: &str) -> String {
            format!("{}/{}", self.base, key)
        }
    }

    struct MockSource {
        lookup: HashMap<String, mr::Version>,
        projects: HashMap<String, Vec<mr::Version>>,
    }

    impl Source for MockSource {
        fn lookup<'a>(
            &'a self,
            _ua: &'a str,
            hashes: &'a [String],
        ) -> BoxFut<'a, HashMap<String, mr::Version>> {
            Box::pin(async move {
                let mut out = HashMap::new();
                for h in hashes {
                    let key = h.to_ascii_lowercase();
                    if let Some(v) = self.lookup.get(&key) {
                        out.insert(key, v.clone());
                    }
                }
                Ok(out)
            })
        }

        fn version_list<'a>(
            &'a self,
            _ua: &'a str,
            project: &'a str,
            _mc: &'a str,
            _loader: &'a str,
        ) -> BoxFut<'a, Vec<mr::Version>> {
            Box::pin(async move {
                Ok(self.projects.get(project).cloned().unwrap_or_default())
            })
        }

        fn dep_versions<'a>(
            &'a self,
            _ua: &'a str,
            project: &'a str,
            _mc: &'a str,
            _loader: &'a str,
        ) -> BoxFut<'a, Vec<ModFile>> {
            Box::pin(async move {
                Ok(self
                    .projects
                    .get(project)
                    .map(|list| {
                        list.iter()
                            .filter_map(|v| mr::file_of(v).map(|f| ModFile::mr(v, &f)))
                            .collect()
                    })
                    .unwrap_or_default())
            })
        }

        fn ensure_url<'a>(&'a self, file: &'a mut ModFile) -> BoxFut<'a, ()> {
            Box::pin(async move {
                if file.url.trim().is_empty() {
                    Err(format!("{} 没有可用的下载链接", file.fname))
                } else {
                    Ok(())
                }
            })
        }

        fn download<'a>(
            &'a self,
            tasks: Vec<net::DlTask>,
            prog: &'a net::Progress,
            emitter: &'a report::Emitter,
        ) -> BoxFut<'a, ()> {
            Box::pin(async move { net::download_all(Some(emitter.clone()), tasks, prog, 2).await })
        }
    }

    struct Fixture {
        root: PathBuf,
        instance: PathBuf,
        mods: PathBuf,
        target: Target,
        server: TestServer,
        lookup: HashMap<String, mr::Version>,
        projects: HashMap<String, Vec<mr::Version>>,
    }

    impl Fixture {
        async fn new(tag: &str) -> Self {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../Temp/mods-batch")
                .join(format!("{tag}-{}", uuid::Uuid::new_v4()));
            let instance = root.join("versions/Test");
            let mods = instance.join("mods");
            fs::create_dir_all(&mods).unwrap();
            let target = Target {
                instance_dir: instance.clone(),
                mods_dir: mods.clone(),
                mc: "1.21.1".into(),
                loader: "fabric".into(),
            };
            Self {
                root,
                instance,
                mods,
                target,
                server: TestServer::start().await,
                lookup: HashMap::new(),
                projects: HashMap::new(),
            }
        }

        fn install(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.mods.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }

        fn lookup_only(&mut self, v: mr::Version) {
            let sha = primary_sha(&v);
            self.lookup.insert(sha, v);
        }

        fn project(&mut self, v: mr::Version) {
            let sha = primary_sha(&v);
            self.lookup.insert(sha, v.clone());
            self.projects.entry(v.project_id.clone()).or_default().push(v);
        }

        fn source(&self) -> MockSource {
            MockSource {
                lookup: self.lookup.clone(),
                projects: self.projects.clone(),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn new_version(
            &self,
            project: &str,
            id: &str,
            number: &str,
            date: &str,
            remote_name: &str,
            key: &str,
            bytes: &[u8],
            deps: Vec<mr::Dep>,
        ) -> mr::Version {
            self.server.put(key, bytes.to_vec());
            let file = mr_file(remote_name, bytes, &self.server.url(key));
            version_of(project, id, number, date, vec![file], deps)
        }

        fn tx_dirs(&self) -> Vec<PathBuf> {
            let batches = self.instance.join("glaze").join("mod-batches");
            let Ok(rd) = fs::read_dir(&batches) else {
                return Vec::new();
            };
            let mut dirs: Vec<_> = rd.map(|e| e.unwrap().path()).collect();
            dirs.sort();
            dirs
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn key_of(path: &Path) -> String {
        let file = path.file_name().unwrap().to_str().unwrap().to_string();
        let disabled = file.to_ascii_lowercase().ends_with(".jar.disabled");
        let entry = ModEntry {
            id: crate::mc::mods::mod_id(path),
            file,
            path: path.to_path_buf(),
            disabled,
            ..Default::default()
        };
        updates::lock_key(&entry)
    }

    fn pick(path: &Path, project: &str, version_id: &str) -> Pick {
        Pick {
            path: path.to_path_buf(),
            project_id: project.to_string(),
            version_id: version_id.to_string(),
            lock_key: key_of(path),
        }
    }

    fn set_item_hook<F>(f: F)
    where
        F: FnMut(&Path, usize) + 'static,
    {
        super::TEST_ITEM_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(f));
        });
    }

    fn clear_item_hook() {
        super::TEST_ITEM_HOOK.with(|hook| {
            *hook.borrow_mut() = None;
        });
    }

    async fn preview_fx(fx: &Fixture, picks: Vec<Pick>) -> Result<Preview, String> {
        let src = fx.source();
        let prog = net::Progress::new("测试预览");
        preview_core(&src, fx.target.clone(), picks, "ua", &prog).await
    }

    async fn apply_with(plan: BatchPlan, prog: net::Progress) -> Result<(), String> {
        let src = MockSource {
            lookup: HashMap::new(),
            projects: HashMap::new(),
        };
        let emitter = report::Emitter::new(|_, _| {});
        apply_core(&src, plan, &prog, &emitter).await
    }

    async fn apply_plan(plan: BatchPlan) -> Result<(), String> {
        apply_with(plan, net::Progress::new("提交测试")).await
    }

    async fn simple_fixture(tag: &str) -> (Fixture, PathBuf, Vec<u8>, Vec<u8>) {
        let mut fx = Fixture::new(tag).await;
        let old = jar("mod_a", "1.0", "old");
        let new = jar("mod_a", "2.0", "new");
        let path = fx.install("a-1.0.jar", &old);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new,
            Vec::new(),
        );
        fx.project(va2);
        (fx, path, old, new)
    }

    struct TwoRoots {
        fx: Fixture,
        a_path: PathBuf,
        b_path: PathBuf,
        old_a: Vec<u8>,
        old_b: Vec<u8>,
    }

    async fn two_roots(tag: &str) -> TwoRoots {
        let mut fx = Fixture::new(tag).await;
        let old_a = jar("mod_a", "1.0", "old");
        let old_b = jar("mod_b", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let new_b = jar("mod_b", "2.0", "new");
        let a_path = fx.install("a-1.0.jar", &old_a);
        let b_path = fx.install("b-1.0.jar", &old_b);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        fx.lookup_only(old_version(
            "projb",
            "vb1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "b-1.0.jar",
            &old_b,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            Vec::new(),
        );
        fx.project(va2);
        let vb2 = fx.new_version(
            "projb",
            "vb2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "b-2.0.jar",
            "b2",
            &new_b,
            Vec::new(),
        );
        fx.project(vb2);
        TwoRoots {
            fx,
            a_path,
            b_path,
            old_a,
            old_b,
        }
    }

    fn two_picks(t: &TwoRoots) -> Vec<Pick> {
        vec![
            pick(&t.a_path, "proja", "va2"),
            pick(&t.b_path, "projb", "vb2"),
        ]
    }

    #[tokio::test]
    async fn two_roots_dedupe_shared_dep_and_undo_restores_everything() {
        let mut fx = Fixture::new("shared-dep").await;
        let old_a = jar("mod_a", "1.0", "old");
        let old_b = jar("mod_b", "1.0", "old");
        let unrelated = jar("other", "1.0", "keep");
        let new_a = jar("mod_a", "2.0", "new");
        let new_b = jar("mod_b", "2.0", "new");
        let dep_c = jar("mod_c", "3.0", "dep");
        let a_path = fx.install("a-1.0.jar", &old_a);
        let b_path = fx.install("b-1.0.jar", &old_b);
        let other_path = fx.install("other.jar", &unrelated);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        fx.lookup_only(old_version(
            "projb",
            "vb1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "b-1.0.jar",
            &old_b,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            vec![
                dep_required("projc", Some("vc1")),
                dep_optional("projopt", None),
            ],
        );
        fx.project(va2);
        let vb2 = fx.new_version(
            "projb",
            "vb2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "b-2.0.jar",
            "b2",
            &new_b,
            vec![dep_required("projc", None)],
        );
        fx.project(vb2);
        let vc1 = fx.new_version(
            "projc",
            "vc1",
            "3.0",
            "2025-02-01T00:00:00Z",
            "c-3.0.jar",
            "c1",
            &dep_c,
            Vec::new(),
        );
        fx.project(vc1);

        let pv = preview_fx(
            &fx,
            vec![pick(&a_path, "proja", "va2"), pick(&b_path, "projb", "vb2")],
        )
        .await
        .unwrap();
        assert!(pv.conflicts.is_empty(), "{:?}", pv.conflicts);
        assert_eq!(pv.added, ["c-3.0.jar"]);
        assert_eq!(pv.replaced, ["a-1.0.jar", "b-1.0.jar"]);
        let plan = pv.plan.unwrap();
        apply_plan(plan).await.unwrap();
        assert!(!a_path.exists());
        assert!(!b_path.exists());
        assert_eq!(fs::read(fx.mods.join("a-2.0.jar")).unwrap(), new_a);
        assert_eq!(fs::read(fx.mods.join("b-2.0.jar")).unwrap(), new_b);
        assert_eq!(fs::read(fx.mods.join("c-3.0.jar")).unwrap(), dep_c);
        assert_eq!(fs::read(&other_path).unwrap(), unrelated);
        assert!(can_undo(&fx.target).unwrap());

        let dirs = fx.tx_dirs();
        assert_eq!(dirs.len(), 1);
        let raw: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dirs[0].join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["schema"], 1);
        let expected_instance = fx
            .instance
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(raw["instance"].as_str(), Some(expected_instance.as_str()));

        undo(&fx.target).unwrap();
        assert_eq!(fs::read(&a_path).unwrap(), old_a);
        assert_eq!(fs::read(&b_path).unwrap(), old_b);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!fx.mods.join("b-2.0.jar").exists());
        assert!(!fx.mods.join("c-3.0.jar").exists());
        assert_eq!(fs::read(&other_path).unwrap(), unrelated);
        assert!(!can_undo(&fx.target).unwrap());
        assert_eq!(fs::read_dir(&fx.mods).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn mutual_dependencies_and_cycles_use_selected_roots() {
        let mut fx = Fixture::new("cycles").await;
        let old_a = jar("mod_a", "1.0", "old");
        let old_b = jar("mod_b", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let new_b = jar("mod_b", "2.0", "new");
        let dep_d = jar("mod_d", "1.0", "dep");
        let a_path = fx.install("a-1.0.jar", &old_a);
        let b_path = fx.install("b-1.0.jar", &old_b);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        fx.lookup_only(old_version(
            "projb",
            "vb1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "b-1.0.jar",
            &old_b,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            vec![
                dep_required("projb", Some("vb2")),
                dep_required("projd", Some("vd1")),
            ],
        );
        fx.project(va2);
        let vb2 = fx.new_version(
            "projb",
            "vb2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "b-2.0.jar",
            "b2",
            &new_b,
            vec![dep_required("proja", Some("va2"))],
        );
        fx.project(vb2);
        let vd1 = fx.new_version(
            "projd",
            "vd1",
            "1.0",
            "2025-02-01T00:00:00Z",
            "d-1.0.jar",
            "d1",
            &dep_d,
            vec![dep_required("proja", Some("va2"))],
        );
        fx.project(vd1);
        let pv = preview_fx(
            &fx,
            vec![pick(&a_path, "proja", "va2"), pick(&b_path, "projb", "vb2")],
        )
        .await
        .unwrap();
        assert!(pv.conflicts.is_empty(), "{:?}", pv.conflicts);
        assert_eq!(pv.added, ["d-1.0.jar"]);
        apply_plan(pv.plan.unwrap()).await.unwrap();
        assert_eq!(fs::read(fx.mods.join("a-2.0.jar")).unwrap(), new_a);
        assert_eq!(fs::read(fx.mods.join("b-2.0.jar")).unwrap(), new_b);
        assert_eq!(fs::read(fx.mods.join("d-1.0.jar")).unwrap(), dep_d);

        // pin conflict between two roots' dependencies
        let mut pin = Fixture::new("pin-conflict").await;
        let old_a = jar("mod_a", "1.0", "old");
        let old_b = jar("mod_b", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let new_b = jar("mod_b", "2.0", "new");
        let c1 = jar("mod_c", "1.0", "c1");
        let c2 = jar("mod_c", "2.0", "c2");
        let a_path = pin.install("a-1.0.jar", &old_a);
        let b_path = pin.install("b-1.0.jar", &old_b);
        pin.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        pin.lookup_only(old_version(
            "projb",
            "vb1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "b-1.0.jar",
            &old_b,
        ));
        let va2 = pin.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            vec![dep_required("projc", Some("vc1"))],
        );
        pin.project(va2);
        let vb2 = pin.new_version(
            "projb",
            "vb2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "b-2.0.jar",
            "b2",
            &new_b,
            vec![dep_required("projc", Some("vc2"))],
        );
        pin.project(vb2);
        let vc1 = pin.new_version(
            "projc",
            "vc1",
            "1.0",
            "2025-02-01T00:00:00Z",
            "c-1.0.jar",
            "c1",
            &c1,
            Vec::new(),
        );
        pin.project(vc1);
        let vc2 = pin.new_version(
            "projc",
            "vc2",
            "2.0",
            "2025-02-02T00:00:00Z",
            "c-2.0.jar",
            "c2",
            &c2,
            Vec::new(),
        );
        pin.project(vc2);
        let pv = preview_fx(
            &pin,
            vec![pick(&a_path, "proja", "va2"), pick(&b_path, "projb", "vb2")],
        )
        .await
        .unwrap();
        assert!(pv.conflicts.iter().any(|c| c.contains("不同版本")), "{:?}", pv.conflicts);
        assert!(pv.plan.is_none());
        assert_eq!(fs::read(&a_path).unwrap(), old_a);
        assert_eq!(fs::read(&b_path).unwrap(), old_b);
    }

    #[tokio::test]
    async fn locked_unknown_and_damaged_locks_are_rejected() {
        let (fx, path, _old, _new) = simple_fixture("locked").await;
        let mut locks = updates::Locks::new();
        locks.insert(key_of(&path));
        updates::save_locks(&fx.instance, &locks).unwrap();
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        assert!(pv.conflicts.iter().any(|c| c.contains("锁定")), "{:?}", pv.conflicts);
        assert!(pv.plan.is_none());
        assert!(path.exists());

        updates::save_locks(&fx.instance, &updates::Locks::new()).unwrap();
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        assert!(pv.plan.is_some());

        let damaged = fx.instance.join("glaze").join("mod-locks.json");
        fs::write(&damaged, b"{bad").unwrap();
        assert!(preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .is_err());

        // Modrinth 未收录
        let unknown = Fixture::new("unknown").await;
        let old = jar("mystery", "1.0", "old");
        let path = unknown.install("mystery.jar", &old);
        let pv = preview_fx(&unknown, vec![pick(&path, "projx", "vx2")])
            .await
            .unwrap();
        assert!(pv.conflicts.iter().any(|c| c.contains("无法确认来源")), "{:?}", pv.conflicts);
        assert!(pv.plan.is_none());
        assert_eq!(fs::read(&path).unwrap(), old);

        // 命中非主文件
        let mut non_primary = Fixture::new("non-primary").await;
        let old = jar("mod_n", "1.0", "old");
        let path = non_primary.install("n-1.0.jar", &old);
        let mut f = mr_file("n-1.0.jar", &old, "");
        f.primary = false;
        non_primary.lookup.insert(sha1_hex(&old), version_of(
            "projn",
            "vn1",
            "1.0",
            "2025-01-01T00:00:00Z",
            vec![f],
            Vec::new(),
        ));
        let pv = preview_fx(&non_primary, vec![pick(&path, "projn", "vn2")])
            .await
            .unwrap();
        assert!(
            pv.conflicts.iter().any(|c| c.contains("主文件")),
            "{:?}",
            pv.conflicts
        );
        assert!(pv.plan.is_none());
    }

    #[tokio::test]
    async fn disabled_chinese_prefix_and_same_name_replacements_restore_exact_originals() {
        let mut fx = Fixture::new("names").await;
        let old_a = jar("mod_a", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let old_b = jar("mod_b", "1.0", "old");
        let new_b = jar("mod_b", "2.0", "new");
        let a_path = fx.install("[中文] alpha-1.0.jar.disabled", &old_a);
        let b_path = fx.install("same.jar", &old_b);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "alpha-1.0.jar",
            &old_a,
        ));
        fx.lookup_only(old_version(
            "projb",
            "vb1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "same.jar",
            &old_b,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "alpha-2.0.jar",
            "a2",
            &new_a,
            Vec::new(),
        );
        fx.project(va2);
        let vb2 = fx.new_version(
            "projb",
            "vb2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "same.jar",
            "b2",
            &new_b,
            Vec::new(),
        );
        fx.project(vb2);
        let pv = preview_fx(
            &fx,
            vec![pick(&a_path, "proja", "va2"), pick(&b_path, "projb", "vb2")],
        )
        .await
        .unwrap();
        assert!(pv.conflicts.is_empty(), "{:?}", pv.conflicts);
        apply_plan(pv.plan.unwrap()).await.unwrap();
        assert!(!a_path.exists());
        let new_a_path = fx.mods.join("[中文] alpha-2.0.jar.disabled");
        assert_eq!(fs::read(&new_a_path).unwrap(), new_a);
        assert_eq!(fs::read(&b_path).unwrap(), new_b);
        undo(&fx.target).unwrap();
        assert_eq!(fs::read(&a_path).unwrap(), old_a);
        assert_eq!(fs::read(&b_path).unwrap(), old_b);
        assert!(!new_a_path.exists());
        assert_eq!(fs::read_dir(&fx.mods).unwrap().count(), 2);

        // 两个项目目标同名必须阻断
        let mut dup = Fixture::new("dup-name").await;
        let old_p = jar("mod_p", "1.0", "old");
        let old_q = jar("mod_q", "1.0", "old");
        let new_p = jar("mod_p", "2.0", "new");
        let new_q = jar("mod_q", "2.0", "new");
        let p_path = dup.install("p-1.0.jar", &old_p);
        let q_path = dup.install("q-1.0.jar", &old_q);
        dup.lookup_only(old_version(
            "projp",
            "vp1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "p-1.0.jar",
            &old_p,
        ));
        dup.lookup_only(old_version(
            "projq",
            "vq1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "q-1.0.jar",
            &old_q,
        ));
        let vp2 = dup.new_version(
            "projp",
            "vp2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "shared-new.jar",
            "p2",
            &new_p,
            Vec::new(),
        );
        dup.project(vp2);
        let vq2 = dup.new_version(
            "projq",
            "vq2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "shared-new.jar",
            "q2",
            &new_q,
            Vec::new(),
        );
        dup.project(vq2);
        let pv = preview_fx(
            &dup,
            vec![pick(&p_path, "projp", "vp2"), pick(&q_path, "projq", "vq2")],
        )
        .await
        .unwrap();
        assert!(
            pv.conflicts.iter().any(|c| c.contains("同名")),
            "{:?}",
            pv.conflicts
        );
        assert!(pv.plan.is_none());
        assert_eq!(fs::read(&p_path).unwrap(), old_p);
        assert_eq!(fs::read(&q_path).unwrap(), old_q);
    }

    #[tokio::test]
    async fn preview_changes_in_files_locks_or_directory_identity_reject_apply() {
        let (fx, path, _old, _new) = simple_fixture("preview-file").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let plan = pv.plan.unwrap();
        fs::write(&path, b"changed").unwrap();
        let err = apply_plan(plan).await.unwrap_err();
        assert!(err.contains("变化"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"changed");
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!can_undo(&fx.target).unwrap());

        let (fx, path, _old, _new) = simple_fixture("preview-lock").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let plan = pv.plan.unwrap();
        let mut locks = updates::Locks::new();
        locks.insert("mod:other".to_string());
        updates::save_locks(&fx.instance, &locks).unwrap();
        let err = apply_plan(plan).await.unwrap_err();
        assert!(err.contains("锁定"), "{err}");
        assert!(path.exists());
        assert!(!fx.mods.join("a-2.0.jar").exists());

        let (fx, path, old, _new) = simple_fixture("preview-path").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let plan = pv.plan.unwrap();
        let moved = fx.root.join("mods-moved");
        fs::rename(&fx.mods, &moved).unwrap();
        fs::create_dir(&fx.mods).unwrap();
        fs::write(&path, &old).unwrap();
        let err = apply_plan(plan).await.unwrap_err();
        assert!(
            err.contains("身份") || err.contains("变化"),
            "{err}"
        );
        assert!(!fx.mods.join("a-2.0.jar").exists());
    }

    #[tokio::test]
    async fn second_item_failure_rolls_back_first_item_in_reverse() {
        let t = two_roots("second-fail").await;
        let pv = preview_fx(&t.fx, two_picks(&t)).await.unwrap();
        let plan = pv.plan.unwrap();
        set_item_hook(|tx_dir, seq| {
            if seq == 0 {
                let _ = fs::remove_file(tx_dir.join("stage").join("0001.jar"));
            }
        });
        let err = apply_plan(plan).await.unwrap_err();
        clear_item_hook();
        assert!(err.contains("放置新文件"), "{err}");
        assert_eq!(fs::read(&t.a_path).unwrap(), t.old_a);
        assert_eq!(fs::read(&t.b_path).unwrap(), t.old_b);
        assert!(!t.fx.mods.join("a-2.0.jar").exists());
        assert!(!t.fx.mods.join("b-2.0.jar").exists());
        assert!(!can_undo(&t.fx.target).unwrap());
        assert!(t.fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn cancel_after_first_item_rolls_back_without_responding_to_cancel() {
        let t = two_roots("cancel").await;
        let pv = preview_fx(&t.fx, two_picks(&t)).await.unwrap();
        let plan = pv.plan.unwrap();
        let prog = net::Progress::new("取消测试");
        let cancel_handle = prog.clone();
        set_item_hook(move |_tx, seq| {
            if seq == 0 {
                cancel_handle.cancel.store(true, Ordering::Relaxed);
            }
        });
        let err = apply_with(plan, prog).await.unwrap_err();
        clear_item_hook();
        assert!(err.contains("取消"), "{err}");
        assert_eq!(fs::read(&t.a_path).unwrap(), t.old_a);
        assert_eq!(fs::read(&t.b_path).unwrap(), t.old_b);
        assert!(!t.fx.mods.join("a-2.0.jar").exists());
        assert!(!t.fx.mods.join("b-2.0.jar").exists());
        assert!(!can_undo(&t.fx.target).unwrap());
        assert!(t.fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn wrong_download_hash_aborts_and_cleans_transaction() {
        let (fx, path, old, _new) = simple_fixture("bad-hash").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let plan = pv.plan.unwrap();
        fx.server.put("a2", jar("mod_a", "2.0", "tampered"));
        assert!(apply_plan(plan).await.is_err());
        assert_eq!(fs::read(&path).unwrap(), old);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!can_undo(&fx.target).unwrap());
        assert!(fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn staged_jar_mod_id_collision_blocks_commit() {
        let mut fx = Fixture::new("mod-id").await;
        let old = jar("mod_a", "1.0", "old");
        let new = jar("collide", "2.0", "new");
        let other = jar("collide", "1.0", "other");
        let path = fx.install("a-1.0.jar", &old);
        let other_path = fx.install("other.jar", &other);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new,
            Vec::new(),
        );
        fx.project(va2);
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let err = apply_plan(pv.plan.unwrap()).await.unwrap_err();
        assert!(err.contains("Mod ID"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(fs::read(&other_path).unwrap(), other);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!can_undo(&fx.target).unwrap());
        assert!(fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn undo_rejects_external_changes_backup_tamper_and_lock_change() {
        let mut fx = Fixture::new("undo-ext").await;
        let old = jar("mod_a", "1.0", "old");
        let new = jar("mod_a", "2.0", "new");
        let unrelated = jar("other", "1.0", "keep");
        let path = fx.install("a-1.0.jar", &old);
        let other_path = fx.install("other.jar", &unrelated);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new,
            Vec::new(),
        );
        fx.project(va2);
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        apply_plan(pv.plan.unwrap()).await.unwrap();
        let new_path = fx.mods.join("a-2.0.jar");
        assert!(can_undo(&fx.target).unwrap());

        fs::write(&new_path, b"tampered").unwrap();
        let err = undo(&fx.target).unwrap_err();
        assert!(err.contains("外部改动") || err.contains("修改"), "{err}");
        assert_eq!(fs::read(&new_path).unwrap(), b"tampered");
        assert!(can_undo(&fx.target).unwrap());
        fs::write(&new_path, &new).unwrap();

        fs::write(&other_path, b"tampered-other").unwrap();
        let err = undo(&fx.target).unwrap_err();
        assert!(err.contains("外部改动"), "{err}");
        fs::write(&other_path, &unrelated).unwrap();

        let dirs = fx.tx_dirs();
        assert_eq!(dirs.len(), 1);
        let backup = dirs[0].join("backup").join("a-1.0.jar");
        let backup_bytes = fs::read(&backup).unwrap();
        fs::write(&backup, b"tampered-backup").unwrap();
        let err = undo(&fx.target).unwrap_err();
        assert!(err.contains("备份"), "{err}");
        assert_eq!(fs::read(&new_path).unwrap(), new);
        fs::write(&backup, &backup_bytes).unwrap();

        let mut locks = updates::Locks::new();
        locks.insert("mod:blocked".to_string());
        updates::save_locks(&fx.instance, &locks).unwrap();
        let err = undo(&fx.target).unwrap_err();
        assert!(err.contains("锁定"), "{err}");
        fs::remove_file(fx.instance.join("glaze").join("mod-locks.json")).unwrap();

        undo(&fx.target).unwrap();
        assert_eq!(fs::read(&path).unwrap(), old);
        assert!(!new_path.exists());
        assert_eq!(fs::read(&other_path).unwrap(), unrelated);
        assert!(!can_undo(&fx.target).unwrap());
        assert!(fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn recover_finishes_interrupted_rollback_and_ignores_other_instance() {
        let t = two_roots("recover").await;
        let pv = preview_fx(&t.fx, two_picks(&t)).await.unwrap();
        let plan = pv.plan.unwrap();
        let blocker = t.a_path.clone();
        let hook_blocker = blocker.clone();
        set_item_hook(move |tx_dir, seq| {
            if seq == 0 {
                let _ = fs::remove_file(tx_dir.join("stage").join("0001.jar"));
                let _ = fs::create_dir(&hook_blocker);
            }
        });
        let err = apply_plan(plan).await.unwrap_err();
        clear_item_hook();
        assert!(err.contains("回滚失败"), "{err}");
        let dirs = t.fx.tx_dirs();
        assert_eq!(dirs.len(), 1);
        let tx_dir = dirs[0].clone();
        assert!(err.contains(&tx_dir.display().to_string()), "{err}");
        assert_eq!(fs::read(&t.b_path).unwrap(), t.old_b);
        assert!(!t.fx.mods.join("a-2.0.jar").exists());
        assert!(!t.fx.mods.join("b-2.0.jar").exists());
        assert!(blocker.is_dir());
        let backup = tx_dir.join("backup").join("a-1.0.jar");
        assert!(backup.is_file());

        // 其他实例的未完成批次不能被触碰
        let other_dir = t.fx.instance.join("glaze").join("mod-batches").join("other-tx");
        fs::create_dir_all(other_dir.join("backup")).unwrap();
        fs::write(other_dir.join("backup").join("keep.jar"), b"keep").unwrap();
        let zero40 = "0".repeat(40);
        let other_manifest = serde_json::json!({
            "schema": 1,
            "tx_id": "other-tx",
            "instance": "other-instance",
            "mods_dir": "other-mods",
            "mc": "1.21.1",
            "loader": "fabric",
            "status": "prepared",
            "created_at": 1,
            "locks": [],
            "items": [{
                "kind": "replace",
                "state": "pending",
                "old_name": "keep.jar",
                "old_sha1": zero40.clone(),
                "old_size": 4,
                "new_name": "keep.jar",
                "new_sha1": zero40,
                "new_size": 4,
                "staged": "0000.jar",
                "project_id": "p",
                "version_id": "v"
            }],
            "after": []
        });
        fs::write(
            other_dir.join("manifest.json"),
            serde_json::to_vec(&other_manifest).unwrap(),
        )
        .unwrap();

        let err = recover(&t.fx.target).unwrap_err();
        assert!(err.contains(&tx_dir.display().to_string()), "{err}");
        assert!(backup.is_file());
        assert!(other_dir.join("manifest.json").is_file());
        assert_eq!(fs::read(other_dir.join("backup").join("keep.jar")).unwrap(), b"keep");

        fs::remove_dir(&blocker).unwrap();
        recover(&t.fx.target).unwrap();
        assert_eq!(fs::read(&t.a_path).unwrap(), t.old_a);
        assert_eq!(fs::read(&t.b_path).unwrap(), t.old_b);
        assert!(!t.fx.mods.join("a-2.0.jar").exists());
        assert!(!t.fx.mods.join("b-2.0.jar").exists());
        assert!(t.fx.tx_dirs().iter().all(|d| d.file_name().and_then(|s| s.to_str()) == Some("other-tx")));
        assert!(other_dir.join("manifest.json").is_file());
        assert_eq!(fs::read(other_dir.join("backup").join("keep.jar")).unwrap(), b"keep");
        assert!(!can_undo(&t.fx.target).unwrap());
        assert_eq!(fs::read_dir(&t.fx.mods).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_locked_old_file_is_not_replaced_and_stays_intact() {
        use std::os::windows::fs::OpenOptionsExt;
        let (fx, path, old, _new) = simple_fixture("locked-file").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let plan = pv.plan.unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let err = apply_plan(plan).await.unwrap_err();
        assert!(err.contains("占用"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), old);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!can_undo(&fx.target).unwrap());
        assert!(fx.tx_dirs().is_empty());
        drop(lock);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn undo_failure_keeps_backup_and_can_be_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = two_roots("undo-retry").await;
        let pv = preview_fx(&t.fx, two_picks(&t)).await.unwrap();
        apply_plan(pv.plan.unwrap()).await.unwrap();
        assert!(can_undo(&t.fx.target).unwrap());
        let dirs = t.fx.tx_dirs();
        assert_eq!(dirs.len(), 1);
        let tx_dir = dirs[0].clone();
        let backup_b = tx_dir.join("backup").join("b-1.0.jar");
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&backup_b)
            .unwrap();
        let err = undo(&t.fx.target).unwrap_err();
        assert!(err.contains("撤销失败"), "{err}");
        assert!(backup_b.is_file());
        assert_eq!(fs::read(&t.a_path).unwrap(), t.old_a);
        assert!(!t.b_path.exists());
        assert!(!t.fx.mods.join("a-2.0.jar").exists());
        assert!(!t.fx.mods.join("b-2.0.jar").exists());
        assert!(can_undo(&t.fx.target).unwrap());
        drop(lock);
        undo(&t.fx.target).unwrap();
        assert_eq!(fs::read(&t.a_path).unwrap(), t.old_a);
        assert_eq!(fs::read(&t.b_path).unwrap(), t.old_b);
        assert!(!can_undo(&t.fx.target).unwrap());
        assert!(t.fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn required_dependency_disabled_or_reused_is_handled() {
        // 必需依赖已禁用：阻断预览且不改文件
        let mut fx = Fixture::new("dep-disabled").await;
        let old_a = jar("mod_a", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let old_c = jar("mod_c", "1.0", "old");
        let a_path = fx.install("a-1.0.jar", &old_a);
        let c_path = fx.install("c-1.0.jar.disabled", &old_c);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        let vc1 = fx.new_version(
            "projc",
            "vc1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "c-1.0.jar",
            "c1old",
            &old_c,
            Vec::new(),
        );
        fx.project(vc1);
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            vec![dep_required("projc", None)],
        );
        fx.project(va2);
        let pv = preview_fx(&fx, vec![pick(&a_path, "proja", "va2")])
            .await
            .unwrap();
        assert!(
            pv.conflicts.iter().any(|c| c.contains("禁用")),
            "{:?}",
            pv.conflicts
        );
        assert!(pv.plan.is_none());
        assert_eq!(fs::read(&c_path).unwrap(), old_c);
        assert_eq!(fs::read(&a_path).unwrap(), old_a);

        // 已安装且启用的兼容前置复用，不改动
        let mut reuse = Fixture::new("dep-reuse").await;
        let old_a = jar("mod_a", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let old_c = jar("mod_c", "1.0", "old");
        let a_path = reuse.install("a-1.0.jar", &old_a);
        let c_path = reuse.install("c-1.0.jar", &old_c);
        let c_modified = fs::metadata(&c_path).unwrap().modified().unwrap();
        reuse.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        let vc1 = reuse.new_version(
            "projc",
            "vc1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "c-1.0.jar",
            "c1old",
            &old_c,
            Vec::new(),
        );
        reuse.project(vc1);
        let va2 = reuse.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            vec![dep_required("projc", None)],
        );
        reuse.project(va2);
        let pv = preview_fx(&reuse, vec![pick(&a_path, "proja", "va2")])
            .await
            .unwrap();
        assert!(pv.conflicts.is_empty(), "{:?}", pv.conflicts);
        assert!(pv.added.is_empty());
        apply_plan(pv.plan.unwrap()).await.unwrap();
        assert_eq!(fs::read(&c_path).unwrap(), old_c);
        assert_eq!(fs::metadata(&c_path).unwrap().modified().unwrap(), c_modified);
        assert_eq!(fs::read(reuse.mods.join("a-2.0.jar")).unwrap(), new_a);
        undo(&reuse.target).unwrap();
        assert_eq!(fs::read(&a_path).unwrap(), old_a);
        assert_eq!(fs::read(&c_path).unwrap(), old_c);
        assert_eq!(fs::metadata(&c_path).unwrap().modified().unwrap(), c_modified);
    }

    #[tokio::test]
    async fn unpublished_added_dependency_with_external_same_hash_is_kept_on_rollback() {
        let mut fx = Fixture::new("ext-same-hash").await;
        let old_a = jar("mod_a", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let dep_c = jar("mod_c", "3.0", "c");
        let dep_d = jar("mod_d", "3.0", "d");
        let a_path = fx.install("a-1.0.jar", &old_a);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            vec![
                dep_required("projc", Some("vc1")),
                dep_required("projd", Some("vd1")),
            ],
        );
        fx.project(va2);
        let vc1 = fx.new_version(
            "projc",
            "vc1",
            "3.0",
            "2025-02-01T00:00:00Z",
            "c-3.0.jar",
            "c1",
            &dep_c,
            Vec::new(),
        );
        fx.project(vc1);
        let vd1 = fx.new_version(
            "projd",
            "vd1",
            "3.0",
            "2025-02-01T00:00:00Z",
            "d-3.0.jar",
            "d1",
            &dep_d,
            Vec::new(),
        );
        fx.project(vd1);
        let pv = preview_fx(&fx, vec![pick(&a_path, "proja", "va2")])
            .await
            .unwrap();
        assert!(pv.conflicts.is_empty(), "{:?}", pv.conflicts);
        assert_eq!(pv.added, ["c-3.0.jar", "d-3.0.jar"]);
        let plan = pv.plan.unwrap();
        let external = fx.mods.join("d-3.0.jar");
        let ext_bytes = dep_d.clone();
        set_item_hook(move |_tx, seq| {
            if seq == 0 {
                let _ = fs::write(&external, &ext_bytes);
            }
        });
        let err = apply_plan(plan).await.unwrap_err();
        clear_item_hook();
        assert!(err.contains("放置新增文件"), "{err}");
        assert!(!err.contains("回滚失败"), "{err}");
        assert_eq!(fs::read(fx.mods.join("d-3.0.jar")).unwrap(), dep_d);
        assert!(!fx.mods.join("c-3.0.jar").exists());
        assert_eq!(fs::read(&a_path).unwrap(), old_a);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!can_undo(&fx.target).unwrap());
        assert!(fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn uncertain_unpublished_added_file_is_preserved_with_manifest() {
        let fx = Fixture::new("uncertain-add").await;
        let bytes = jar("mod_c", "3.0", "c");
        let tx_id = uuid::Uuid::new_v4().to_string();
        let batches = fx.instance.join("glaze").join("mod-batches");
        let tx_dir = batches.join(&tx_id);
        fs::create_dir_all(tx_dir.join("stage")).unwrap();
        let manifest = Manifest {
            schema: SCHEMA,
            tx_id: tx_id.clone(),
            instance: fx
                .instance
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            mods_dir: fx
                .mods
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            mc: "1.21.1".into(),
            loader: "fabric".into(),
            status: "prepared".into(),
            created_at: 1,
            locks: Vec::new(),
            lock_raw: None,
            items: vec![Item::Added {
                state: "pending".into(),
                name: "c-3.0.jar".into(),
                sha1: sha1_hex(&bytes),
                size: bytes.len() as u64,
                sha512: None,
                staged: "0000.jar".into(),
                project_id: "projc".into(),
                version_id: "vc1".into(),
            }],
            after: Vec::new(),
        };
        save_manifest(&tx_dir, &manifest).unwrap();
        let ext = fx.mods.join("c-3.0.jar");
        fs::write(&ext, &bytes).unwrap();
        let err = recover(&fx.target).unwrap_err();
        assert!(err.contains("无法确认"), "{err}");
        assert!(err.contains(&tx_dir.display().to_string()), "{err}");
        assert_eq!(fs::read(&ext).unwrap(), bytes);
        assert!(tx_dir.join("manifest.json").is_file());
    }

    #[tokio::test]
    async fn recover_respects_locks_when_resuming_undo() {
        let (fx, path, old, new) = simple_fixture("recover-undo-lock").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        apply_plan(pv.plan.unwrap()).await.unwrap();
        let dirs = fx.tx_dirs();
        assert_eq!(dirs.len(), 1);
        let tx_dir = dirs[0].clone();
        let mut manifest = load_manifest(&tx_dir).unwrap();
        manifest.status = "undo_failed".into();
        save_manifest(&tx_dir, &manifest).unwrap();
        let mut locks = updates::Locks::new();
        locks.insert("mod:mod_a".to_string());
        updates::save_locks(&fx.instance, &locks).unwrap();
        let err = recover(&fx.target).unwrap_err();
        assert!(err.contains("锁定"), "{err}");
        assert_eq!(fs::read(fx.mods.join("a-2.0.jar")).unwrap(), new);
        assert!(!path.exists());
        assert!(tx_dir.join("backup").join("a-1.0.jar").is_file());
        assert!(can_undo(&fx.target).unwrap());
        fs::remove_file(fx.instance.join("glaze").join("mod-locks.json")).unwrap();
        recover(&fx.target).unwrap();
        assert_eq!(fs::read(&path).unwrap(), old);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(fx.tx_dirs().is_empty());
        assert!(!can_undo(&fx.target).unwrap());
    }

    #[tokio::test]
    async fn recover_cleans_only_confirmed_own_orphan_and_keeps_unrelated_dirs() {
        let fx = Fixture::new("orphan-dirs").await;
        let batches = fx.instance.join("glaze").join("mod-batches");
        let user = batches.join("user-notes");
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join("keep.txt"), b"keep").unwrap();
        let fake = batches.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&fake).unwrap();
        fs::write(fake.join("notes.txt"), b"notes").unwrap();
        let empty_uuid = batches.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&empty_uuid).unwrap();
        let foreign_id = uuid::Uuid::new_v4().to_string();
        let foreign_tx = batches.join(&foreign_id);
        fs::create_dir_all(&foreign_tx).unwrap();
        let foreign_manifest = serde_json::json!({
            "schema": 1,
            "tx_id": "different-id",
            "instance": "other",
            "mods_dir": "other",
            "mc": "1.21.1",
            "loader": "fabric",
            "status": "prepared",
            "created_at": 1,
            "locks": [],
            "items": [],
            "after": []
        });
        fs::write(
            foreign_tx.join("manifest.json"),
            serde_json::to_vec(&foreign_manifest).unwrap(),
        )
        .unwrap();
        fs::write(foreign_tx.join("keep.txt"), b"keep-tx").unwrap();
        let own_orphan = batches.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(own_orphan.join("stage")).unwrap();
        fs::create_dir_all(own_orphan.join("backup")).unwrap();
        fs::create_dir_all(own_orphan.join("rejected")).unwrap();
        fs::write(own_orphan.join("stage").join("0000.jar"), b"partial").unwrap();
        recover(&fx.target).unwrap();
        assert_eq!(fs::read(user.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(fake.join("notes.txt")).unwrap(), b"notes");
        assert!(empty_uuid.is_dir());
        assert_eq!(fs::read(foreign_tx.join("keep.txt")).unwrap(), b"keep-tx");
        assert!(foreign_tx.join("manifest.json").is_file());
        assert!(!own_orphan.exists());
        assert!(!can_undo(&fx.target).unwrap());
    }

    #[tokio::test]
    async fn failed_apply_rollback_still_restores_originals_even_if_locks_changed() {
        let fx = Fixture::new("rollback-lock").await;
        let old = jar("mod_a", "1.0", "old");
        let new = jar("mod_a", "2.0", "new");
        let old_path = fx.mods.join("a-1.0.jar");
        let new_path = fx.mods.join("a-2.0.jar");
        fs::write(&new_path, &new).unwrap();
        let tx_id = uuid::Uuid::new_v4().to_string();
        let tx_dir = fx
            .instance
            .join("glaze")
            .join("mod-batches")
            .join(&tx_id);
        fs::create_dir_all(tx_dir.join("backup")).unwrap();
        fs::write(tx_dir.join("backup").join("a-1.0.jar"), &old).unwrap();
        let manifest = Manifest {
            schema: SCHEMA,
            tx_id,
            instance: fx
                .instance
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            mods_dir: fx
                .mods
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            mc: "1.21.1".into(),
            loader: "fabric".into(),
            status: "rollback_failed".into(),
            created_at: 1,
            locks: Vec::new(),
            lock_raw: None,
            items: vec![Item::Replace {
                state: "applied".into(),
                old_name: "a-1.0.jar".into(),
                old_sha1: sha1_hex(&old),
                old_size: old.len() as u64,
                old_sha512: None,
                new_name: "a-2.0.jar".into(),
                new_sha1: sha1_hex(&new),
                new_size: new.len() as u64,
                new_sha512: None,
                staged: "0000.jar".into(),
                project_id: "proja".into(),
                version_id: "va2".into(),
            }],
            after: Vec::new(),
        };
        save_manifest(&tx_dir, &manifest).unwrap();
        let mut locks = updates::Locks::new();
        locks.insert("mod:mod_a".to_string());
        updates::save_locks(&fx.instance, &locks).unwrap();
        recover(&fx.target).unwrap();
        assert_eq!(fs::read(&old_path).unwrap(), old);
        assert!(!new_path.exists());
        assert!(!tx_dir.exists());
        assert_eq!(updates::load_locks(&fx.instance).unwrap(), locks);
    }

    #[tokio::test]
    async fn normal_instance_without_mods_supports_can_undo_false_and_recover_ok() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp/mods-batch")
            .join(format!("normal-no-mods-{}", uuid::Uuid::new_v4()));
        let instance = root.join("versions/Normal");
        fs::create_dir_all(&instance).unwrap();
        let target = Target {
            instance_dir: instance.clone(),
            mods_dir: instance.join("mods"),
            mc: "1.21.1".into(),
            loader: "fabric".into(),
        };
        assert!(!can_undo(&target).unwrap());
        recover(&target).unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn disabled_selected_root_cannot_satisfy_other_roots_required_dependency() {
        let mut fx = Fixture::new("disabled-root-dep").await;
        let old_a = jar("mod_a", "1.0", "old");
        let old_b = jar("mod_b", "1.0", "old");
        let new_a = jar("mod_a", "2.0", "new");
        let new_b = jar("mod_b", "2.0", "new");
        let a_path = fx.install("a-1.0.jar.disabled", &old_a);
        let b_path = fx.install("b-1.0.jar", &old_b);
        fx.lookup_only(old_version(
            "proja",
            "va1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "a-1.0.jar",
            &old_a,
        ));
        fx.lookup_only(old_version(
            "projb",
            "vb1",
            "1.0",
            "2025-01-01T00:00:00Z",
            "b-1.0.jar",
            &old_b,
        ));
        let va2 = fx.new_version(
            "proja",
            "va2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "a-2.0.jar",
            "a2",
            &new_a,
            Vec::new(),
        );
        fx.project(va2);
        let vb2 = fx.new_version(
            "projb",
            "vb2",
            "2.0",
            "2025-02-01T00:00:00Z",
            "b-2.0.jar",
            "b2",
            &new_b,
            vec![dep_required("proja", Some("va2"))],
        );
        fx.project(vb2);
        let pv = preview_fx(
            &fx,
            vec![
                pick(&a_path, "proja", "va2"),
                pick(&b_path, "projb", "vb2"),
            ],
        )
        .await
        .unwrap();
        assert!(
            pv.conflicts.iter().any(|c| c.contains("禁用")),
            "{:?}",
            pv.conflicts
        );
        assert!(pv.plan.is_none());
        assert_eq!(fs::read(&a_path).unwrap(), old_a);
        assert_eq!(fs::read(&b_path).unwrap(), old_b);
        assert!(!fx.mods.join("a-2.0.jar.disabled").exists());
        assert!(!fx.mods.join("b-2.0.jar").exists());
    }

    #[tokio::test]
    async fn cancel_after_last_item_before_commit_rolls_back() {
        let (fx, path, old, _new) = simple_fixture("cancel-last").await;
        let pv = preview_fx(&fx, vec![pick(&path, "proja", "va2")])
            .await
            .unwrap();
        let plan = pv.plan.unwrap();
        let prog = net::Progress::new("取消最后一项");
        let cancel_handle = prog.clone();
        set_item_hook(move |_tx, seq| {
            if seq == 0 {
                cancel_handle.cancel.store(true, Ordering::Relaxed);
            }
        });
        let err = apply_with(plan, prog).await.unwrap_err();
        clear_item_hook();
        assert!(err.contains("取消"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), old);
        assert!(!fx.mods.join("a-2.0.jar").exists());
        assert!(!can_undo(&fx.target).unwrap());
        assert!(fx.tx_dirs().is_empty());
    }

    #[tokio::test]
    async fn outside_paths_duplicate_projects_and_links_are_rejected() {
        let (fx, path, _old, _new) = simple_fixture("outside").await;
        let outside = fx.root.join("outside.jar");
        fs::write(&outside, jar("outside", "1", "x")).unwrap();
        let pv = preview_fx(&fx, vec![pick(&outside, "proja", "va2")])
            .await
            .unwrap();
        assert!(pv.conflicts.iter().any(|c| c.contains("越界")), "{:?}", pv.conflicts);
        assert!(pv.plan.is_none());

        let second = fx.install("second.jar", &jar("mod_b", "1.0", "old"));
        let pv = preview_fx(
            &fx,
            vec![
                pick(&path, "proja", "va2"),
                pick(&second, "proja", "va2"),
            ],
        )
        .await
        .unwrap();
        assert!(
            pv.conflicts.iter().any(|c| c.contains("重复选择项目")),
            "{:?}",
            pv.conflicts
        );
        assert!(pv.plan.is_none());

        let link_root = fx.root.join("linktest");
        let outside_dir = link_root.join("outside");
        let instance = link_root.join("instance");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::create_dir_all(&instance).unwrap();
        fs::write(outside_dir.join("a.jar"), jar("mod_a", "1.0", "old")).unwrap();
        let mods_link = instance.join("mods");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:GLAZE_TEST_LINK -Target $env:GLAZE_TEST_TARGET | Out-Null",
                ])
                .env("GLAZE_TEST_LINK", &mods_link)
                .env("GLAZE_TEST_TARGET", &outside_dir)
                .status()
                .expect("创建测试联接点");
            assert!(status.success());
            let target = Target {
                instance_dir: instance.clone(),
                mods_dir: mods_link.clone(),
                mc: "1.21.1".into(),
                loader: "fabric".into(),
            };
            let src = MockSource {
                lookup: HashMap::new(),
                projects: HashMap::new(),
            };
            let prog = net::Progress::new("链接测试");
            let err = preview_core(&src, target, Vec::new(), "ua", &prog)
                .await
                .err()
                .expect("链接目录应被拒绝");
            assert!(
                err.contains("链接") || err.contains("联接点"),
                "{err}"
            );
            fs::remove_dir(&mods_link).unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_dir, &mods_link).unwrap();
            let target = Target {
                instance_dir: instance.clone(),
                mods_dir: mods_link.clone(),
                mc: "1.21.1".into(),
                loader: "fabric".into(),
            };
            let src = MockSource {
                lookup: HashMap::new(),
                projects: HashMap::new(),
            };
            let prog = net::Progress::new("链接测试");
            let err = preview_core(&src, target, Vec::new(), "ua", &prog)
                .await
                .err()
                .expect("链接目录应被拒绝");
            assert!(
                err.contains("链接") || err.contains("联接点"),
                "{err}"
            );
            fs::remove_file(&mods_link).unwrap();
        }
    }
}
