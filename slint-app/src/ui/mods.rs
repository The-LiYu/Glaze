//! Mod 管理页：扫描实例 mods、搜索、禁用/启用、卸载、从文件安装。

use crate::prelude::*;
use crate::mc::mods as jar;
use slint::Model as _;

struct ModsState {
    entries: Vec<jar::ModEntry>,
    /// 选中的条目下标（entries 的下标，不随搜索变化）
    sel: Vec<usize>,
    q: String,
    /// 0 全部 / 1 启用中 / 2 已禁用
    filter: i32,
    gen: u64,
    /// 有没有真正选中版本；没有时列表为空、提示先选版本
    has_ver: bool,
}

static MODS: Mutex<Option<ModsState>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);
static DETAIL_IDX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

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
fn item_of(i: usize, e: &jar::ModEntry, selected: bool) -> ModItem {
    let (has_icon, icon) = image_of(&e.icon);
    ModItem {
        idx: i as i32,
        name: SharedString::from(e.name.as_str()),
        id: SharedString::from(e.id.as_str()),
        ver: SharedString::from(e.version.as_str()),
        desc: SharedString::from(e.desc.as_str()),
        file_name: SharedString::from(e.file.as_str()),
        disabled: e.disabled,
        selected,
        has_icon,
        icon,
    }
}

/// 列表上方的汇总文案
fn state_text(has_ver: bool, total: usize, off: usize) -> String {
    if !has_ver {
        "先在主页选一个版本".to_string()
    } else if total == 0 {
        "这个版本还没装 Mod，可以点「从文件安装」".to_string()
    } else if off > 0 {
        format!("共 {total} 个 Mod · {off} 个已禁用")
    } else {
        format!("共 {total} 个 Mod")
    }
}

/// 把当前状态刷到界面（搜索、勾选、列表、计数）
fn rebuild(u: &AppWindow) {
    let guard = lock();
    let Some(st) = guard.as_ref() else {
        return;
    };
    let q = st.q.to_lowercase();
    let items: Vec<ModItem> = st
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| hit(e, &q, st.filter))
        .map(|(i, e)| item_of(i, e, st.sel.contains(&i)))
        .collect();
    let total = st.entries.len();
    let off = st.entries.iter().filter(|e| e.disabled).count();
    let vis = items.len();
    let sel = st.sel.len();
    let has_ver = st.has_ver;
    drop(guard);

    u.set_mod_items(ModelRc::new(VecModel::from(items)));
    u.set_mod_count(total as i32);
    u.set_mod_off_count(off as i32);
    u.set_mod_vis_count(vis as i32);
    u.set_mod_sel_count(sel as i32);
    u.set_mod_state(SharedString::from(state_text(has_ver, total, off)));
}

/// 只把每行的数据就地刷一遍，不换 ModelRc：列表不会跳回顶部。
/// 可见的行和当前列表对不上（比如开关把某条筛掉了）时返回 false，交给调用方整表重建。
fn sync_rows(u: &AppWindow) -> bool {
    let (items, total, off, has_ver, sel) = {
        let guard = lock();
        let Some(st) = guard.as_ref() else { return false };
        let q = st.q.to_lowercase();
        let items: Vec<ModItem> = st
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| hit(e, &q, st.filter))
            .map(|(i, e)| item_of(i, e, st.sel.contains(&i)))
            .collect();
        (
            items,
            st.entries.len(),
            st.entries.iter().filter(|e| e.disabled).count(),
            st.has_ver,
            st.sel.len(),
        )
    };
    let model = u.get_mod_items();
    if model.row_count() != items.len() {
        return false;
    }
    let same = items
        .iter()
        .enumerate()
        .all(|(row, it)| model.row_data(row).map(|cur| cur.idx == it.idx).unwrap_or(false));
    if !same {
        return false;
    }
    let vis = items.len();
    for (row, it) in items.into_iter().enumerate() {
        model.set_row_data(row, it);
    }
    u.set_mod_count(total as i32);
    u.set_mod_off_count(off as i32);
    u.set_mod_vis_count(vis as i32);
    u.set_mod_sel_count(sel as i32);
    u.set_mod_state(SharedString::from(state_text(has_ver, total, off)));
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
    if name.trim().is_empty() || name == "未选择版本" {
        let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
        *lock() = Some(ModsState {
            entries: Vec::new(),
            sel: Vec::new(),
            q: String::new(),
            filter: 0,
            gen,
            has_ver: false,
        });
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
    let dir = dir_of(name);
    let gen = GEN.fetch_add(1, Ordering::Relaxed) + 1;
    u.set_mod_state(SharedString::from("正在读取 mods…"));
    {
        let mut guard = lock();
        if let Some(st) = guard.as_mut() {
            st.gen = gen;
            st.has_ver = true;
        } else {
            *guard = Some(ModsState {
                entries: Vec::new(),
                sel: Vec::new(),
                q: String::new(),
                filter: 0,
                gen,
                has_ver: true,
            });
        }
    }
    // 列表先清空，避免切版本时短暂显示上一个版本的 Mod
    u.set_mod_items(ModelRc::new(VecModel::from(Vec::<ModItem>::new())));
    u.set_mod_count(0);
    u.set_mod_sel_count(0);
    let weak = u.as_weak();
    std::thread::spawn(move || {
        let entries = jar::scan(&dir);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            {
                let mut guard = lock();
                let Some(st) = guard.as_mut() else { return };
                if st.gen != gen {
                    return;
                }
                st.entries = entries;
                st.sel.clear();
            }
            rebuild(&u);
        });
    });
}

fn rescan(u: &AppWindow) {
    let name = u.get_sel_name().to_string();
    if name.trim().is_empty() || name == "未选择版本" {
        enter(u);
        return;
    }
    scan(u, &name);
}

fn entry_at(idx: i32) -> Option<jar::ModEntry> {
    let guard = lock();
    guard
        .as_ref()
        .and_then(|st| st.entries.get(idx.max(0) as usize))
        .cloned()
}

/// 把一次「启用/禁用」的结果记回状态：文件名跟着变，免得下次还拿旧路径去改名
fn mark_toggled(idx: usize, to: &Path, disabled: bool) {
    let mut guard = lock();
    let Some(st) = guard.as_mut() else { return };
    let Some(ent) = st.entries.get_mut(idx) else { return };
    ent.disabled = disabled;
    ent.path = to.to_path_buf();
    if let Some(name) = to.file_name().and_then(|s| s.to_str()) {
        ent.file = name.to_string();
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
    // 打开 mods 文件夹
    {
        let u = ui.as_weak();
        ui.on_mod_open_dir(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_sel_name().to_string();
            if name.trim().is_empty() || name == "未选择版本" {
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
            if name.trim().is_empty() || name == "未选择版本" {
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
                    let idx = idx.max(0) as usize;
                    if idx < st.entries.len() {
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
