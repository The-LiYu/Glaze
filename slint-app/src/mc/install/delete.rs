use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::validate_name;

const RECONFIRM_ERROR: &str = "删除计划已过期：实例或存档发生变化，请重新确认";

type Tree = BTreeMap<PathBuf, Node>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Dir,
    File {
        size: u64,
        mtime: Option<SystemTime>,
        sha: [u8; 32],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    root: PathBuf,
    target: PathBuf,
    json_sha: [u8; 32],
    json_size: u64,
    dir_id: (u64, u64),
    target_created: Option<SystemTime>,
    target_modified: Option<SystemTime>,
}

#[derive(Debug)]
struct Snapshot {
    saves: Vec<String>,
    identity: Identity,
    tree: Tree,
}

/// 删除实例前的只读计划快照。丢弃即取消；确认时再复核，变化需重新生成计划。
#[derive(Debug)]
pub(crate) struct DeletePlan {
    game_root: PathBuf,
    id: String,
    target: PathBuf,
    handle: Option<fs::File>,
    snapshot: Snapshot,
}

impl DeletePlan {
    #[allow(dead_code)]
    pub(crate) fn game_root(&self) -> &Path {
        &self.game_root
    }

    #[allow(dead_code)]
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    #[allow(dead_code)]
    pub(crate) fn saves(&self) -> &[String] {
        &self.snapshot.saves
    }
}

/// 测试/故障注入钩子；正式路径使用默认值。
#[derive(Default)]
struct Faults {
    free_bytes: Option<u64>,
    write_fail_at: Option<usize>,
    verify_fail: bool,
    remove_fail: bool,
    mutate_source_after_backup: bool,
    tamper_backup: bool,
    replace_backup: bool,
    after_verify_new_world: bool,
    after_verify_replace_instance: bool,
}

pub(crate) fn plan_delete_version(game_root: &Path, id: &str) -> Result<DeletePlan, String> {
    validate_id(id)?;
    let game_root = absolute_root(game_root)?;
    let inspected = inspect(&game_root, id)?;
    Ok(DeletePlan {
        game_root,
        id: id.to_string(),
        target: inspected.target,
        handle: Some(inspected.handle),
        snapshot: Snapshot {
            saves: inspected.saves,
            identity: inspected.identity,
            tree: inspected.tree,
        },
    })
}

pub(crate) fn delete_version(plan: DeletePlan) -> Result<Option<PathBuf>, String> {
    delete_version_with(plan, &Faults::default())
}

fn delete_version_with(mut plan: DeletePlan, faults: &Faults) -> Result<Option<PathBuf>, String> {
    validate_id(&plan.id)?;
    {
        let inspected = inspect(&plan.game_root, &plan.id)?;
        if inspected.target != plan.target
            || inspected.identity != plan.snapshot.identity
            || inspected.saves != plan.snapshot.saves
            || inspected.tree != plan.snapshot.tree
        {
            return Err(RECONFIRM_ERROR.into());
        }
    }
    let target = plan.target.clone();
    if plan.snapshot.saves.is_empty() {
        verify_current_identity(&plan)?;
        drop(plan.handle.take());
        if faults.remove_fail {
            return Err(format!("删除实例目录失败：模拟失败（目标：{}）", target.display()));
        }
        fs::remove_dir_all(&target).map_err(|e| {
            format!("删除实例目录失败：{e}（目标：{}）", target.display())
        })?;
        return Ok(None);
    }

    let need: u64 = plan
        .snapshot
        .tree
        .values()
        .filter_map(|n| match n {
            Node::File { size, .. } => Some(*size),
            Node::Dir => None,
        })
        .fold(0u64, u64::saturating_add);
    if let Some(free) = available_bytes(&plan.game_root, faults) {
        if free < need {
            return Err(format!(
                "磁盘空间不足，无法备份存档：需要 {need} 字节，可用 {free} 字节"
            ));
        }
    }

    let backup = make_backup(&plan, faults)?;
    let backup_root = backup.root.clone();
    if faults.mutate_source_after_backup {
        if let Some((rel, _)) = plan.snapshot.tree.iter().find(|(_, n)| matches!(n, Node::File { .. })) {
            let _ = fs::write(target.join("saves").join(rel), b"mutated-after-backup");
        }
    }
    if faults.tamper_backup {
        if let Some((rel, _)) = backup.tree.iter().find(|(_, n)| matches!(n, Node::File { .. })) {
            let _ = fs::write(backup_root.join("saves").join(rel), b"tampered");
        }
    }
    if faults.replace_backup {
        let moved = backup_root.with_file_name(format!(
            "moved-{}",
            uuid::Uuid::new_v4().simple()
        ));
        if fs::rename(&backup_root, &moved).is_ok() {
            let _ = fs::create_dir_all(backup_root.join("saves"));
            for (rel, node) in &backup.tree {
                let dst = backup_root.join("saves").join(rel);
                match node {
                    Node::Dir => {
                        let _ = fs::create_dir_all(&dst);
                    }
                    Node::File { .. } => {
                        let _ = fs::create_dir_all(dst.parent().unwrap());
                        let _ = fs::copy(moved.join("saves").join(rel), &dst);
                    }
                }
            }
        }
    }

    // 删除前再次复核源实例；已验证备份绝不因源变化而删除。
    let after = match inspect(&plan.game_root, &plan.id) {
        Ok(a) => a,
        Err(e) => {
            return Err(format!(
                "{e}；已验证的备份保留在 {}",
                backup_root.display()
            ))
        }
    };
    if after.target != plan.target
        || after.identity != plan.snapshot.identity
        || after.saves != plan.snapshot.saves
        || after.tree != plan.snapshot.tree
    {
        return Err(format!(
            "{RECONFIRM_ERROR}；已验证的备份保留在 {}",
            backup_root.display()
        ));
    }
    drop(after);
    if let Err(e) = verify_current_identity(&plan) {
        return Err(format!(
            "{e}；已验证的备份保留在 {}",
            backup_root.display()
        ));
    }
    if let Err(e) = verify_backup(&backup) {
        return Err(format!(
            "{e}；原实例保留，备份路径：{}",
            backup_root.display()
        ));
    }
    if faults.after_verify_new_world {
        let _ = fs::create_dir_all(target.join("saves").join("新增世界"));
        let _ = fs::write(target.join("saves/新增世界/level.dat"), b"new");
    }
    if faults.after_verify_replace_instance {
        let old = target.with_file_name(format!("old-{}", uuid::Uuid::new_v4().simple()));
        if fs::rename(&target, &old).is_ok() {
            let _ = fs::create_dir_all(target.join("saves"));
            for (rel, node) in &backup.tree {
                let dst = target.join("saves").join(rel);
                match node {
                    Node::Dir => {
                        let _ = fs::create_dir_all(&dst);
                    }
                    Node::File { .. } => {
                        let _ = fs::create_dir_all(dst.parent().unwrap());
                        let _ = fs::copy(backup.root.join("saves").join(rel), &dst);
                    }
                }
            }
            let _ = fs::write(
                target.join(format!("{}.json", plan.id)),
                br#"{"id":"test"}"#,
            );
        }
    }
    if let Err(e) = verify_final_source(&plan) {
        return Err(format!(
            "{e}；已验证的备份保留在 {}",
            backup_root.display()
        ));
    }

    drop(plan.handle.take());
    if faults.remove_fail {
        return Err(format!(
            "删除实例目录失败，备份保留在 {}：模拟失败（目标：{}）",
            backup_root.display(),
            target.display()
        ));
    }
    fs::remove_dir_all(&target).map_err(|e| {
        format!(
            "删除实例目录失败，备份保留在 {}：{e}（目标：{}）",
            backup_root.display(),
            target.display()
        )
    })?;
    Ok(Some(backup_root))
}

