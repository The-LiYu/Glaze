//! Mod 管理页：扫描实例 mods、搜索、检查更新、行级锁定、禁用/启用、卸载、从文件安装。

use crate::mc::mods as jar;
use crate::prelude::*;
use slint::Model as _;
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSnap {
    path: PathBuf,
    exists: bool,
    size: u64,
    mtime: Option<SystemTime>,
    edge_hash: Option<[u8; 20]>,
}

struct CheckTarget {
    scan_gen: u64,
    check_gen: u64,
    game_root: PathBuf,
    version_name: String,
    instance_dir: PathBuf,
    mods_dir: PathBuf,
    mc: String,
    loader: String,
    files: Vec<FileSnap>,
    retry_locks: bool,
}

struct UpdateStats {
    updatable: usize,
    locked: usize,
    summary: String,
}

struct UiSnapshot {
    items: Vec<ModItem>,
    total: usize,
    off: usize,
    sel: usize,
    has_ver: bool,
    scanning: bool,
    checking: bool,
    stats: UpdateStats,
}

struct ModsState {
    entries: Vec<jar::ModEntry>,
    /// 与 entries 1:1 对应的文件快照（path/size/mtime），识别切实例、重扫、启禁用与磁盘改动
    snaps: Vec<FileSnap>,
    /// 手动检查更新结果（与 entries 1:1 对应），与 locks 分离存储
    results: Option<Vec<jar::updates::Row>>,
    /// 当前实例持久化锁定集合（固定按 versions/<id> 读写），与 results 分离
    locks: jar::updates::Locks,
    /// 读取实例锁失败时的报错，避免盲目覆盖磁盘
    lock_load_err: Option<String>,
    /// 选中的条目下标（entries 的下标，不随搜索变化）
    sel: Vec<usize>,
    q: String,
    /// 0 全部 / 1 启用中 / 2 已禁用
    filter: i32,
    gen: u64,
    check_gen: u64,
    scanning: bool,
    checking: bool,
    check_summary: String,
    /// 扫描时固定的目标上下文（路径、根、实际 MC 与加载器）
    game_root: PathBuf,
    version_name: String,
    instance_dir: PathBuf,
    mods_dir: PathBuf,
    mc_version: String,
    loader: String,
    /// 有没有真正选中版本；没有时列表为空、提示先选版本
    has_ver: bool,
}

impl ModsState {
    fn empty(gen: u64, check_gen: u64, has_ver: bool) -> Self {
        Self {
            entries: Vec::new(),
            snaps: Vec::new(),
            results: None,
            locks: jar::updates::Locks::new(),
            lock_load_err: None,
            sel: Vec::new(),
            q: String::new(),
            filter: 0,
            gen,
            check_gen,
            scanning: false,
            checking: false,
            check_summary: String::new(),
            game_root: PathBuf::new(),
            version_name: String::new(),
            instance_dir: PathBuf::new(),
            mods_dir: PathBuf::new(),
            mc_version: String::new(),
            loader: String::new(),
            has_ver,
        }
    }
}

static MODS: Mutex<Option<ModsState>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);
static CHECK_GEN: AtomicU64 = AtomicU64::new(0);
static DETAIL_IDX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(test)]
type CheckHook = std::sync::Arc<
    dyn Fn(String, String, String, Vec<jar::updates::Input>) -> Vec<jar::updates::Row>
        + Send
        + Sync,
>;

#[cfg(test)]
static TEST_CHECK_HOOK: Mutex<Option<CheckHook>> = Mutex::new(None);