struct Inspected {
    target: PathBuf,
    identity: Identity,
    saves: Vec<String>,
    tree: Tree,
    handle: fs::File,
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id != id.trim() {
        return Err(format!("版本名无效：{id}"));
    }
    validate_name(id)?;
    let mut comps = Path::new(id).components();
    if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
        return Err(format!("版本名无效：{id}"));
    }
    if Path::new(id).file_name() != Some(OsStr::new(id)) {
        return Err(format!("版本名无效：{id}"));
    }
    Ok(())
}

fn absolute_root(game_root: &Path) -> Result<PathBuf, String> {
    if game_root.as_os_str().is_empty() {
        return Err("游戏目录为空".into());
    }
    if game_root.is_absolute() {
        Ok(game_root.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(game_root))
            .map_err(|e| format!("无法解析游戏目录：{e}"))
    }
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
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

fn open_plain_dir_handle(path: &Path, what: &str) -> Result<fs::File, String> {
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
    let meta = file
        .metadata()
        .map_err(|e| format!("检查{what}失败 {}：{e}", path.display()))?;
    if is_reparse(&meta) {
        return Err(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{what} {} 不是目录", path.display()));
    }
    Ok(file)
}

fn dir_id_checked(path: &Path, what: &str) -> Result<(u64, u64), String> {
    let handle = open_plain_dir_handle(path, what)?;
    directory_id(&handle).map_err(|e| format!("无法确认{what}身份 {}：{e}", path.display()))
}

fn verify_current_identity(plan: &DeletePlan) -> Result<(), String> {
    let expected = plan.snapshot.identity.dir_id;
    if let Some(handle) = plan.handle.as_ref() {
        if directory_id(handle).map_err(|e| format!("无法确认实例身份：{e}"))? != expected {
            return Err(RECONFIRM_ERROR.into());
        }
    } else {
        return Err(RECONFIRM_ERROR.into());
    }
    let current = open_plain_dir_handle(&plan.target, "实例目录")?;
    if directory_id(&current).map_err(|e| format!("无法确认实例身份：{e}"))? != expected {
        return Err(RECONFIRM_ERROR.into());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QuickNode {
    Dir,
    File {
        size: u64,
        mtime: Option<SystemTime>,
    },
}

fn quick_walk(
    dir: &Path,
    rel: &Path,
    out: &mut BTreeMap<PathBuf, QuickNode>,
) -> Result<(), String> {
    let mut entries = Vec::new();
    let rd = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取条目失败 {}：{e}", path.display()))?;
        if is_reparse(&meta) {
            return Err(format!(
                "存档目录包含符号链接或联接点，已拒绝：{}",
                path.display()
            ));
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        if meta.is_dir() {
            out.insert(child_rel.clone(), QuickNode::Dir);
            quick_walk(&path, &child_rel, out)?;
        } else if meta.is_file() {
            out.insert(
                child_rel,
                QuickNode::File {
                    size: meta.len(),
                    mtime: meta.modified().ok(),
                },
            );
        } else {
            return Err(format!("不支持的存档条目类型：{}", path.display()));
        }
    }
    Ok(())
}

fn verify_final_source(plan: &DeletePlan) -> Result<(), String> {
    verify_current_identity(plan)?;
    let saves = plan.target.join("saves");
    let mut actual = BTreeMap::new();
    match fs::symlink_metadata(&saves) {
        Ok(meta) => {
            if is_reparse(&meta) {
                return Err(format!(
                    "存档目录 {} 是符号链接或联接点，已拒绝",
                    saves.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!("存档路径 {} 不是目录", saves.display()));
            }
            quick_walk(&saves, Path::new(""), &mut actual)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("无法检查存档目录 {}：{e}", saves.display())),
    }
    let expected: BTreeMap<PathBuf, QuickNode> = plan
        .snapshot
        .tree
        .iter()
        .map(|(rel, node)| {
            let q = match node {
                Node::Dir => QuickNode::Dir,
                Node::File { size, mtime, .. } => QuickNode::File {
                    size: *size,
                    mtime: *mtime,
                },
            };
            (rel.clone(), q)
        })
        .collect();
    if actual != expected {
        return Err(RECONFIRM_ERROR.into());
    }
    Ok(())
}

fn check_shared_saves_links(
    game_root: &Path,
    target_canon: &Path,
    saves_canon: Option<&Path>,
) -> Result<(), String> {
    let global = game_root.join("saves");
    let meta = match fs::symlink_metadata(&global) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("无法检查共享存档目录 {}：{e}", global.display())),
    };
    if !meta.is_dir() && !is_reparse(&meta) {
        return Ok(());
    }
    let rd = fs::read_dir(&global)
        .map_err(|e| format!("读取共享存档目录失败 {}：{e}", global.display()))?;
    for entry in rd {
        let entry = entry
            .map_err(|e| format!("读取共享存档目录失败 {}：{e}", global.display()))?;
        let path = entry.path();
        let emeta = fs::symlink_metadata(&path)
            .map_err(|e| format!("无法检查共享存档入口 {}：{e}", path.display()))?;
        if !is_reparse(&emeta) {
            continue;
        }
        let resolved = fs::canonicalize(&path)
            .map_err(|e| format!("无法确认共享存档链接 {}：{e}", path.display()))?;
        let hits = overlaps(&resolved, target_canon)
            || saves_canon.map(|s| overlaps(&resolved, s)).unwrap_or(false);
        if hits {
            return Err(format!(
                "共享存档入口 {} 指向待删实例 {}，已拒绝删除",
                path.display(),
                target_canon.display()
            ));
        }
    }
    Ok(())
}

fn check_plain_dir(path: &Path, what: &str) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("无法检查{what} {}：{e}", path.display()))?;
    if is_reparse(&meta) {
        return Err(format!(
            "{what} {} 是符号链接或联接点，已拒绝",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{what} {} 不是目录", path.display()));
    }
    Ok(())
}

fn ensure_plain_dir(path: &Path, what: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_reparse(&meta) {
                return Err(format!(
                    "{what} {} 是符号链接或联接点，已拒绝",
                    path.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!("{what} {} 不是目录", path.display()));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(ce) if ce.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(format!("创建{what} {} 失败：{ce}", path.display()));
                }
                Err(_) => {}
            }
            let meta = fs::symlink_metadata(path)
                .map_err(|e| format!("无法检查{what} {}：{e}", path.display()))?;
            if is_reparse(&meta) || !meta.is_dir() {
                return Err(format!("{what} {} 不是普通目录", path.display()));
            }
            Ok(())
        }
        Err(e) => Err(format!("无法检查{what} {}：{e}", path.display())),
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn global_saves_path(root: &Path) -> Result<PathBuf, String> {
    let p = root.join("saves");
    match fs::symlink_metadata(&p) {
        Ok(_) => fs::canonicalize(&p)
            .map_err(|e| format!("无法解析共享存档目录 {}：{e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let root_c = fs::canonicalize(root)
                .map_err(|e| format!("无法解析游戏目录 {}：{e}", root.display()))?;
            Ok(root_c.join("saves"))
        }
        Err(e) => Err(format!("无法检查共享存档目录 {}：{e}", p.display())),
    }
}

fn hash_file(path: &Path) -> Result<(u64, [u8; 32]), String> {
    let mut f =
        fs::File::open(path).map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let sha: [u8; 32] = hasher.finalize().into();
    Ok((total, sha))
}

fn collect_dir(dir: &Path, rel: &Path, tree: &mut Tree) -> Result<(), String> {
    let mut entries = Vec::new();
    let rd = fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("读取目录失败 {}：{e}", dir.display()))?;
        entries.push(entry);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("读取条目失败 {}：{e}", path.display()))?;
        if is_reparse(&meta) {
            return Err(format!(
                "存档目录包含符号链接或联接点，已拒绝：{}",
                path.display()
            ));
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        if meta.is_dir() {
            tree.insert(child_rel.clone(), Node::Dir);
            collect_dir(&path, &child_rel, tree)?;
        } else if meta.is_file() {
            let mtime = meta.modified().ok();
            let (size, sha) = hash_file(&path)?;
            tree.insert(child_rel, Node::File { size, mtime, sha });
        } else {
            return Err(format!("不支持的存档条目类型：{}", path.display()));
        }
    }
    Ok(())
}

fn scan_saves(saves: &Path) -> Result<(Vec<String>, Tree), String> {
    match fs::symlink_metadata(saves) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 父目录（实例目录）已确认存在且不是联接点，这里确认路径本身确实不存在。
            Ok((Vec::new(), Tree::new()))
        }
        Err(e) => Err(format!("无法检查存档目录 {}：{e}", saves.display())),
        Ok(meta) => {
            if is_reparse(&meta) {
                return Err(format!(
                    "存档目录 {} 是符号链接或联接点，已拒绝",
                    saves.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!("存档路径 {} 不是目录", saves.display()));
            }
            let mut names = Vec::new();
            let rd = fs::read_dir(saves)
                .map_err(|e| format!("读取存档目录失败 {}：{e}", saves.display()))?;
            for entry in rd {
                let entry = entry
                    .map_err(|e| format!("读取存档目录失败 {}：{e}", saves.display()))?;
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            names.sort();
            let mut tree = Tree::new();
            collect_dir(saves, Path::new(""), &mut tree)?;
            Ok((names, tree))
        }
    }
}

fn inspect(game_root: &Path, id: &str) -> Result<Inspected, String> {
    check_plain_dir(game_root, "游戏目录")?;
    let root_canon = fs::canonicalize(game_root)
        .map_err(|e| format!("无法解析游戏目录 {}：{e}", game_root.display()))?;

    let versions = game_root.join("versions");
    check_plain_dir(&versions, "版本目录")?;
    let versions_canon = fs::canonicalize(&versions)
        .map_err(|e| format!("无法解析版本目录 {}：{e}", versions.display()))?;

    let target = versions.join(id);
    check_plain_dir(&target, "实例目录")?;
    let handle = open_plain_dir_handle(&target, "实例目录")?;
    let dir_id = directory_id(&handle)
        .map_err(|e| format!("无法确认实例身份 {}：{e}", target.display()))?;
    let target_canon = fs::canonicalize(&target)
        .map_err(|e| format!("无法解析实例目录 {}：{e}", target.display()))?;
    if target_canon.parent() != Some(versions_canon.as_path())
        || target_canon.file_name() != Some(OsStr::new(id))
    {
        return Err(format!("实例目录路径异常：{}", target.display()));
    }

    let json_path = target.join(format!("{id}.json"));
    let json_meta = fs::symlink_metadata(&json_path)
        .map_err(|e| format!("找不到版本 {id} 的版本文件：{e}"))?;
    if is_reparse(&json_meta) {
        return Err(format!(
            "版本文件 {} 是符号链接或联接点，已拒绝",
            json_path.display()
        ));
    }
    if !json_meta.is_file() {
        return Err(format!("版本文件 {} 不是普通文件", json_path.display()));
    }
    let json_bytes =
        fs::read(&json_path).map_err(|e| format!("读取版本文件失败 {}：{e}", json_path.display()))?;
    let json_size = json_bytes.len() as u64;
    let json_sha: [u8; 32] = Sha256::digest(&json_bytes).into();

    let saves = target.join("saves");
    let (saves_names, tree) = scan_saves(&saves)?;
    let gs = global_saves_path(game_root)?;
    let saves_canon = if fs::symlink_metadata(&saves).is_ok() {
        let sc = fs::canonicalize(&saves)
            .map_err(|e| format!("无法解析存档目录 {}：{e}", saves.display()))?;
        if sc.parent() != Some(target_canon.as_path())
            || sc.file_name() != Some(OsStr::new("saves"))
        {
            return Err(format!("存档目录路径异常：{}", saves.display()));
        }
        if overlaps(&sc, &gs) {
            return Err(format!(
                "存档目录 {} 与共享存档目录 {} 路径重叠，已拒绝",
                saves.display(),
                gs.display()
            ));
        }
        Some(sc)
    } else {
        None
    };
    if overlaps(&target_canon, &gs) {
        return Err(format!(
            "实例目录 {} 与共享存档目录 {} 路径重叠，已拒绝",
            target.display(),
            gs.display()
        ));
    }
    check_shared_saves_links(game_root, &target_canon, saves_canon.as_deref())?;

    let target_meta = fs::symlink_metadata(&target)
        .map_err(|e| format!("无法读取实例目录信息 {}：{e}", target.display()))?;
    let identity = Identity {
        root: root_canon,
        target: target_canon,
        json_sha,
        json_size,
        dir_id,
        target_created: target_meta.created().ok(),
        target_modified: target_meta.modified().ok(),
    };
    Ok(Inspected {
        target,
        identity,
        saves: saves_names,
        tree,
        handle,
    })
}

struct BackupGuard {
    path: Option<PathBuf>,
    id: Option<(u64, u64)>,
}

impl BackupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path), id: None }
    }

    fn disarm(mut self) -> PathBuf {
        self.path.take().expect("备份目录路径")
    }
}

impl Drop for BackupGuard {
    fn drop(&mut self) {
        let (Some(p), Some(expected)) = (self.path.take(), self.id) else {
            return;
        };
        // 仅在路径仍指向本次创建的同一备份目录时清理，避免误删被替换的路径。
        if dir_id_checked(&p, "备份目录").ok() == Some(expected) {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

struct Backup {
    root: PathBuf,
    dir_id: (u64, u64),
    tree: Tree,
}

fn verify_backup(backup: &Backup) -> Result<(), String> {
    let id = dir_id_checked(&backup.root, "备份目录")
        .map_err(|e| format!("备份验证失败（{}）：{e}", backup.root.display()))?;
    if id != backup.dir_id {
        return Err(format!("备份目录已被替换：{}", backup.root.display()));
    }
    let saves = backup.root.join("saves");
    check_plain_dir(&saves, "备份存档目录")?;
    let mut tree = Tree::new();
    collect_dir(&saves, Path::new(""), &mut tree)?;
    if tree != backup.tree {
        return Err(format!(
            "备份校验失败：{} 与已验证内容不一致",
            saves.display()
        ));
    }
    Ok(())
}

fn make_backup(plan: &DeletePlan, faults: &Faults) -> Result<Backup, String> {
    let root = &plan.game_root;
    let target = &plan.target;
    let saves = target.join("saves");
    let root_canon = fs::canonicalize(root)
        .map_err(|e| format!("无法解析游戏目录 {}：{e}", root.display()))?;
    let target_canon = fs::canonicalize(target)
        .map_err(|e| format!("无法解析实例目录 {}：{e}", target.display()))?;
    let saves_canon = fs::canonicalize(&saves)
        .map_err(|e| format!("无法解析存档目录 {}：{e}", saves.display()))?;
    let gs = global_saves_path(root)?;
    let reject = |p: &Path, shown: &Path| -> Result<(), String> {
        if overlaps(p, &target_canon) || overlaps(p, &saves_canon) || overlaps(p, &gs) {
            Err(format!(
                "备份目录 {} 与实例或共享存档路径重叠，已拒绝",
                shown.display()
            ))
        } else {
            Ok(())
        }
    };

    // 创建任何备份目录前，先核对已有父级与拟建路径，避免向共享存档树写入。
    let backups = root.join("backups");
    let backups_planned = match fs::symlink_metadata(&backups) {
        Ok(_) => {
            check_plain_dir(&backups, "备份目录")?;
            let c = fs::canonicalize(&backups)
                .map_err(|e| format!("无法解析备份目录 {}：{e}", backups.display()))?;
            if !c.starts_with(&root_canon) || c == root_canon {
                return Err(format!("备份目录路径异常：{}", backups.display()));
            }
            reject(&c, &backups)?;
            c
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let planned = root_canon.join("backups");
            reject(&planned, &backups)?;
            ensure_plain_dir(&backups, "备份目录")?;
            let c = fs::canonicalize(&backups)
                .map_err(|e| format!("无法解析备份目录 {}：{e}", backups.display()))?;
            if !c.starts_with(&root_canon) || c == root_canon {
                return Err(format!("备份目录路径异常：{}", backups.display()));
            }
            reject(&c, &backups)?;
            c
        }
        Err(e) => return Err(format!("无法检查备份目录 {}：{e}", backups.display())),
    };
    let glaze = backups.join("Glaze");
    let glaze_canon = match fs::symlink_metadata(&glaze) {
        Ok(_) => {
            check_plain_dir(&glaze, "备份目录")?;
            let c = fs::canonicalize(&glaze)
                .map_err(|e| format!("无法解析备份目录 {}：{e}", glaze.display()))?;
            if c.parent() != Some(backups_planned.as_path()) {
                return Err(format!("备份目录路径异常：{}", glaze.display()));
            }
            reject(&c, &glaze)?;
            c
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let planned = backups_planned.join("Glaze");
            reject(&planned, &glaze)?;
            ensure_plain_dir(&glaze, "备份目录")?;
            let c = fs::canonicalize(&glaze)
                .map_err(|e| format!("无法解析备份目录 {}：{e}", glaze.display()))?;
            if c.parent() != Some(backups_planned.as_path()) {
                return Err(format!("备份目录路径异常：{}", glaze.display()));
            }
            reject(&c, &glaze)?;
            c
        }
        Err(e) => return Err(format!("无法检查备份目录 {}：{e}", glaze.display())),
    };

    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let candidate = loop {
        let name = format!("{}-{millis}-{}", plan.id, uuid::Uuid::new_v4().simple());
        let candidate = glaze.join(&name);
        match fs::create_dir(&candidate) {
            Ok(()) => break candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "创建备份目录失败 {}：{e}",
                    candidate.display()
                ))
            }
        }
    };
    let mut guard = BackupGuard::new(candidate);
    let path = guard.path.as_deref().expect("备份目录").to_path_buf();
    let dir_id = dir_id_checked(&path, "备份目录")?;
    guard.id = Some(dir_id);