#[cfg(test)]
fn get_test_check_hook() -> Option<CheckHook> {
    TEST_CHECK_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn lock() -> std::sync::MutexGuard<'static, Option<ModsState>> {
    MODS.lock().unwrap_or_else(|e| e.into_inner())
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

/// mods 目录（跟随版本隔离设置）
fn dir_of(version: &str) -> PathBuf {
    let cfg = settings::Settings::load();
    paths::instance_dir(version, cfg.version_isolation).join("mods")
}

fn edge_hash(path: &Path, size: u64) -> Option<[u8; 20]> {
    use sha1::{Digest as _, Sha1};
    use std::io::{Read as _, Seek as _, SeekFrom};

    const WINDOW: usize = 4096;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha1::new();
    hasher.update(size.to_le_bytes());
    let mut buf = [0u8; WINDOW];
    if size <= (WINDOW as u64) * 2 {
        loop {
            let n = file.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        let mut left = WINDOW;
        while left > 0 {
            let n = file.read(&mut buf[..left]).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            left -= n;
        }
        file.seek(SeekFrom::End(-(WINDOW as i64))).ok()?;
        let mut tail_left = WINDOW;
        while tail_left > 0 {
            let n = file.read(&mut buf[..tail_left]).ok()?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            tail_left -= n;
        }
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&hasher.finalize());
    Some(out)
}

fn disk_snap(path: &Path, fallback_size: u64) -> FileSnap {
    let meta = std::fs::metadata(path).ok();
    let exists = meta.is_some();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(fallback_size);
    let mtime = meta.and_then(|m| m.modified().ok());
    let edge_hash = if exists { edge_hash(path, size) } else { None };
    FileSnap {
        path: path.to_path_buf(),
        exists,
        size,
        mtime,
        edge_hash,
    }
}

fn file_snap(entry: &jar::ModEntry) -> FileSnap {
    disk_snap(&entry.path, entry.size)
}

fn is_mod_filename(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    if let Some(stem) = lower.strip_suffix(".jar.disabled") {
        !stem.is_empty()
    } else if let Some(stem) = lower.strip_suffix(".jar") {
        !stem.is_empty()
    } else {
        false
    }
}

fn dir_mod_paths(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for item in rd.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let Some(file) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if is_mod_filename(file) {
            out.insert(path);
        }
    }
    out
}

fn snaps_match_disk(mods_dir: &Path, snaps: &[FileSnap]) -> bool {
    let current_paths = dir_mod_paths(mods_dir);
    if current_paths.len() != snaps.len() {
        return false;
    }
    snaps.iter().all(|want| {
        want.exists
            && current_paths.contains(&want.path)
            && disk_snap(&want.path, want.size) == *want
    })
}

fn has_mods_drift(st: &ModsState) -> bool {
    st.entries.len() != st.snaps.len()
        || !st
            .entries
            .iter()
            .zip(&st.snaps)
            .all(|(e, want)| e.path == want.path)
        || !snaps_match_disk(&st.mods_dir, &st.snaps)
}

fn load_manifest_at(instance_dir: &Path) -> mc::manifest::InstallManifest {
    std::fs::read_to_string(instance_dir.join("glaze").join("install.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<mc::manifest::InstallManifest>(&t).ok())
        .unwrap_or_default()
}

fn instance_game_meta(instance_dir: &Path) -> (String, String) {
    let mf = load_manifest_at(instance_dir);
    let (mc, loader, _) = mc::export::game_meta(instance_dir, &mf);
    (mc.trim().to_string(), loader.trim().to_ascii_lowercase())
}

fn target_matches_ui(st: &ModsState, u: &AppWindow) -> bool {
    let cur_ver = u.get_sel_name();
    st.has_ver
        && !st.version_name.is_empty()
        && st.version_name == cur_ver.as_str()
        && st.game_root == paths::game_dir()
        && st.instance_dir == paths::versions_dir().join(&st.version_name)
        && st.mods_dir == dir_of(&st.version_name)
}

fn format_env_tag(mc: &str, loader: &str) -> String {
    let l = loader_label(loader);
    let l = if l.is_empty() { loader } else { l };
    match (mc.is_empty(), l.is_empty()) {
        (true, true) => String::new(),
        (false, true) => mc.to_string(),
        (true, false) => l.to_string(),
        (false, false) => format!("{mc} · {l}"),
    }
}

fn update_stats(st: &ModsState) -> UpdateStats {
    if !st.has_ver || st.scanning {
        return UpdateStats {
            updatable: 0,
            locked: 0,
            summary: String::new(),
        };
    }
    let locks_unknown = st.lock_load_err.is_some();
    let locked = if locks_unknown {
        0
    } else {
        st.entries
            .iter()
            .filter(|e| st.locks.contains(&jar::updates::lock_key(e)))
            .count()
    };
    if st.checking {
        let summary = if let Some(err) = st.lock_load_err.as_deref() {
            format!(
                "正在检查 {} 个 Mod 的更新…（读取锁定失败：{err}）",
                st.entries.len()
            )
        } else {
            format!("正在检查 {} 个 Mod 的更新…", st.entries.len())
        };
        return UpdateStats {
            updatable: 0,
            locked,
            summary,
        };
    }
    let Some(rows) = st.results.as_ref() else {
        let summary = if !st.check_summary.is_empty() {
            if let Some(err) = st.lock_load_err.as_deref() {
                format!("{} · 读取锁定失败：{err}", st.check_summary)
            } else {
                st.check_summary.clone()
            }
        } else if let Some(err) = st.lock_load_err.as_deref() {
            format!("读取锁定失败：{err}")
        } else {
            String::new()
        };
        return UpdateStats {
            updatable: 0,
            locked,
            summary,
        };
    };

    let mut updatable = 0usize;
    let mut locked_avail = 0usize;
    let mut avail_total = 0usize;
    let mut current = 0usize;
    let mut no_compat = 0usize;
    let mut unknown = 0usize;

    for (i, e) in st.entries.iter().enumerate() {
        let is_locked = !locks_unknown && st.locks.contains(&jar::updates::lock_key(e));
        match rows.get(i).map(|r| &r.status) {
            Some(jar::updates::Status::Available { .. }) => {
                avail_total += 1;
                if !locks_unknown {
                    if is_locked {
                        locked_avail += 1;
                    } else {
                        updatable += 1;
                    }
                }
            }
            Some(jar::updates::Status::Current) => current += 1,
            Some(jar::updates::Status::NoCompatible) => no_compat += 1,
            Some(jar::updates::Status::Unknown(_)) | None => unknown += 1,
        }
    }

    if let Some(err) = st.lock_load_err.as_deref() {
        let mut parts = Vec::new();
        if avail_total > 0 {
            parts.push(format!("发现新版本 {avail_total}（已暂停可更新计数）"));
        } else {
            parts.push("已暂停可更新计数".to_string());
        }
        if current > 0 {
            parts.push(format!("最新 {current}"));
        }
        if no_compat > 0 {
            parts.push(format!("无兼容版 {no_compat}"));
        }
        if unknown > 0 {
            parts.push(format!("未知 {unknown}"));
        }
        parts.push(format!("读取锁定失败：{err}"));
        let env_tag = format_env_tag(&st.mc_version, &st.loader);
        let summary = if env_tag.is_empty() {
            parts.join(" · ")
        } else {
            format!("{}（{env_tag}）", parts.join(" · "))
        };
        return UpdateStats {
            updatable: 0,
            locked: 0,
            summary,
        };
    }

    let all_current =
        updatable == 0 && locked_avail == 0 && no_compat == 0 && unknown == 0 && current > 0;
    let mut parts = Vec::new();
    if all_current {
        parts.push(format!("全部 {current} 个已是最新"));
    } else {
        parts.push(format!("可更新 {updatable}"));
        if locked_avail > 0 {
            parts.push(format!("已锁定跳过 {locked_avail}"));
        }
        if current > 0 {
            parts.push(format!("最新 {current}"));
        }
        if no_compat > 0 {
            parts.push(format!("无兼容版 {no_compat}"));
        }
        if unknown > 0 {
            parts.push(format!("未知 {unknown}"));
        }
    }
    let env_tag = format_env_tag(&st.mc_version, &st.loader);
    let summary = if env_tag.is_empty() {
        parts.join(" · ")
    } else {
        format!("{}（{env_tag}）", parts.join(" · "))
    };
    UpdateStats {
        updatable,
        locked,
        summary,
    }
}

fn image_of(icon: &Option<jar::Icon>) -> (bool, slint::Image) {
    if let Some(icon) = icon {
        let len = (icon.width as usize) * (icon.height as usize) * 4;
        if icon.width > 0 && icon.height > 0 && icon.rgba.len() == len {
            let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(icon.width, icon.height);
            buf.make_mut_bytes().copy_from_slice(&icon.rgba);
            return (true, slint::Image::from_rgba8(buf));
        }
    }
    (false, slint::Image::default())
}

fn hit(e: &jar::ModEntry, q: &str, filter: i32) -> bool {
    let by_state = match filter {
        1 => !e.disabled,
        2 => e.disabled,
        _ => true,
    };
    by_state
        && (q.is_empty()
            || e.name.to_lowercase().contains(q)
            || e.id.to_lowercase().contains(q)
            || e.file.to_lowercase().contains(q)
            || e.desc.to_lowercase().contains(q))
}

/// entries 里的一条 → 列表里的一行
fn item_of(
    i: usize,
    e: &jar::ModEntry,
    selected: bool,
    locked: bool,
    locks_unknown: bool,
    row: Option<&jar::updates::Row>,
) -> ModItem {
    let (has_icon, icon) = image_of(&e.icon);
    let ver = row
        .map(|r| r.current.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| e.version.trim());
    let (source_label, update_kind, update_text, candidate_ver) = match row {
        None => (String::new(), 0, String::new(), String::new()),
        Some(r) => {
            let src = if r
                .project_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
            {
                "Modrinth".to_string()
            } else {
                "未知".to_string()
            };
            match &r.status {
                jar::updates::Status::Available { version, .. } => {
                    let v = version.trim();
                    let text = if locks_unknown {
                        format!("发现新版本 {v}（锁定读取失败，状态未知）")
                    } else if locked {
                        format!("已锁定（发现新版本 {v}）")
                    } else {
                        format!("可更新：{v}")
                    };
                    (src, 1, text, v.to_string())
                }
                jar::updates::Status::Current => (src, 2, "已是最新".to_string(), String::new()),
                jar::updates::Status::NoCompatible => {
                    (src, 3, "当前环境无兼容版本".to_string(), String::new())
                }
                jar::updates::Status::Unknown(reason) => {
                    let reason = reason.trim();
                    let text = if reason.is_empty() {
                        "无法识别来源".to_string()
                    } else {
                        format!("未知：{reason}")
                    };
                    (src, 4, text, String::new())
                }
            }
        }
    };
    ModItem {
        idx: i as i32,
        name: SharedString::from(e.name.as_str()),
        id: SharedString::from(e.id.as_str()),
        ver: SharedString::from(ver),
        desc: SharedString::from(e.desc.as_str()),
        file_name: SharedString::from(e.file.as_str()),
        disabled: e.disabled,
        selected,
        has_icon,
        icon,
        locked: !locks_unknown && locked,
        source_label: SharedString::from(source_label),
        update_kind,
        update_text: SharedString::from(update_text),
        candidate_ver: SharedString::from(candidate_ver),
    }
}

/// 列表上方的汇总文案
fn state_text(has_ver: bool, scanning: bool, total: usize, off: usize) -> String {
    if !has_ver {
        "先在主页选一个版本".to_string()
    } else if scanning {
        "正在读取 mods…".to_string()
    } else if total == 0 {
        "这个版本还没装 Mod，可以点「从文件安装」".to_string()
    } else if off > 0 {
        format!("共 {total} 个 Mod · {off} 个已禁用")
    } else {
        format!("共 {total} 个 Mod")
    }
}

fn collect_ui_snapshot() -> Option<UiSnapshot> {
    let guard = lock();
    let st = guard.as_ref()?;
    let q = st.q.to_lowercase();
    let locks_unknown = st.lock_load_err.is_some();
    let items: Vec<ModItem> = st
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| hit(e, &q, st.filter))
        .map(|(i, e)| {
            let locked = !locks_unknown && st.locks.contains(&jar::updates::lock_key(e));
            let row = st.results.as_ref().and_then(|rows| rows.get(i));
            item_of(i, e, st.sel.contains(&i), locked, locks_unknown, row)
        })
        .collect();
    let total = st.entries.len();
    let off = st.entries.iter().filter(|e| e.disabled).count();
    let sel = st.sel.len();
    let has_ver = st.has_ver;
    let scanning = st.scanning;
    let checking = st.checking;
    let stats = update_stats(st);
    Some(UiSnapshot {
        items,
        total,
        off,
        sel,
        has_ver,
        scanning,
        checking,
        stats,
    })
}

fn apply_meta(u: &AppWindow, snap: &UiSnapshot, vis: usize) {
    u.set_mod_count(snap.total as i32);
    u.set_mod_off_count(snap.off as i32);
    u.set_mod_vis_count(vis as i32);
    u.set_mod_sel_count(snap.sel as i32);
    u.set_mod_state(SharedString::from(state_text(
        snap.has_ver,
        snap.scanning,
        snap.total,
        snap.off,
    )));
    u.set_mod_checking(snap.checking);
    u.set_mod_update_count(snap.stats.updatable as i32);
    u.set_mod_locked_count(snap.stats.locked as i32);
    u.set_mod_update_summary(SharedString::from(snap.stats.summary.as_str()));
}

/// 把当前状态刷到界面（搜索、勾选、列表、更新状态、计数）
fn rebuild(u: &AppWindow) {
    let Some(snap) = collect_ui_snapshot() else {
        return;
    };
    let vis = snap.items.len();
    apply_meta(u, &snap, vis);
    u.set_mod_items(ModelRc::new(VecModel::from(snap.items)));
}

/// 只把每行的数据就地刷一遍，不换 ModelRc：列表不会跳回顶部。
/// 可见的行和当前列表对不上（比如开关把某条筛掉了）时返回 false，交给调用方整表重建。
fn sync_rows(u: &AppWindow) -> bool {
    let Some(snap) = collect_ui_snapshot() else {
        return false;
    };
    let model = u.get_mod_items();
    if model.row_count() != snap.items.len() {
        return false;
    }
    let same = snap
        .items
        .iter()
        .enumerate()
        .all(|(row, it)| model.row_data(row).map(|cur| cur.idx == it.idx).unwrap_or(false));
    if !same {
        return false;
    }
    let vis = snap.items.len();
    apply_meta(u, &snap, vis);
    for (row, it) in snap.items.into_iter().enumerate() {
        model.set_row_data(row, it);
    }
    true
}

/// 只同步勾选状态：就地改选中标记，不重建列表，也不重算图标
fn sync_selection(u: &AppWindow) {
    let sel: Vec<usize> = {
        let guard = lock();
        match guard.as_ref() {
            Some(st) => st.sel.clone(),
            None => return,
        }
    };
    let model = u.get_mod_items();
    for row in 0..model.row_count() {
        if let Some(mut it) = model.row_data(row) {
            let want = sel.contains(&(it.idx.max(0) as usize));
            if it.selected != want {
                it.selected = want;
                model.set_row_data(row, it);
            }
        }
    }
    u.set_mod_sel_count(sel.len() as i32);
}

/// 进页时调用：读当前选中版本的 mods
pub(crate) fn enter(u: &AppWindow) {
    let name = u.get_sel_name().to_string();
    if name.trim().is_empty() {
        let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
        let check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        *lock() = Some(ModsState::empty(gen, check_gen, false));
        u.set_mod_q(SharedString::from(""));
        u.set_mod_filter(0);
        rebuild(u);
        return;
    }
    // 每次进页回到「全部」，避免上次停在「已禁用」时看不到已启用的
    if let Some(st) = lock().as_mut() {
        st.filter = 0;
        st.sel.clear();
    }
    u.set_mod_filter(0);
    scan(u, &name);
}

fn scan(u: &AppWindow, name: &str) {
    let game_root = paths::game_dir();
    let version_name = name.to_string();
    let instance_dir = game_root.join("versions").join(&version_name);
    let mods_dir = dir_of(&version_name);
    let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    {
        let mut guard = lock();
        let (q, filter) = guard
            .as_ref()
            .map(|st| (st.q.clone(), st.filter))
            .unwrap_or_else(|| (String::new(), 0));
        let mut next = ModsState::empty(gen, check_gen, true);
        next.q = q;
        next.filter = filter;
        next.scanning = true;
        next.game_root = game_root.clone();
        next.version_name = version_name.clone();
        next.instance_dir = instance_dir.clone();
        next.mods_dir = mods_dir.clone();
        *guard = Some(next);
    }
    // 扫描开始立即清空旧条目与旧检查结果，期间搜索/筛选不会重建陈旧列表
    rebuild(u);

    let weak = u.as_weak();
    std::thread::spawn(move || {
        let entries = jar::scan(&mods_dir);
        let snaps: Vec<FileSnap> = entries.iter().map(file_snap).collect();
        let locks_res = jar::updates::load_locks(&instance_dir);
        let (mc_version, loader) = instance_game_meta(&instance_dir);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            {
                let mut guard = lock();
                let Some(st) = guard.as_mut() else { return };
                if st.gen != gen {
                    return;
                }
                let target_ok = paths::game_dir() == game_root
                    && u.get_sel_name().as_str() == version_name
                    && dir_of(&version_name) == mods_dir;
                st.scanning = false;
                if target_ok {
                    st.entries = entries;
                    st.snaps = snaps;
                    st.results = None;
                    st.sel.clear();
                    st.mc_version = mc_version;
                    st.loader = loader;
                    match locks_res {
                        Ok(locks) => {
                            st.locks = locks;
                            st.lock_load_err = None;
                        }
                        Err(e) => {
                            st.locks.clear();
                            st.lock_load_err = Some(e);
                        }
                    }
                } else {
                    st.has_ver = false;
                    st.entries.clear();
                    st.snaps.clear();
                    st.results = None;
                    st.locks.clear();
                    st.sel.clear();
                }
            }
            rebuild(&u);
        });
    });
}