    let backup_canon = fs::canonicalize(&path)
        .map_err(|e| format!("无法解析备份目录 {}：{e}", path.display()))?;
    if overlaps(&backup_canon, &target_canon)
        || overlaps(&backup_canon, &saves_canon)
        || overlaps(&backup_canon, &gs)
        || !backup_canon.starts_with(&glaze_canon)
        || backup_canon == glaze_canon
    {
        return Err(format!(
            "备份目录 {} 与实例或共享存档路径重叠，已拒绝",
            path.display()
        ));
    }

    let backup_saves = path.join("saves");
    fs::create_dir(&backup_saves)
        .map_err(|e| format!("创建备份存档目录失败 {}：{e}", backup_saves.display()))?;
    copy_tree(&plan.snapshot.tree, &saves, &backup_saves, faults)?;

    check_plain_dir(&backup_saves, "备份存档目录")?;
    let mut backup_tree = Tree::new();
    collect_dir(&backup_saves, Path::new(""), &mut backup_tree)?;
    if faults.verify_fail || !same_tree_content(&backup_tree, &plan.snapshot.tree) {
        return Err(format!(
            "备份校验失败：{} 与源存档不一致",
            backup_saves.display()
        ));
    }

    let returned = guard.disarm();
    Ok(Backup {
        root: returned,
        dir_id,
        tree: backup_tree,
    })
}