fn rescan(u: &AppWindow) {
    let name = u.get_sel_name().to_string();
    if name.trim().is_empty() {
        enter(u);
        return;
    }
    scan(u, &name);
}

fn run_update_check(
    ua: String,
    mc: String,
    loader: String,
    inputs: Vec<jar::updates::Input>,
) -> Vec<jar::updates::Row> {
    #[cfg(test)]
    if let Some(hook) = get_test_check_hook() {
        return hook(ua, mc, loader, inputs);
    }
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(jar::updates::check(&ua, &mc, &loader, inputs)),
        Err(e) => {
            let reason = format!("无法创建运行时：{e}");
            inputs
                .into_iter()
                .map(|_| jar::updates::Row {
                    project_id: None,
                    current: String::new(),
                    status: jar::updates::Status::Unknown(reason.clone()),
                })
                .collect()
        }
    }
}

fn entry_at(idx: i32) -> Option<jar::ModEntry> {
    let guard = lock();
    guard
        .as_ref()
        .and_then(|st| usize::try_from(idx).ok().and_then(|i| st.entries.get(i)))
        .cloned()
}

/// 把一次「启用/禁用」的结果记回状态：文件名与快照跟着变，免得下次还拿旧路径去改名，
/// 同时丢弃仍在途的旧更新检查响应；实例锁定集合不受影响。
fn mark_toggled(idx: usize, to: &Path, disabled: bool) {
    let mut guard = lock();
    let Some(st) = guard.as_mut() else { return };
    let Some(ent) = st.entries.get_mut(idx) else { return };
    ent.disabled = disabled;
    ent.path = to.to_path_buf();
    if let Some(name) = to.file_name().and_then(|s| s.to_str()) {
        ent.file = name.to_string();
    }
    let snap = file_snap(ent);
    if let Some(slot) = st.snaps.get_mut(idx) {
        *slot = snap;
    }
    if st.checking {
        st.check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
        st.checking = false;
    }
}

fn visible_indices() -> Vec<usize> {
    let guard = lock();
    let Some(st) = guard.as_ref() else { return Vec::new() };
    let q = st.q.to_lowercase();
    let filter = st.filter;
    st.entries
        .iter()
        .enumerate()
        .filter(|(_, e)| hit(e, &q, filter))
        .map(|(i, _)| i)
        .collect()
}