// A copied file can have a new mtime; compare its contents separately from source identity.
fn same_tree_content(left: &Tree, right: &Tree) -> bool {
    left.len() == right.len() && left.iter().all(|(path, node)| {
        match (node, right.get(path)) {
            (Node::Dir, Some(Node::Dir)) => true,
            (Node::File { size: a, sha: a_sha, .. }, Some(Node::File { size: b, sha: b_sha, .. })) => a == b && a_sha == b_sha,
            _ => false,
        }
    })
}

fn copy_tree(tree: &Tree, src_root: &Path, dst_root: &Path, faults: &Faults) -> Result<(), String> {
    let mut file_idx = 0usize;
    for (rel, node) in tree {
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        match node {
            Node::Dir => {
                fs::create_dir_all(&dst)
                    .map_err(|e| format!("创建备份目录失败 {}：{e}", dst.display()))?;
            }
            Node::File { .. } => {
                if faults.write_fail_at == Some(file_idx) {
                    return Err(format!("写入备份文件失败（模拟）：{}", dst.display()));
                }
                file_idx += 1;
                let mut input = fs::File::open(&src)
                    .map_err(|e| format!("读取源文件失败 {}：{e}", src.display()))?;
                let mut output = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dst)
                    .map_err(|e| format!("创建备份文件失败 {}：{e}", dst.display()))?;
                std::io::copy(&mut input, &mut output)
                    .map_err(|e| format!("写入备份文件失败 {}：{e}", dst.display()))?;
                output
                    .sync_all()
                    .map_err(|e| format!("写入备份文件失败 {}：{e}", dst.display()))?;
            }
        }
    }
    Ok(())
}