pub(crate) fn bind(ui: &AppWindow) {
    // 搜索
    {
        let u = ui.as_weak();
        ui.on_mod_search(move |q| {
            let Some(u) = u.upgrade() else { return };
            {
                let mut guard = lock();
                if let Some(st) = guard.as_mut() {
                    st.q = q.to_string();
                }
            }
            u.set_mod_q(q);
            rebuild(&u);
        });
    }
    // 刷新（进页、操作后由 Rust 自己调）
    {
        let u = ui.as_weak();
        ui.on_mod_refresh(move || {
            if let Some(u) = u.upgrade() {
                rescan(&u);
            }
        });
    }
    // 手动全表检查更新（只读 JAR；严格校验实例 MC 与加载器，不走资源页筛选）
    {
        let u = ui.as_weak();
        ui.on_mod_check_updates(move || {
            let Some(u) = u.upgrade() else { return };
            let prepared = {
                let mut guard = lock();
                let Some(st) = guard.as_mut() else {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                };
                if !st.has_ver {
                    drop(guard);
                    toast(&u, "先在主页选一个版本");
                    return;
                }
                if st.scanning {
                    drop(guard);
                    toast(&u, "正在读取 mods，请稍候");
                    return;
                }
                if st.checking {
                    drop(guard);
                    toast(&u, "正在检查更新，请稍候");
                    return;
                }
                if !target_matches_ui(st, &u) {
                    drop(guard);
                    toast(&u, "当前版本或游戏目录已变更，请先刷新 Mod 列表");
                    return;
                }
                if st.entries.is_empty() {
                    drop(guard);
                    toast(&u, "当前没有可检查的 Mod");
                    return;
                }
                let mc = st.mc_version.trim().to_string();
                let loader = st.loader.trim().to_string();
                if mc.is_empty() || loader.is_empty() {
                    let msg = match (mc.is_empty(), loader.is_empty()) {
                        (true, true) => "无法识别当前实例的 MC 版本与加载器，不能检查更新",
                        (true, false) => "无法识别当前实例的 MC 版本，不能检查更新",
                        (false, true) => "当前实例未识别到模组加载器，不能检查更新",
                        (false, false) => unreachable!(),
                    };
                    st.results = None;
                    st.check_summary = msg.to_string();
                    drop(guard);
                    if !sync_rows(&u) {
                        rebuild(&u);
                    }
                    toast(&u, msg);
                    return;
                }
                // 检查开始前核对上次扫描快照（path/exists/size/mtime/首尾摘要及目录文件集），
                // 发现任何漂移立即清空旧结果、触发重扫并终止本次检查，绝不覆盖旧快照套用旧条目。
                if has_mods_drift(st) {
                    let ver = st.version_name.clone();
                    st.results = None;
                    drop(guard);
                    toast(&u, "检测到 mods 目录已变化，正在重新扫描…");
                    scan(&u, &ver);
                    return;
                }
                let files_snap = st.snaps.clone();
                let inputs: Vec<jar::updates::Input> = files_snap
                    .iter()
                    .map(|s| jar::updates::Input {
                        path: s.path.clone(),
                        size: s.size,
                    })
                    .collect();
                let check_gen = CHECK_GEN.fetch_add(1, Ordering::Relaxed) + 1;
                st.check_gen = check_gen;
                st.checking = true;
                st.results = None;
                st.check_summary.clear();
                let target = CheckTarget {
                    scan_gen: st.gen,
                    check_gen,
                    game_root: st.game_root.clone(),
                    version_name: st.version_name.clone(),
                    instance_dir: st.instance_dir.clone(),
                    mods_dir: st.mods_dir.clone(),
                    mc,
                    loader,
                    files: files_snap,
                    retry_locks: st.lock_load_err.is_some(),
                };
                (target, inputs)
            };

            if !sync_rows(&u) {
                rebuild(&u);
            }

            let (target, inputs) = prepared;
            let check_gen = target.check_gen;
            let ua = modrinth_ua(&settings::Settings::load());
            let weak = u.as_weak();
            let spawned = std::thread::Builder::new().spawn(move || {
                let reloaded_locks = if target.retry_locks {
                    Some(jar::updates::load_locks(&target.instance_dir))
                } else {
                    None
                };
                let rows = run_update_check(ua, target.mc.clone(), target.loader.clone(), inputs);
                let disk_ok = snaps_match_disk(&target.mods_dir, &target.files);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    {
                        let mut guard = lock();
                        let Some(st) = guard.as_mut() else { return };
                        if st.gen != target.scan_gen || st.check_gen != target.check_gen {
                            return;
                        }
                        let still_valid = st.has_ver
                            && !st.scanning
                            && st.game_root == target.game_root
                            && st.instance_dir == target.instance_dir
                            && st.mods_dir == target.mods_dir
                            && st.version_name == target.version_name
                            && st.mc_version == target.mc
                            && st.loader == target.loader
                            && target_matches_ui(st, &u)
                            && st.snaps == target.files
                            && disk_ok
                            && !has_mods_drift(st);
                        st.checking = false;
                        if still_valid {
                            if let Some(res) = reloaded_locks {
                                if st.lock_load_err.is_some() {
                                    match res {
                                        Ok(locks) => {
                                            st.locks = locks;
                                            st.lock_load_err = None;
                                        }
                                        Err(e) => {
                                            st.locks.clear();
                                            st.lock_load_err = Some(e);
                                        }
                                    }
                                }
                            }
                            st.results = Some(rows);
                            st.check_summary.clear();
                        }
                    }
                    if !sync_rows(&u) {
                        rebuild(&u);
                    }
                });
            });
            if let Err(e) = spawned {
                {
                    let mut guard = lock();
                    if let Some(st) = guard.as_mut().filter(|st| st.check_gen == check_gen) {
                        st.checking = false;
                        st.check_summary = format!("启动更新检查失败：{e}");
                    }
                }
                if !sync_rows(&u) {
                    rebuild(&u);
                }
                show_error_brief(&u, format!("启动更新检查失败：{e}"));
            }
        });
    }
    // 行级锁定切换：显式操作、原子保存成功后才更新内存与 UI，失败提示且不假成功
    {
        let u = ui.as_weak();
        ui.on_mod_toggle_lock(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let prep = {
                let guard = lock();
                let Some(st) = guard.as_ref() else { return };
                if !st.has_ver || st.scanning {
                    return;
                }
                if !target_matches_ui(st, &u) {
                    drop(guard);
                    toast(&u, "当前版本或游戏目录已变更，请先刷新 Mod 列表");
                    return;
                }
                let Some(entry) = usize::try_from(idx).ok().and_then(|i| st.entries.get(i)) else {
                    return;
                };
                (
                    st.gen,
                    st.instance_dir.clone(),
                    entry.name.clone(),
                    jar::updates::lock_key(entry),
                    st.locks.clone(),
                    st.lock_load_err.is_some(),
                )
            };
            let (snap_gen, instance_dir, mod_name, key, mut next_locks, had_load_err) = prep;
            if had_load_err {
                match jar::updates::load_locks(&instance_dir) {
                    Ok(loaded) => next_locks = loaded,
                    Err(err) => {
                        {
                            let mut guard = lock();
                            if let Some(st) = guard
                                .as_mut()
                                .filter(|st| st.gen == snap_gen && st.instance_dir == instance_dir)
                            {
                                st.locks.clear();
                                st.lock_load_err = Some(err.clone());
                            }
                        }
                        if !sync_rows(&u) {
                            rebuild(&u);
                        }
                        show_error_brief(&u, format!("读取 Mod 锁定状态失败：{err}"));
                        return;
                    }
                }
            }
            let want_locked = if next_locks.contains(&key) {
                next_locks.remove(&key);
                false
            } else {
                next_locks.insert(key);
                true
            };
            if let Err(err) = jar::updates::save_locks(&instance_dir, &next_locks) {
                show_error_brief(&u, format!("保存 Mod 锁定失败：{err}"));
                return;
            }
            let applied = {
                let mut guard = lock();
                match guard.as_mut() {
                    Some(st)
                        if st.gen == snap_gen
                            && st.instance_dir == instance_dir
                            && target_matches_ui(st, &u) =>
                    {
                        st.locks = next_locks;
                        st.lock_load_err = None;
                        true
                    }
                    _ => false,
                }
            };
            if applied {
                if !sync_rows(&u) {
                    rebuild(&u);
                }
                toast(
                    &u,
                    &format!(
                        "{} {}",
                        if want_locked { "已锁定" } else { "已解锁" },
                        mod_name
                    ),
                );
            }
        });
    }
    // 打开 mods 文件夹
    {
        let u = ui.as_weak();
        ui.on_mod_open_dir(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_sel_name().to_string();
            if name.trim().is_empty() {
                toast(&u, "先在主页选一个版本");
                return;
            }
            open_path(&dir_of(&name), false);
        });
    }
    // 从文件安装
    {
        let u = ui.as_weak();
        ui.on_mod_pick_file(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_sel_name().to_string();
            if name.trim().is_empty() {
                toast(&u, "先在主页选一个版本");
                return;
            }
            let dir = dir_of(&name);
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("选择要安装的 Mod")
                    .add_filter("Mod", &["jar"])
                    .pick_file();
                let Some(path) = picked else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    match jar::install_file(&path, &dir) {
                        Ok(dst) => {
                            let file = dst
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Mod")
                                .to_string();
                            toast(&u, &format!("已安装 {file}"));
                            rescan(&u);
                        }
                        Err(e) => show_error_brief(&u, format!("安装 Mod 失败：{e}")),
                    }
                });
            });
        });
    }
    // 筛选：全部 / 启用中 / 已禁用
    {
        let u = ui.as_weak();
        ui.on_mod_filter_set(move |f| {
            let Some(u) = u.upgrade() else { return };
            let f = f.clamp(0, 2);
            if let Some(st) = lock().as_mut() {
                st.filter = f;
            }
            u.set_mod_filter(f);
            rebuild(&u);
        });
    }
    // 勾选单个
    {
        let u = ui.as_weak();
        ui.on_mod_select(move |idx| {
            let Some(u) = u.upgrade() else { return };
            {
                let mut guard = lock();
                if let Some(st) = guard.as_mut() {
                    if let Some(idx) = usize::try_from(idx).ok().filter(|&i| i < st.entries.len()) {
                        if let Some(pos) = st.sel.iter().position(|&x| x == idx) {
                            st.sel.remove(pos);
                        } else {
                            st.sel.push(idx);
                        }
                    }
                }
            }
            sync_selection(&u);
        });
    }
    // 全选 / 取消全选（按当前搜索结果）
    {
        let u = ui.as_weak();
        ui.on_mod_select_all(move || {
            let Some(u) = u.upgrade() else { return };
            let all = visible_indices();
            {
                let mut guard = lock();
                if let Some(st) = guard.as_mut() {
                    let every = !all.is_empty() && all.iter().all(|i| st.sel.contains(i));
                    if every {
                        st.sel.clear();
                    } else {
                        st.sel = all;
                    }
                }
            }
            sync_selection(&u);
        });
    }
    // 清空勾选
    {
        let u = ui.as_weak();
        ui.on_mod_clear_sel(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(st) = lock().as_mut() {
                st.sel.clear();
            }
            sync_selection(&u);
        });
    }
    // 详情：跳到「资源下载」里这个 Mod 的 Modrinth 页面（先按 jar 反查项目）
    {
        let u = ui.as_weak();
        ui.on_mod_detail(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let Some(e) = entry_at(idx) else { return };
            crate::ui::resource::open_mod(&u, &e);
        });
    }
    // 详情里「打开所在文件夹」
    {
        let u = ui.as_weak();
        ui.on_mod_detail_folder(move || {
            let Some(_u) = u.upgrade() else { return };
            if let Some(e) = entry_at(DETAIL_IDX.load(Ordering::Relaxed)) {
                open_path(&e.path, true);
            }
        });
    }
    // 单条禁用 / 启用（列表里的开关）
    {
        let u = ui.as_weak();
        ui.on_mod_toggle(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let Some(e) = entry_at(idx) else { return };
            let target = !e.disabled;
            match jar::set_disabled(&e, target) {
                Ok(to) => {
                    // 只改这一条的状态与文件名，不整表重扫：列表停在原处，不跳回顶部
                    mark_toggled(idx.max(0) as usize, &to, target);
                    if !sync_rows(&u) {
                        rebuild(&u);
                    }
                    toast(
                        &u,
                        &format!(
                            "{} {}",
                            if target { "已禁用" } else { "已启用" },
                            e.name
                        ),
                    );
                }
                Err(err) => show_error_brief(&u, format!("操作 Mod 失败：{err}")),
            }
        });
    }
    // 单条卸载：先弹确认
    {
        let u = ui.as_weak();
        ui.on_mod_uninstall(move |idx| {
            let Some(u) = u.upgrade() else { return };
            let Some(e) = entry_at(idx) else { return };
            u.set_mod_del_idx(idx);
            u.set_mod_del_tip(SharedString::from(format!(
                "将删除「{}」（{}），文件会从 mods 目录里移除，不可恢复。",
                e.name, e.file
            )));
            u.set_show_mod_del(true);
        });
    }
    // 批量：0 启用 / 1 禁用 / 2 卸载（卸载先确认）
    {
        let u = ui.as_weak();
        ui.on_mod_batch(move |kind| {
            let Some(u) = u.upgrade() else { return };
            let sel: Vec<usize> = {
                let guard = lock();
                guard.as_ref().map(|st| st.sel.clone()).unwrap_or_default()
            };
            if sel.is_empty() {
                return;
            }
            if kind == 2 {
                u.set_mod_del_idx(-1);
                u.set_mod_del_tip(SharedString::from(format!(
                    "将删除选中的 {} 个 Mod 文件，不可恢复。",
                    sel.len()
                )));
                u.set_show_mod_del(true);
                return;
            }
            let disabled = kind == 1;
            let (mut ok, mut fail) = (0usize, 0usize);
            for idx in sel {
                if let Some(e) = entry_at(idx as i32) {
                    if e.disabled == disabled {
                        ok += 1;
                        continue;
                    }
                    match jar::set_disabled(&e, disabled) {
                        Ok(to) => {
                            mark_toggled(idx, &to, disabled);
                            ok += 1;
                        }
                        Err(_) => fail += 1,
                    }
                }
            }
            // 就地刷行，别整表重扫把列表滚回顶部
            if !sync_rows(&u) {
                rebuild(&u);
            }
            let verb = if disabled { "禁用" } else { "启用" };
            if fail == 0 {
                toast(&u, &format!("已{verb} {ok} 个 Mod"));
            } else {
                toast(&u, &format!("已{verb} {ok} 个，{fail} 个失败"));
            }
        });
    }
    // 确认卸载
    {
        let u = ui.as_weak();
        ui.on_mod_del_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            let idx = u.get_mod_del_idx();
            let targets: Vec<jar::ModEntry> = if idx >= 0 {
                entry_at(idx).into_iter().collect()
            } else {
                let sel = {
                    let guard = lock();
                    guard.as_ref().map(|st| st.sel.clone()).unwrap_or_default()
                };
                sel.iter().filter_map(|&i| entry_at(i as i32)).collect()
            };
            if targets.is_empty() {
                u.set_show_mod_del(false);
                return;
            }
            let (mut ok, mut fail) = (0usize, 0usize);
            for e in &targets {
                match jar::remove(e) {
                    Ok(_) => ok += 1,
                    Err(_) => fail += 1,
                }
            }
            u.set_show_mod_del(false);
            if fail == 0 {
                if targets.len() == 1 {
                    toast(&u, &format!("已卸载 {}", targets[0].name));
                } else {
                    toast(&u, &format!("已卸载 {ok} 个 Mod"));
                }
            } else {
                toast(&u, &format!("已卸载 {ok} 个，{fail} 个失败"));
            }
            rescan(&u);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Arc};
    use std::time::Instant;

    struct HookGuard;

    impl HookGuard {
        fn set(
            f: impl Fn(String, String, String, Vec<jar::updates::Input>) -> Vec<jar::updates::Row>
                + Send
                + Sync
                + 'static,
        ) -> Self {
            *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
            Self
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    fn reset_mods_state() {
        *lock() = None;
        *TEST_CHECK_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn write_test_jar(path: &Path, id: &str, name: &str, version: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opt = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.start_file("fabric.mod.json", opt).unwrap();
        let body = format!(
            r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}","description":"Test mod {name}"}}"#
        );
        zw.write_all(body.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    fn create_test_instance(game_root: &Path, id: &str, mc: &str, loader_lib: Option<&str>) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(&vdir).unwrap();
        let libs = match loader_lib {
            Some(coord) => format!(r#"[{{"name":"{coord}"}}]"#),
            None => "[]".to_string(),
        };
        let json = format!(
            r#"{{"id":"{id}","inheritsFrom":"{mc}","type":"release","libraries":{libs}}}"#
        );
        std::fs::write(vdir.join(format!("{id}.json")), json).unwrap();
    }

    fn wait_until(
        ui: &AppWindow,
        predicate: impl Fn(&AppWindow) -> bool + 'static,
        timeout: Duration,
        message: &str,
    ) {
        let predicate = Rc::new(predicate);
        if predicate(ui) {
            return;
        }
        let deadline = Instant::now() + timeout;
        let timer = slint::Timer::default();
        let weak = ui.as_weak();
        let pred_timer = Rc::clone(&predicate);
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(20), move || {
            if weak.upgrade().is_none_or(|u| pred_timer(&u)) || Instant::now() >= deadline {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(predicate(ui), "{message}");
    }

    fn pump_events(ms: u64) {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, Duration::from_millis(ms), || {
            let _ = slint::quit_event_loop();
        });
        slint::run_event_loop_until_quit().unwrap();
    }

    fn wait_scan_done(ui: &AppWindow, message: &str) {
        wait_until(
            ui,
            |u| {
                u.get_mod_state().as_str() != "正在读取 mods…"
                    && lock().as_ref().is_none_or(|st| !st.scanning)
            },
            Duration::from_secs(10),
            message,
        );
    }

    fn wait_flag(flag: &Arc<AtomicBool>, timeout: Duration, message: &str) {
        let deadline = Instant::now() + timeout;
        while !flag.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(10));
        }
        pump_events(80);
    }

    fn mod_rows(ui: &AppWindow) -> Vec<ModItem> {
        let model = ui.get_mod_items();
        (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect()
    }

    fn find_row(ui: &AppWindow, id: &str) -> ModItem {
        mod_rows(ui)
            .into_iter()
            .find(|it| it.id.as_str() == id)
            .unwrap_or_else(|| panic!("未找到 mod 行：{id}"))
    }

    fn sample_rows(inputs: &[jar::updates::Input]) -> Vec<jar::updates::Row> {
        inputs
            .iter()
            .map(|inp| {
                let name = inp
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if name.starts_with("alpha") {
                    jar::updates::Row {
                        project_id: Some("proj-alpha".into()),
                        current: "1.0.0".into(),
                        status: jar::updates::Status::Available {
                            version_id: "ver-alpha-2".into(),
                            version: "1.2.0".into(),
                        },
                    }
                } else if name.starts_with("beta") {
                    jar::updates::Row {
                        project_id: Some("proj-beta".into()),
                        current: "2.0.0".into(),
                        status: jar::updates::Status::Current,
                    }
                } else if name.starts_with("gamma") {
                    jar::updates::Row {
                        project_id: Some("proj-gamma".into()),
                        current: "0.5.0".into(),
                        status: jar::updates::Status::Available {
                            version_id: "ver-gamma-2".into(),
                            version: "0.9.0".into(),
                        },
                    }
                } else {
                    jar::updates::Row {
                        project_id: None,
                        current: "0.1.0".into(),
                        status: jar::updates::Status::Unknown("未在 Modrinth 收录".into()),
                    }
                }
            })
            .collect()
    }

    fn find_all_files(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
        let mut out = std::collections::BTreeSet::new();
        let Ok(rd) = std::fs::read_dir(dir) else {
            return out;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(find_all_files(&p));
            } else if p.is_file() {
                out.insert(p);
            }
        }
        out
    }

    #[test]
    fn update_stats_and_item_mapping_separate_locks_from_results() {
        let e1 = jar::ModEntry {
            name: "Alpha".into(),
            id: "alpha".into(),
            version: "1.0.0".into(),
            file: "alpha.jar".into(),
            path: PathBuf::from("alpha.jar"),
            ..Default::default()
        };
        let e2 = jar::ModEntry {
            name: "Local".into(),
            id: "local".into(),
            version: "0.1.0".into(),
            file: "local.jar".into(),
            path: PathBuf::from("local.jar"),
            ..Default::default()
        };
        let r1 = jar::updates::Row {
            project_id: Some("proj-alpha".into()),
            current: "1.0.0".into(),
            status: jar::updates::Status::Available {
                version_id: "v2".into(),
                version: "1.2.0".into(),
            },
        };
        let r2 = jar::updates::Row {
            project_id: None,
            current: String::new(),
            status: jar::updates::Status::Unknown("本地自制".into()),
        };

        let mut st = ModsState::empty(1, 1, true);
        st.mc_version = "1.21.1".into();
        st.loader = "fabric".into();
        st.entries = vec![e1.clone(), e2.clone()];
        st.results = Some(vec![r1.clone(), r2.clone()]);

        let s0 = update_stats(&st);
        assert_eq!(s0.updatable, 1);
        assert_eq!(s0.locked, 0);
        assert!(s0.summary.contains("可更新 1"));

        let row_unlocked = item_of(0, &e1, false, false, false, Some(&r1));
        assert_eq!(row_unlocked.source_label.as_str(), "Modrinth");
        assert_eq!(row_unlocked.update_kind, 1);
        assert_eq!(row_unlocked.candidate_ver.as_str(), "1.2.0");
        assert!(row_unlocked.update_text.contains("1.2.0"));

        let row_unknown = item_of(1, &e2, false, false, false, Some(&r2));
        assert_eq!(row_unknown.source_label.as_str(), "未知");
        assert_eq!(row_unknown.ver.as_str(), "0.1.0");
        assert_eq!(row_unknown.update_kind, 4);
        assert!(row_unknown.update_text.contains("本地自制"));

        // 切锁后结果不变，Available && !locked 计数立即减少
        st.locks.insert(jar::updates::lock_key(&e1));
        let s1 = update_stats(&st);
        assert_eq!(s1.updatable, 0);
        assert_eq!(s1.locked, 1);
        assert!(s1.summary.contains("已锁定跳过 1"));
        let row_locked = item_of(0, &e1, false, true, false, Some(&r1));
        assert!(row_locked.locked);
        assert!(row_locked.update_text.contains("已锁定"));
    }

    #[test]
    fn lock_load_error_pauses_updatable_count_until_recovered() {
        let e1 = jar::ModEntry {
            name: "Alpha".into(),
            id: "alpha".into(),
            version: "1.0.0".into(),
            file: "alpha.jar".into(),
            path: PathBuf::from("alpha.jar"),
            ..Default::default()
        };
        let e2 = jar::ModEntry {
            name: "Gamma".into(),
            id: "gamma".into(),
            version: "0.5.0".into(),
            file: "gamma.jar".into(),
            path: PathBuf::from("gamma.jar"),
            ..Default::default()
        };
        let r1 = jar::updates::Row {
            project_id: Some("proj-alpha".into()),
            current: "1.0.0".into(),
            status: jar::updates::Status::Available {
                version_id: "v2".into(),
                version: "1.2.0".into(),
            },
        };
        let r2 = jar::updates::Row {
            project_id: Some("proj-gamma".into()),
            current: "0.5.0".into(),
            status: jar::updates::Status::Available {
                version_id: "v3".into(),
                version: "0.9.0".into(),
            },
        };

        let mut st = ModsState::empty(1, 1, true);
        st.mc_version = "1.21.1".into();
        st.loader = "fabric".into();
        st.entries = vec![e1.clone(), e2];
        st.results = Some(vec![r1.clone(), r2]);
        st.lock_load_err = Some("锁文件 JSON 损坏".into());

        let paused = update_stats(&st);
        assert_eq!(paused.updatable, 0, "锁读取失败时必须暂停可更新计数");
        assert_eq!(paused.locked, 0);
        assert!(paused.summary.contains("读取锁定失败：锁文件 JSON 损坏"));
        assert!(paused.summary.contains("已暂停可更新计数"));

        let row_uncertain = item_of(0, &e1, false, false, true, Some(&r1));
        assert!(!row_uncertain.locked);
        assert_eq!(row_uncertain.update_kind, 1);
        assert!(
            row_uncertain.update_text.contains("锁定读取失败"),
            "锁读取失败时不得按未锁定展示可更新"
        );

        // 重读恢复成功后，立即按真实锁集恢复计数并清除报错
        st.lock_load_err = None;
        st.locks.insert(jar::updates::lock_key(&e1));
        let recovered = update_stats(&st);
        assert_eq!(recovered.updatable, 1);
        assert_eq!(recovered.locked, 1);
        assert!(recovered.summary.contains("可更新 1"));
        assert!(recovered.summary.contains("已锁定跳过 1"));
        assert!(!recovered.summary.contains("读取锁定失败"));
    }

    #[test]
    fn same_path_jar_replacement_triggers_drift_detection() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-drift-{}", uuid::Uuid::new_v4()));
        let mods_dir = dir.join("mods");
        let jar_path = mods_dir.join("slot.jar");
        write_test_jar(&jar_path, "aaaa", "ModA", "1.0.0");

        let entries = jar::scan(&mods_dir);
        let snaps: Vec<FileSnap> = entries.iter().map(file_snap).collect();
        let mut st = ModsState::empty(1, 1, true);
        st.mods_dir = mods_dir.clone();
        st.entries = entries;
        st.snaps = snaps;
        assert!(!has_mods_drift(&st));

        // 同路径替换为等长不同内容的 JAR（即使同字节大小、同一时间戳内也必须检出漂移）
        write_test_jar(&jar_path, "bbbb", "ModB", "1.0.0");
        assert!(
            has_mods_drift(&st),
            "同路径替换不同 JAR 必须被扫描快照检出漂移"
        );

        // 重扫后恢复无漂移，再新增一个 JAR 同样检出漂移
        let entries2 = jar::scan(&mods_dir);
        st.snaps = entries2.iter().map(file_snap).collect();
        st.entries = entries2;
        assert!(!has_mods_drift(&st));
        write_test_jar(&mods_dir.join("extra.jar"), "extra", "ExtraMod", "1.0.0");
        assert!(has_mods_drift(&st), "mods 目录新增 JAR 必须检出漂移");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调，使用 Temp/ 独立临时游戏根验证 G06 Mod 检查更新与锁定"]
    fn mod_update_callbacks() {
        reset_mods_state();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-mod-updates-{}", uuid::Uuid::new_v4()));
        let game_root_a = root.join("root-a");
        let game_root_b = root.join("root-b");
        std::fs::create_dir_all(&game_root_a).unwrap();
        std::fs::create_dir_all(&game_root_b).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        let _ = paths::init();
        paths::set_game_root(&game_root_a.to_string_lossy());
        paths::ensure_dirs().unwrap();

        // 共享 mods 模式：验证两个实例共享同一 mods 目录但锁定相互独立
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = false;
        cfg.save().unwrap();

        create_test_instance(
            &game_root_a,
            "FabricA",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(
            &game_root_a,
            "FabricB",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(
            &game_root_a,
            "FabricFailSave",
            "1.21.1",
            Some("net.fabricmc:fabric-loader:0.16.14"),
        );
        create_test_instance(&game_root_a, "VanillaOnly", "1.21.1", None);
        create_test_instance(
            &game_root_b,
            "FabricA",
            "1.20.4",
            Some("net.minecraftforge:forge:1.20.4-49.0.30"),
        );

        let shared_mods = game_root_a.join("mods");
        let alpha_path = shared_mods.join("alpha.jar");
        let beta_path = shared_mods.join("beta.jar");
        let gamma_path = shared_mods.join("gamma.jar.disabled");
        let local_path = shared_mods.join("local.jar");
        write_test_jar(&alpha_path, "alpha", "AlphaMod", "1.0.0");
        write_test_jar(&beta_path, "beta", "BetaMod", "2.0.0");
        write_test_jar(&gamma_path, "gamma", "GammaMod", "0.5.0");
        write_test_jar(&local_path, "localonly", "LocalMod", "0.1.0");

        let ui = AppWindow::new().unwrap();
        // 故意在资源页放不同 MC/加载器，验证检查更新绝不取资源页筛选
        ui.set_res_mc_label(SharedString::from("1.18.2"));
        ui.set_res_loader_label(SharedString::from("加载器：Quilt"));
        bind(&ui);

        // 1. 缺加载器的原版实例：禁止宽松查询
        {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&calls);
            let _hook = HookGuard::set(move |_, _, _, _| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            });
            ui.set_sel_name(SharedString::from("VanillaOnly"));
            enter(&ui);
            wait_scan_done(&ui, "VanillaOnly 扫描超时");
            ui.invoke_mod_check_updates();
            assert_eq!(calls.load(Ordering::SeqCst), 0, "缺加载器时不得发起查询");
            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0);
            assert!(ui.get_mod_update_summary().contains("加载器"));
        }

        // 2. 手动全表检查（含 .disabled），校验只读不改 JAR，验证来源/候选/未知原因与计数
        let before_bytes: Vec<(PathBuf, Vec<u8>)> = [&alpha_path, &beta_path, &gamma_path, &local_path]
            .iter()
            .map(|p| ((*p).clone(), std::fs::read(p).unwrap()))
            .collect();
        let before_snaps: Vec<FileSnap> = [&alpha_path, &beta_path, &gamma_path, &local_path]
            .iter()
            .map(|p| disk_snap(p, 0))
            .collect();

        ui.set_sel_name(SharedString::from("FabricA"));
        enter(&ui);
        wait_scan_done(&ui, "FabricA 扫描超时");
        assert_eq!(ui.get_mod_count(), 4);
        assert_eq!(ui.get_mod_update_count(), 0, "进入页面不应自动联网检查");
        assert_eq!(find_row(&ui, "alpha").update_kind, 0);

        {
            let seen_meta = Arc::new(Mutex::new(None::<(String, String, usize)>));
            let seen_bg = Arc::clone(&seen_meta);
            let _hook = HookGuard::set(move |_, mc, loader, inputs| {
                *seen_bg.lock().unwrap() = Some((mc, loader, inputs.len()));
                sample_rows(&inputs)
            });
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "FabricA 检查更新超时",
            );
            let got = seen_meta.lock().unwrap().clone().expect("应调用一次 check");
            assert_eq!(got, ("1.21.1".into(), "fabric".into(), 4));
        }

        // 只读检查不得改动任何 JAR 内容或时间
        for (p, orig) in &before_bytes {
            assert_eq!(std::fs::read(p).unwrap(), *orig, "检查更新不得修改 JAR");
        }
        for (p, orig) in [&alpha_path, &beta_path, &gamma_path, &local_path]
            .iter()
            .zip(&before_snaps)
        {
            assert_eq!(disk_snap(p, 0), *orig, "检查更新不得改动 JAR 快照");
        }

        let alpha = find_row(&ui, "alpha");
        let beta = find_row(&ui, "beta");
        let gamma = find_row(&ui, "gamma");
        let local = find_row(&ui, "localonly");
        assert_eq!(alpha.source_label.as_str(), "Modrinth");
        assert_eq!(alpha.update_kind, 1);
        assert_eq!(alpha.candidate_ver.as_str(), "1.2.0");
        assert!(!alpha.locked);
        assert_eq!(beta.source_label.as_str(), "Modrinth");
        assert_eq!(beta.update_kind, 2);
        assert!(gamma.disabled);
        assert_eq!(gamma.source_label.as_str(), "Modrinth");
        assert_eq!(gamma.update_kind, 1);
        assert_eq!(gamma.candidate_ver.as_str(), "0.9.0");
        assert_eq!(local.source_label.as_str(), "未知");
        assert_eq!(local.update_kind, 4);
        assert!(local.update_text.contains("未在 Modrinth 收录"));
        assert_eq!(ui.get_mod_update_count(), 2);

        // 3. 行级切锁：Available && !locked 计数即时生效，筛选与搜索交互正常
        ui.invoke_mod_toggle_lock(alpha.idx);
        assert_eq!(ui.get_mod_locked_count(), 1);
        assert_eq!(ui.get_mod_update_count(), 1, "锁定后应立即从可更新计数排除");
        assert!(find_row(&ui, "alpha").locked);
        assert!(ui.get_mod_update_summary().contains("已锁定跳过 1"));

        // 筛选到「已禁用」后切锁 gamma，计数归零且仍保留结果
        ui.invoke_mod_filter_set(2);
        assert_eq!(ui.get_mod_vis_count(), 1);
        let gamma_filtered = find_row(&ui, "gamma");
        ui.invoke_mod_toggle_lock(gamma_filtered.idx);
        assert_eq!(ui.get_mod_locked_count(), 2);
        assert_eq!(ui.get_mod_update_count(), 0);
        // 解锁 gamma，保留 alpha 锁定
        ui.invoke_mod_toggle_lock(gamma_filtered.idx);
        assert_eq!(ui.get_mod_locked_count(), 1);
        assert_eq!(ui.get_mod_update_count(), 1);
        ui.invoke_mod_filter_set(0);

        // 搜索过滤保持锁定与检查结果
        ui.invoke_mod_search(SharedString::from("alpha"));
        assert_eq!(ui.get_mod_vis_count(), 1);
        assert!(find_row(&ui, "alpha").locked);
        assert_eq!(find_row(&ui, "alpha").update_kind, 1);
        ui.invoke_mod_search(SharedString::from(""));

        // 4. 启禁用与重启后锁定均保留
        let alpha_idx = find_row(&ui, "alpha").idx;
        ui.invoke_mod_toggle(alpha_idx);
        let alpha_off = find_row(&ui, "alpha");
        assert!(alpha_off.disabled);
        assert!(alpha_off.locked, "禁用后锁必须保留");
        assert_eq!(ui.get_mod_locked_count(), 1);

        // 模拟重启（清空进程内存状态并重新 enter）
        *lock() = None;
        enter(&ui);
        wait_scan_done(&ui, "重启重扫超时");
        let alpha_after_restart = find_row(&ui, "alpha");
        assert!(alpha_after_restart.disabled);
        assert!(alpha_after_restart.locked, "重启后锁必须从实例目录恢复");
        assert_eq!(ui.get_mod_locked_count(), 1);

        // 恢复启用，锁依然保留
        ui.invoke_mod_toggle(alpha_after_restart.idx);
        assert!(!find_row(&ui, "alpha").disabled);
        assert!(find_row(&ui, "alpha").locked, "重新启用后锁必须保留");

        // 5. 共享 mods 两实例锁互相独立
        ui.set_sel_name(SharedString::from("FabricB"));
        enter(&ui);
        wait_scan_done(&ui, "FabricB 扫描超时");
        assert_eq!(ui.get_mod_count(), 4);
        assert_eq!(ui.get_mod_locked_count(), 0, "FabricB 不应继承 FabricA 的锁");
        assert!(!find_row(&ui, "alpha").locked);
        let beta_b_idx = find_row(&ui, "beta").idx;
        ui.invoke_mod_toggle_lock(beta_b_idx);
        assert!(find_row(&ui, "beta").locked);
        assert_eq!(ui.get_mod_locked_count(), 1);

        ui.set_sel_name(SharedString::from("FabricA"));
        enter(&ui);
        wait_scan_done(&ui, "切回 FabricA 扫描超时");
        assert!(find_row(&ui, "alpha").locked);
        assert!(!find_row(&ui, "beta").locked, "FabricA 锁不应被 FabricB 污染");

        // 6. 保存锁失败不假成功（把目标实例目录替换为普通文件，保证 save_locks 失败）
        ui.set_sel_name(SharedString::from("FabricFailSave"));
        enter(&ui);
        wait_scan_done(&ui, "FabricFailSave 扫描超时");
        {
            let _hook = HookGuard::set(move |_, _, _, inputs| sample_rows(&inputs));
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 2,
                Duration::from_secs(10),
                "FabricFailSave 检查更新超时",
            );
        }
        let fail_vdir = game_root_a.join("versions").join("FabricFailSave");
        std::fs::remove_dir_all(&fail_vdir).unwrap();
        std::fs::write(&fail_vdir, b"not-a-directory").unwrap();
        ui.set_show_error(false);
        ui.set_error_brief(SharedString::default());
        let fail_alpha_idx = find_row(&ui, "alpha").idx;
        ui.invoke_mod_toggle_lock(fail_alpha_idx);
        assert!(ui.get_show_error(), "保存锁失败必须弹出错误提示");
        assert!(!find_row(&ui, "alpha").locked, "保存失败不得假成功更新行锁状态");
        assert_eq!(ui.get_mod_locked_count(), 0);
        assert_eq!(ui.get_mod_update_count(), 2, "保存失败不得改写可更新计数");
        ui.set_show_error(false);

        // 7. 扫描开始清空旧条目与检查结果，扫描期间搜索不重建陈旧列表
        ui.set_sel_name(SharedString::from("FabricA"));
        scan(&ui, "FabricA");
        assert_eq!(ui.get_mod_items().row_count(), 0);
        assert_eq!(ui.get_mod_count(), 0);
        assert_eq!(ui.get_mod_update_count(), 0);
        assert_eq!(ui.get_mod_state().as_str(), "正在读取 mods…");
        ui.invoke_mod_search(SharedString::from("alpha"));
        assert_eq!(
            ui.get_mod_items().row_count(),
            0,
            "扫描中搜索不得重建陈旧列表"
        );
        assert_eq!(ui.get_mod_state().as_str(), "正在读取 mods…");
        ui.invoke_mod_search(SharedString::from(""));
        wait_scan_done(&ui, "FabricA 扫描完成超时");

        // 8a. 迟到回调丢弃：检查进行中切换实例
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8a check 未启动");
            assert!(ui.get_mod_checking());

            ui.set_sel_name(SharedString::from("FabricB"));
            enter(&ui);
            wait_scan_done(&ui, "8a 切实例扫描超时");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8a 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "切实例后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 8b. 迟到回调丢弃：检查进行中切换游戏根（同名实例 FabricA）
        ui.set_sel_name(SharedString::from("FabricA"));
        enter(&ui);
        wait_scan_done(&ui, "8b 准备 FabricA 超时");
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8b check 未启动");

            paths::set_game_root(&game_root_b.to_string_lossy());
            // 切根后未重扫直接切锁也必须拒绝，不写入错误根
            let before_locked = ui.get_mod_locked_count();
            ui.invoke_mod_toggle_lock(find_row(&ui, "beta").idx);
            assert_eq!(ui.get_mod_locked_count(), before_locked);
            assert!(
                jar::updates::load_locks(&game_root_b.join("versions").join("FabricA"))
                    .unwrap()
                    .is_empty(),
                "切根后拒绝切锁不得写入新根"
            );

            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8b 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "切游戏根后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
            paths::set_game_root(&game_root_a.to_string_lossy());
        }

        // 8c. 迟到回调丢弃：检查进行中重扫
        enter(&ui);
        wait_scan_done(&ui, "8c 准备 FabricA 超时");
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8c check 未启动");

            ui.invoke_mod_refresh();
            wait_scan_done(&ui, "8c 重扫超时");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8c 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "重扫后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 8d. 迟到回调丢弃：检查进行中启禁用变化
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8d check 未启动");
            assert!(ui.get_mod_checking());

            let beta_idx = find_row(&ui, "beta").idx;
            ui.invoke_mod_toggle(beta_idx);
            assert!(!ui.get_mod_checking(), "启禁用后应立即作废在途检查");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8d 迟到回调未返回");

            assert_eq!(ui.get_mod_update_count(), 0, "启禁用后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 8e. 迟到回调丢弃：检查进行中磁盘文件发生变化（size/mtime/摘要快照不匹配）
        {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(started_tx);
            let (release_tx, release_rx) = mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let finished = Arc::new(AtomicBool::new(false));
            let fin_bg = Arc::clone(&finished);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
                let out = sample_rows(&inputs);
                fin_bg.store(true, Ordering::SeqCst);
                out
            });
            ui.invoke_mod_check_updates();
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("8e check 未启动");

            write_test_jar(&local_path, "localonly", "LocalModChanged", "0.1.1-extra");
            let _ = release_tx.send(());
            wait_flag(&finished, Duration::from_secs(5), "8e 迟到回调未返回");

            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "文件快照变化后的迟到结果必须丢弃");
            assert!(mod_rows(&ui).iter().all(|it| it.update_kind == 0));
        }

        // 9. 锁读取失败：检查完成后保留明确错误提示、暂停 Available && !locked 计数，重读成功后恢复
        {
            create_test_instance(
                &game_root_a,
                "FabricBadLock",
                "1.21.1",
                Some("net.fabricmc:fabric-loader:0.16.14"),
            );
            let bad_vdir = game_root_a.join("versions").join("FabricBadLock");
            let before_files = find_all_files(&bad_vdir);
            let mut valid_locks = jar::updates::Locks::new();
            let alpha_entry = jar::scan(&shared_mods)
                .into_iter()
                .find(|e| e.id == "alpha")
                .expect("应扫描到 alpha");
            valid_locks.insert(jar::updates::lock_key(&alpha_entry));
            jar::updates::save_locks(&bad_vdir, &valid_locks).unwrap();

            let lock_files: Vec<(PathBuf, Vec<u8>)> = find_all_files(&bad_vdir)
                .difference(&before_files)
                .map(|p| (p.clone(), std::fs::read(p).unwrap()))
                .collect();
            assert!(!lock_files.is_empty(), "save_locks 应在实例目录写入锁文件");
            for (p, _) in &lock_files {
                std::fs::write(p, b"{corrupted-lock-json").unwrap();
            }
            assert!(
                jar::updates::load_locks(&bad_vdir).is_err(),
                "损坏后的锁文件应触发 load_locks 错误"
            );

            ui.set_sel_name(SharedString::from("FabricBadLock"));
            enter(&ui);
            wait_scan_done(&ui, "FabricBadLock 扫描超时");
            assert!(
                ui.get_mod_update_summary().contains("读取锁定失败"),
                "扫描读锁失败时应展示明确提示"
            );

            let _hook = HookGuard::set(move |_, _, _, inputs| sample_rows(&inputs));
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && find_row(u, "alpha").update_kind == 1,
                Duration::from_secs(10),
                "FabricBadLock 检查更新超时",
            );
            assert_eq!(
                ui.get_mod_update_count(),
                0,
                "锁读取失败时不得将候选误按未锁定计入可更新数"
            );
            assert_eq!(ui.get_mod_locked_count(), 0);
            assert!(
                ui.get_mod_update_summary().contains("读取锁定失败"),
                "检查完成后读取锁定失败提示不得消失"
            );
            assert!(ui.get_mod_update_summary().contains("已暂停可更新计数"));
            assert!(find_row(&ui, "alpha").update_text.contains("锁定读取失败"));

            // 损坏状态下点锁切换必须报错，且不得覆盖磁盘损坏文件
            ui.set_show_error(false);
            ui.invoke_mod_toggle_lock(find_row(&ui, "alpha").idx);
            assert!(ui.get_show_error());
            assert_eq!(ui.get_mod_update_count(), 0);
            ui.set_show_error(false);

            // 修复锁文件后再次检查：重读锁成功，自动恢复锁定排除与可更新计数
            for (p, orig) in &lock_files {
                std::fs::write(p, orig).unwrap();
            }
            ui.invoke_mod_check_updates();
            wait_until(
                &ui,
                |u| !u.get_mod_checking() && u.get_mod_update_count() == 1,
                Duration::from_secs(10),
                "FabricBadLock 恢复读锁后重查超时",
            );
            assert_eq!(ui.get_mod_locked_count(), 1);
            assert!(find_row(&ui, "alpha").locked, "重读成功后 alpha 锁定必须恢复");
            assert_eq!(ui.get_mod_update_count(), 1, "恢复后应排除已锁定项，仅计未锁候选");
            assert!(!ui.get_mod_update_summary().contains("读取锁定失败"));
        }

        // 10. 扫描后检查前同路径替换 JAR：检出漂移、终止本次检查（不调 check）、清空旧结果并立即重扫
        {
            ui.set_sel_name(SharedString::from("FabricA"));
            enter(&ui);
            wait_scan_done(&ui, "10 准备 FabricA 扫描超时");
            {
                let _hook = HookGuard::set(move |_, _, _, inputs| sample_rows(&inputs));
                ui.invoke_mod_check_updates();
                wait_until(
                    &ui,
                    |u| !u.get_mod_checking() && u.get_mod_update_count() == 1,
                    Duration::from_secs(10),
                    "10 初始检查超时",
                );
            }
            assert_eq!(ui.get_mod_update_count(), 1);

            // 同路径把 local.jar 替换成全新 Mod，随后直接点「检查更新」
            write_test_jar(&local_path, "replacedmod", "ReplacedMod", "9.9.9");
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&calls);
            let _hook = HookGuard::set(move |_, _, _, inputs| {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                sample_rows(&inputs)
            });

            ui.invoke_mod_check_updates();
            assert_eq!(calls.load(Ordering::SeqCst), 0, "发现文件漂移不得启动本次检查");
            assert!(!ui.get_mod_checking());
            assert_eq!(ui.get_mod_update_count(), 0, "漂移后旧检查结果必须立即作废");
            assert_eq!(ui.get_mod_state().as_str(), "正在读取 mods…");

            wait_scan_done(&ui, "10 漂移触发的重扫超时");
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            let replaced = find_row(&ui, "replacedmod");
            assert_eq!(replaced.name.as_str(), "ReplacedMod");
            assert_eq!(replaced.ver.as_str(), "9.9.9");
            assert_eq!(replaced.update_kind, 0, "重扫后不得复用旧检查结果");
            assert_eq!(ui.get_mod_update_count(), 0);
        }

        reset_mods_state();
        paths::set_game_root("");
        let _ = std::fs::remove_dir_all(&root);
    }
}