fn available_bytes(path: &Path, faults: &Faults) -> Option<u64> {
    if let Some(v) = faults.free_bytes {
        return Some(v);
    }
    crate::util::free_space(path)
}

#[cfg(test)]
mod tests {
    use super::super::{delete_version, plan_delete_version};
    use super::*;
    use std::collections::BTreeMap as TestMap;

    fn fixture(name: &str) -> PathBuf {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("仓库根目录")
            .join("Temp");
        fs::create_dir_all(&base).unwrap();
        let root = base.join(format!("g04-delete-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn make_instance(root: &Path, id: &str) -> PathBuf {
        let target = root.join("versions").join(id);
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join(format!("{id}.json")), br#"{"id":"test"}"#).unwrap();
        target
    }

    fn snapshot_tree(root: &Path) -> TestMap<PathBuf, Option<Vec<u8>>> {
        let mut out = TestMap::new();
        fn walk(base: &Path, dir: &Path, out: &mut TestMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.insert(rel, None);
                    walk(base, &path, out);
                } else {
                    out.insert(rel, Some(fs::read(&path).unwrap()));
                }
            }
        }
        walk(root, root, &mut out);
        out
    }

    fn backup_dirs(root: &Path) -> Vec<PathBuf> {
        let glaze = root.join("backups").join("Glaze");
        match fs::read_dir(glaze) {
            Ok(rd) => rd
                .map(|e| e.unwrap().path())
                .filter(|p| p.is_dir())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn no_saves_and_empty_saves_need_no_backup() {
        let root = fixture("nosaves");
        let target = make_instance(&root, "v1");
        let plan = plan_delete_version(&root, "v1").unwrap();
        assert_eq!(plan.game_root(), root.as_path());
        assert_eq!(plan.id(), "v1");
        assert!(plan.saves().is_empty());
        assert!(delete_version(plan).unwrap().is_none());
        assert!(!target.exists());

        let target2 = make_instance(&root, "v2");
        fs::create_dir_all(target2.join("saves")).unwrap();
        let plan2 = plan_delete_version(&root, "v2").unwrap();
        assert!(plan2.saves().is_empty());
        assert!(delete_version(plan2).unwrap().is_none());
        assert!(!target2.exists());
        assert!(backup_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_copies_full_tree_and_verifies_restore() {
        let root = fixture("full");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves");
        fs::create_dir_all(saves.join("世界/region")).unwrap();
        fs::create_dir_all(saves.join("世界/空目录")).unwrap();
        fs::create_dir_all(saves.join("无等级/data")).unwrap();
        fs::write(saves.join("世界/level.dat"), b"level-data").unwrap();
        // A backup copy receives its own mtime, while source snapshot checks remain strict.
        fs::OpenOptions::new().write(true).open(saves.join("世界/level.dat")).unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + std::time::Duration::from_secs(946684800)))
            .unwrap();
        fs::write(saves.join("世界/region/r.0.0.mca"), vec![7u8; 4096]).unwrap();
        fs::write(saves.join("无等级/data/note.txt"), "中文内容".as_bytes()).unwrap();
        fs::write(saves.join("散落.txt"), b"stray").unwrap();
        let original = snapshot_tree(&saves);

        let plan = plan_delete_version(&root, "v1").unwrap();
        let mut expected = vec!["世界".to_string(), "无等级".into(), "散落.txt".into()];
        expected.sort();
        assert_eq!(plan.saves(), expected.as_slice());
        let backup = delete_version(plan).unwrap().expect("应生成备份");
        assert!(backup.starts_with(root.join("backups").join("Glaze")));
        assert!(!target.exists());

        let backup_saves = backup.join("saves");
        assert_eq!(snapshot_tree(&backup_saves), original);

        // 模拟恢复：把备份的 saves 复制到新位置后逐项比对。
        let restored = root.join("restored").join("saves");
        fn restore(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let to = dst.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    restore(&entry.path(), &to);
                } else {
                    fs::copy(entry.path(), &to).unwrap();
                }
            }
        }
        restore(&backup_saves, &restored);
        assert_eq!(snapshot_tree(&restored), original);
        assert!(restored.join("世界/空目录").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_saves_are_never_touched_or_backed_up() {
        let root = fixture("shared");
        let global = root.join("saves").join("共享世界");
        fs::create_dir_all(&global).unwrap();
        fs::write(global.join("level.dat"), b"global").unwrap();
        let target = make_instance(&root, "v1");
        let local = target.join("saves").join("本地世界");
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("level.dat"), b"local").unwrap();

        let plan = plan_delete_version(&root, "v1").unwrap();
        assert_eq!(plan.saves(), &["本地世界".to_string()][..]);
        let backup = delete_version(plan).unwrap().expect("应生成备份");
        assert!(!target.exists());
        assert_eq!(fs::read(global.join("level.dat")).unwrap(), b"global");
        assert!(!backup.join("saves/共享世界").exists());
        assert_eq!(
            fs::read(backup.join("saves/本地世界/level.dat")).unwrap(),
            b"local"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn changed_plan_requires_reconfirmation_and_keeps_instance() {
        let root = fixture("changed");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"v1").unwrap();

        let plan = plan_delete_version(&root, "v1").unwrap();
        fs::write(saves.join("level.dat"), b"v2").unwrap();
        let err = delete_version(plan).unwrap_err();
        assert!(err.contains("重新确认"), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"v2");
        assert!(target.exists());
        assert!(backup_dirs(&root).is_empty());

        let plan2 = plan_delete_version(&root, "v1").unwrap();
        fs::write(target.join("v1.json"), br#"{"id":"changed"}"#).unwrap();
        let err2 = delete_version(plan2).unwrap_err();
        assert!(err2.contains("重新确认"), "{err2}");
        assert!(target.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn insufficient_space_preserves_instance() {
        let root = fixture("space");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), vec![1u8; 256]).unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            free_bytes: Some(10),
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        assert!(err.contains("空间"), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), vec![1u8; 256]);
        assert!(target.exists());
        assert!(backup_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_error_keeps_instance_and_cleans_partial_backup() {
        let root = fixture("write");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("a.dat"), b"aaa").unwrap();
        fs::write(saves.join("b.dat"), b"bbb").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            write_fail_at: Some(1),
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        assert!(err.contains("模拟"), "{err}");
        assert_eq!(fs::read(saves.join("a.dat")).unwrap(), b"aaa");
        assert_eq!(fs::read(saves.join("b.dat")).unwrap(), b"bbb");
        assert!(target.exists());
        assert!(backup_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_error_keeps_instance_and_cleans_backup() {
        let root = fixture("verify");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"data").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            verify_fail: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        assert!(err.contains("校验失败"), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"data");
        assert!(target.exists());
        assert!(backup_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_error_keeps_backup_and_reports_paths() {
        let root = fixture("remove");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"keep").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            remove_fail: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        let dirs = backup_dirs(&root);
        assert_eq!(dirs.len(), 1);
        assert!(err.contains(&dirs[0].display().to_string()), "{err}");
        assert!(err.contains(&target.display().to_string()), "{err}");
        assert_eq!(
            fs::read(dirs[0].join("saves/w/level.dat")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:GLAZE_TEST_LINK -Target $env:GLAZE_TEST_TARGET | Out-Null",
            ])
            .env("GLAZE_TEST_LINK", link)
            .env("GLAZE_TEST_TARGET", target)
            .status()
            .expect("创建测试联接点");
        assert!(status.success(), "创建测试联接点失败：{link:?}");
        assert!(fs::symlink_metadata(link).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn junction_targets_saves_backup_and_overlap_are_rejected() {
        // 实例目录是联接点
        let root = fixture("junction-target");
        let outside = root.join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("v1.json"), b"{}").unwrap();
        fs::create_dir_all(root.join("versions")).unwrap();
        let link = root.join("versions").join("v1");
        create_junction(&link, &outside);
        let err = plan_delete_version(&root, "v1").unwrap_err();
        assert!(err.contains("联接点") || err.contains("链接"), "{err}");
        assert!(outside.join("v1.json").exists());
        fs::remove_dir(&link).unwrap();
        let _ = fs::remove_dir_all(&root);

        // 存档目录是联接点
        let root = fixture("junction-saves");
        let target = make_instance(&root, "v1");
        let outside = root.join("outside-saves");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("level.dat"), b"out").unwrap();
        let saves = target.join("saves");
        create_junction(&saves, &outside);
        let err = plan_delete_version(&root, "v1").unwrap_err();
        assert!(err.contains("联接点") || err.contains("链接"), "{err}");
        assert!(outside.join("level.dat").exists());
        assert!(target.exists());
        fs::remove_dir(&saves).unwrap();
        let _ = fs::remove_dir_all(&root);

        // 备份目录是联接点：计划可生成，但删除时必须拒绝且不动实例
        let root = fixture("junction-backup");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"data").unwrap();
        let outside = root.join("outside-backup");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(root.join("backups")).unwrap();
        let glaze = root.join("backups").join("Glaze");
        create_junction(&glaze, &outside);
        let plan = plan_delete_version(&root, "v1").unwrap();
        let err = delete_version(plan).unwrap_err();
        assert!(err.contains("联接点") || err.contains("链接"), "{err}");
        assert!(saves.join("level.dat").exists());
        assert!(target.exists());
        assert!(!outside.join("saves").exists());
        fs::remove_dir(&glaze).unwrap();
        let _ = fs::remove_dir_all(&root);

        // 共享存档通过联接点指向实例存档：拒绝重叠
        let root = fixture("junction-overlap");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"shared").unwrap();
        let global = root.join("saves");
        create_junction(&global, &target.join("saves"));
        let err = plan_delete_version(&root, "v1").unwrap_err();
        assert!(err.contains("重叠"), "{err}");
        assert!(saves.join("level.dat").exists());
        fs::remove_dir(&global).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn shared_saves_entry_junction_into_instance_is_rejected() {
        let root = fixture("junction-reverse");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"world").unwrap();
        let global = root.join("saves");
        fs::create_dir_all(&global).unwrap();
        let link = global.join("共享链接");
        create_junction(&link, &saves);
        let err = plan_delete_version(&root, "v1").unwrap_err();
        assert!(err.contains("共享存档") || err.contains("待删"), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"world");
        assert!(target.exists());
        fs::remove_dir(&link).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_name_directory_replacement_requires_reconfirm() {
        let root = fixture("replaced");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"original").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();

        let old = root.join("versions").join("old-v1");
        fs::rename(&target, &old).unwrap();
        fs::create_dir_all(&saves).unwrap();
        fs::write(target.join("v1.json"), br#"{"id":"test"}"#).unwrap();
        fs::write(saves.join("level.dat"), b"original").unwrap();

        let err = delete_version(plan).unwrap_err();
        assert!(err.contains("重新确认") || err.contains("过期"), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"original");
        assert!(old.join("saves/w/level.dat").exists());
        assert!(backup_dirs(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_change_after_backup_keeps_verified_backup() {
        let root = fixture("source-changed");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"verified").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            mutate_source_after_backup: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        let dirs = backup_dirs(&root);
        assert_eq!(dirs.len(), 1, "{err}");
        assert!(err.contains(&dirs[0].display().to_string()), "{err}");
        assert_eq!(
            fs::read(dirs[0].join("saves/w/level.dat")).unwrap(),
            b"verified"
        );
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"mutated-after-backup");
        assert!(target.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_tampered_after_verification_blocks_delete() {
        let root = fixture("backup-tampered");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"safe").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            tamper_backup: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        assert!(err.contains("校验失败"), "{err}");
        let dirs = backup_dirs(&root);
        assert_eq!(dirs.len(), 1);
        assert!(err.contains(&dirs[0].display().to_string()), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"safe");
        assert!(target.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_replaced_after_verification_blocks_delete() {
        let root = fixture("backup-replaced");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"safe").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            replace_backup: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        assert!(err.contains("已被替换"), "{err}");
        let dirs = backup_dirs(&root);
        assert!(!dirs.is_empty());
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"safe");
        assert!(target.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn instance_replaced_or_new_world_added_during_final_verify_stops_delete() {
        let root = fixture("final-verify-new-world");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"safe").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            after_verify_new_world: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        let dirs = backup_dirs(&root);
        assert_eq!(dirs.len(), 1, "{err}");
        assert!(err.contains(&dirs[0].display().to_string()), "{err}");
        assert!(target.join("saves/新增世界/level.dat").exists());
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"safe");
        let _ = fs::remove_dir_all(&root);

        let root = fixture("final-verify-replaced");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"safe").unwrap();
        let plan = plan_delete_version(&root, "v1").unwrap();
        let faults = Faults {
            after_verify_replace_instance: true,
            ..Default::default()
        };
        let err = delete_version_with(plan, &faults).unwrap_err();
        let dirs = backup_dirs(&root);
        assert_eq!(dirs.len(), 1, "{err}");
        assert!(err.contains(&dirs[0].display().to_string()), "{err}");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"safe");
        assert!(target.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn shared_saves_pointing_to_existing_backups_never_gets_glaze_written() {
        let root = fixture("shared-backups");
        let target = make_instance(&root, "v1");
        let saves = target.join("saves").join("w");
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join("level.dat"), b"world").unwrap();
        let backups = root.join("backups");
        fs::create_dir_all(&backups).unwrap();
        let shared_marker = backups.join("shared.txt");
        fs::write(&shared_marker, b"shared").unwrap();
        let global = root.join("saves");
        create_junction(&global, &backups);

        let plan = plan_delete_version(&root, "v1").unwrap();
        let err = delete_version(plan).unwrap_err();
        assert!(err.contains("重叠") || err.contains("拒绝"), "{err}");
        assert!(!backups.join("Glaze").exists());
        assert_eq!(fs::read(&shared_marker).unwrap(), b"shared");
        assert_eq!(fs::read(saves.join("level.dat")).unwrap(), b"world");
        assert!(target.exists());
        fs::remove_dir(&global).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
