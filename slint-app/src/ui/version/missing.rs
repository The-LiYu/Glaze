//! 整合包缺失文件补全面板（导入结果与版本设置页共用）
//!
//! 所有磁盘检测与网络重试均在后台线程执行，通过 `slint::invoke_from_event_loop` 回传 UI 线程。
//! 后台业务操作（重新检测 / 重试）的所有权按固定目标独立维护，与面板显示代次分离：
//! - 关闭并重开同一目标时恢复进行中的忙碌与专属取消状态，不触发并发操作；
//! - 后台操作完成后释放自身槽位，刷新当前展示的同目标面板；
//! - 旧代次请求晚返回时不得覆写目标计数、面板内容或弹出旧错误/Toast。

use std::sync::Arc;

use crate::mc::modpack::missing::{self, Item, Target};
use crate::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct InstanceKey {
    game_root: PathBuf,
    name: String,
}

impl InstanceKey {
    fn new(game_root: &Path, name: &str) -> Self {
        Self {
            game_root: game_root.to_path_buf(),
            name: name.to_owned(),
        }
    }

    fn of(target: &Target) -> Self {
        Self::new(&target.game_root, &target.name)
    }
}

#[derive(Clone)]
enum OpKind {
    Recheck,
    Retry { cancel: Arc<AtomicBool> },
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BusyReason {
    Missing,
    Delete,
}

#[derive(Clone)]
struct ActiveOp {
    op_gen: u64,
    kind: OpKind,
}

#[derive(Clone)]
struct TargetRecord {
    /// 按 `(game_root, name)` 定位同一实例，不以 `isolated` 区分，避免切换隔离绕过同实例互斥
    key: InstanceKey,
    /// 针对该实例的最新有效代次（旧代次回调不得覆写计数或面板）
    latest_gen: u64,
    /// 该实例当前进行中的业务操作（Recheck / Retry），同实例不并发
    active_op: Option<ActiveOp>,
}

#[derive(Clone, Debug)]
struct PanelView {
    view_gen: u64,
    target: Target,
    items: Vec<Item>,
    loading: bool,
    load_error: Option<String>,
}

thread_local! {
    static PANEL: RefCell<Option<PanelView>> = const { RefCell::new(None) };
    static TARGETS: RefCell<Vec<TargetRecord>> = const { RefCell::new(Vec::new()) };
    static APP_STATE: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
static LAST_OPENED_URL: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

fn current_panel() -> Option<PanelView> {
    PANEL.with_borrow(Clone::clone)
}

pub(crate) fn operation_active() -> bool {
    TARGETS.with_borrow(|list| list.iter().any(|r| r.active_op.is_some()))
}

fn active_op_for(key: &InstanceKey) -> Option<ActiveOp> {
    TARGETS.with_borrow(|list| {
        list.iter()
            .find(|r| r.key == *key)
            .and_then(|r| r.active_op.clone())
    })
}

/// 判断指定游戏根目录下的实例是否存在在途的缺失文件重检/重试或删除操作（与版本隔离设置无关）。
/// 仅按 `(game_root, name)` 匹配，同名但不同游戏根目录的实例互不阻塞。
#[allow(dead_code)]
pub(crate) fn instance_busy(game_root: &Path, name: &str) -> bool {
    busy_reason(game_root, name).is_some()
}

pub(crate) fn busy_reason(game_root: &Path, name: &str) -> Option<BusyReason> {
    active_op_for(&InstanceKey::new(game_root, name)).map(|op| match op.kind {
        OpKind::Recheck | OpKind::Retry { .. } => BusyReason::Missing,
        OpKind::Delete => BusyReason::Delete,
    })
}

/// 判断目标实例或其共享 mods 目录是否存在冲突中的缺件/删除操作。
pub(crate) fn busy_reason_sharing_mods(
    game_root: &Path,
    name: &str,
    mods_dir: &Path,
) -> Option<BusyReason> {
    if let Some(reason) = busy_reason(game_root, name) {
        return Some(reason);
    }
    let shared_mods = game_root.join("mods");
    let same_shared = {
        #[cfg(windows)]
        {
            mods_dir
                .to_string_lossy()
                .eq_ignore_ascii_case(&shared_mods.to_string_lossy())
        }
        #[cfg(not(windows))]
        {
            mods_dir == shared_mods
        }
    };
    if !same_shared {
        return None;
    }
    TARGETS.with_borrow(|list| {
        list.iter().find_map(|rec| {
            if rec.key.game_root != game_root {
                return None;
            }
            let op = rec.active_op.as_ref()?;
            match op.kind {
                OpKind::Recheck | OpKind::Retry { .. } => Some(BusyReason::Missing),
                OpKind::Delete => None,
            }
        })
    })
}

/// 在 UI 线程登记 `OpKind::Delete` 占用（复用 `InstanceKey`、`ActiveOp` 与统一代次，不占全局安装槽）。
pub(crate) fn try_begin_delete(game_root: &Path, name: &str) -> Result<u64, BusyReason> {
    let key = InstanceKey::new(game_root, name);
    if let Some(op) = active_op_for(&key) {
        return Err(match op.kind {
            OpKind::Recheck | OpKind::Retry { .. } => BusyReason::Missing,
            OpKind::Delete => BusyReason::Delete,
        });
    }
    let op_gen = next_generation();
    set_active_op(
        &key,
        ActiveOp {
            op_gen,
            kind: OpKind::Delete,
        },
    );
    Ok(op_gen)
}

/// 按原代次释放 `OpKind::Delete` 占用，并在缺件面板跟踪同一实例时同步忙碌状态。
pub(crate) fn end_delete(u: Option<&AppWindow>, game_root: &Path, name: &str, op_gen: u64) {
    let key = InstanceKey::new(game_root, name);
    clear_active_op(&key, op_gen);
    if let Some(u) = u {
        if panel_tracks_instance(&key) {
            sync_panel_ui(u);
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_test_state() {
    TARGETS.with_borrow_mut(Vec::clear);
    PANEL.take();
}

#[cfg(test)]
pub(crate) fn try_begin_recheck_for_test(game_root: &Path, name: &str) -> u64 {
    let key = InstanceKey::new(game_root, name);
    let op_gen = next_generation();
    set_active_op(
        &key,
        ActiveOp {
            op_gen,
            kind: OpKind::Recheck,
        },
    );
    op_gen
}

#[cfg(test)]
pub(crate) fn end_test_op(game_root: &Path, name: &str, op_gen: u64) {
    clear_active_op(&InstanceKey::new(game_root, name), op_gen);
}

fn active_retry_cancel(key: &InstanceKey) -> Option<Arc<AtomicBool>> {
    match active_op_for(key)?.kind {
        OpKind::Retry { cancel } => Some(cancel),
        OpKind::Recheck | OpKind::Delete => None,
    }
}

fn can_cancel_own_retry(key: &InstanceKey) -> bool {
    let Some(cancel) = active_retry_cancel(key) else {
        return false;
    };
    install_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, &cancel) && !p.cancelled())
}

fn bump_target_gen(key: &InstanceKey, generation: u64) {
    TARGETS.with_borrow_mut(|list| {
        if let Some(rec) = list.iter_mut().find(|r| r.key == *key) {
            if generation > rec.latest_gen {
                rec.latest_gen = generation;
            }
        } else {
            list.push(TargetRecord {
                key: key.clone(),
                latest_gen: generation,
                active_op: None,
            });
        }
    });
}

fn set_active_op(key: &InstanceKey, op: ActiveOp) {
    TARGETS.with_borrow_mut(|list| {
        if let Some(rec) = list.iter_mut().find(|r| r.key == *key) {
            if op.op_gen > rec.latest_gen {
                rec.latest_gen = op.op_gen;
            }
            rec.active_op = Some(op);
        } else {
            let latest_gen = op.op_gen;
            list.push(TargetRecord {
                key: key.clone(),
                latest_gen,
                active_op: Some(op),
            });
        }
    });
}

fn clear_active_op(key: &InstanceKey, op_gen: u64) {
    TARGETS.with_borrow_mut(|list| {
        if let Some(rec) = list.iter_mut().find(|r| r.key == *key) {
            if rec.active_op.as_ref().is_some_and(|op| op.op_gen == op_gen) {
                rec.active_op = None;
            }
        }
    });
}

fn is_latest_target_gen(key: &InstanceKey, generation: u64) -> bool {
    TARGETS.with_borrow(|list| {
        list.iter()
            .find(|r| r.key == *key)
            .is_none_or(|r| generation >= r.latest_gen)
    })
}

/// 面板状态记录仍指向该实例（含关闭后暂存状态，用于同步刷新数据与忙碌态）
fn panel_tracks_instance(key: &InstanceKey) -> bool {
    PANEL.with_borrow(|panel| {
        panel
            .as_ref()
            .is_some_and(|p| InstanceKey::of(&p.target) == *key)
    })
}

/// 面板当前实际处于可见打开状态且指向该实例（仅此时允许弹出结果 Toast 或错误弹窗）
fn is_showing_target(u: &AppWindow, key: &InstanceKey) -> bool {
    u.get_show_pack_missing() && panel_tracks_instance(key)
}

fn selected_version_name() -> Option<String> {
    APP_STATE.with_borrow(|weak| {
        let rc = weak.as_ref()?.upgrade()?;
        let s = rc.borrow();
        s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
    })
}

fn target_matches_selected(target: &Target) -> bool {
    let Some(sel_name) = selected_version_name() else {
        return false;
    };
    let isolated = settings::Settings::load().version_isolation;
    target.name == sel_name && target.game_root == paths::game_dir() && target.isolated == isolated
}

fn sync_panel_ui(u: &AppWindow) {
    let Some(view) = current_panel() else {
        u.set_pack_missing_busy(false);
        u.set_pack_missing_can_cancel(false);
        u.set_pack_missing_retryable(0);
        u.set_pack_missing_error(SharedString::default());
        return;
    };
    let key = InstanceKey::of(&view.target);
    let busy = view.loading || active_op_for(&key).is_some();
    let can_cancel = can_cancel_own_retry(&key);
    let retryable = if view.load_error.is_some() {
        0
    } else {
        view.items.iter().filter(|it| it.retryable).count() as i32
    };
    let ui_items = if view.load_error.is_some() {
        Vec::new()
    } else {
        to_ui_items(&view.items)
    };
    u.set_pack_missing_name(SharedString::from(view.target.name.as_str()));
    u.set_pack_missing_busy(busy);
    u.set_pack_missing_can_cancel(can_cancel);
    u.set_pack_missing_retryable(retryable);
    u.set_pack_missing_error(SharedString::from(
        view.load_error.as_deref().unwrap_or(""),
    ));
    u.set_pack_missing_items(ModelRc::new(VecModel::from(ui_items)));
}

fn release_own_install_slot(u: &AppWindow, expected_cancel: &Arc<AtomicBool>) {
    let owns = install_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(&p.cancel, expected_cancel));
    if owns {
        DownloadSlot::Install.finish(u);
    }
}

/// 版本页选区刷新时同步当前选中实例的缺失文件计数（只读）
pub(crate) fn refresh_selected_count(ui: &AppWindow, version_name: &str, isolated: bool) {
    let target = Target {
        game_root: paths::game_dir(),
        name: version_name.to_owned(),
        isolated,
    };
    // 仅在没有进行中的业务操作时推进该实例代次，避免早先的只读加载晚返回覆盖新计数，
    // 同时不影响正在运行的重检/重试完成后刷新计数。
    let key = InstanceKey::of(&target);
    if active_op_for(&key).is_none() {
        bump_target_gen(&key, next_generation());
    }
    let count = match missing::load(&target) {
        Ok(items) => items.len() as i32,
        Err(e) => {
            log_warn!("读取整合包缺失清单失败（{}）：{e}", version_name);
            0
        }
    };
    ui.set_pack_missing_count(count);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrustedSource {
    Modrinth,
    CurseForge,
}

fn parse_trusted_source(raw: &str) -> Option<TrustedSource> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "modrinth" | "mrpack" => Some(TrustedSource::Modrinth),
        "curseforge" | "cf" => Some(TrustedSource::CurseForge),
        _ => None,
    }
}

fn is_valid_cf_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 20
        && id.bytes().all(|b| b.is_ascii_digit())
        && id.parse::<u64>().is_ok_and(|n| n > 0)
}

fn is_valid_mr_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_cf_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 128
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_cf_class(class: &str) -> bool {
    matches!(
        class,
        "mc-mods" | "modpacks" | "texture-packs" | "shaders" | "data-packs" | "customization"
    )
}

/// 严格字符集校验：拒绝所有空白、控制字符及 Windows cmd.exe 元字符（& | < > ^ % ! " ' ; 等）
fn is_cmd_safe_url(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= 512
        && url.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b':' | b'/' | b'.' | b'-' | b'_' | b'~')
        })
}

/// 严格校验后端提供的官方页面链接及来源/项目/文件 ID。
/// 绝不放行未受信清单 URL、非 HTTPS 地址、命令注入字符或与来源/ID 不一致的链接。
pub(crate) fn validate_official_url(item: &Item) -> Option<String> {
    let source = parse_trusted_source(&item.source)?;
    let raw = item.official_url.as_deref()?.trim();
    let raw = raw.strip_suffix('/').unwrap_or(raw);
    if !is_cmd_safe_url(raw) {
        return None;
    }

    let pid = item
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fid = item
        .file_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match source {
        TrustedSource::CurseForge => {
            if let Some(p) = pid {
                if !is_valid_cf_id(p) {
                    return None;
                }
            }
            if let Some(f) = fid {
                if !is_valid_cf_id(f) {
                    return None;
                }
            }
        }
        TrustedSource::Modrinth => {
            if let Some(p) = pid {
                if !is_valid_mr_id(p) {
                    return None;
                }
            }
            if let Some(f) = fid {
                if !is_valid_mr_id(f) {
                    return None;
                }
            }
        }
    }

    let parsed = reqwest::Url::parse(raw).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }

    let host = parsed.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = parsed.path_segments()?.collect();
    if segments.is_empty()
        || segments
            .iter()
            .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return None;
    }

    let path_ok = match source {
        TrustedSource::Modrinth => {
            if host != "modrinth.com" && host != "www.modrinth.com" {
                return None;
            }
            let valid_kind = matches!(
                segments[0],
                "project" | "mod" | "modpack" | "resourcepack" | "shader" | "datapack" | "plugin"
            );
            if !valid_kind {
                return None;
            }
            match segments.as_slice() {
                [kind, proj] => {
                    is_valid_mr_id(proj)
                        && (*kind != "project" || pid.is_none_or(|p| p == *proj))
                }
                [kind, proj, "versions"] => {
                    is_valid_mr_id(proj)
                        && (*kind != "project" || pid.is_none_or(|p| p == *proj))
                }
                [kind, proj, "version" | "versions", ver] => {
                    is_valid_mr_id(proj)
                        && is_valid_mr_id(ver)
                        && (*kind != "project" || pid.is_none_or(|p| p == *proj))
                        && fid.is_none_or(|f| f == *ver)
                }
                _ => false,
            }
        }
        TrustedSource::CurseForge => {
            if host != "www.curseforge.com" && host != "curseforge.com" {
                return None;
            }
            match segments.as_slice() {
                ["projects", proj] | ["projects", proj, "files"] => {
                    is_valid_cf_id(proj) && pid.is_none_or(|p| p == *proj)
                }
                ["projects", proj, "files", file] => {
                    is_valid_cf_id(proj)
                        && is_valid_cf_id(file)
                        && pid.is_none_or(|p| p == *proj)
                        && fid.is_none_or(|f| f == *file)
                }
                ["minecraft", class, slug] | ["minecraft", class, slug, "files"] => {
                    is_valid_cf_class(class)
                        && is_valid_cf_slug(slug)
                        && (!slug.bytes().all(|b| b.is_ascii_digit())
                            || pid.is_none_or(|p| p == *slug))
                }
                ["minecraft", class, slug, "files", file] => {
                    is_valid_cf_class(class)
                        && is_valid_cf_slug(slug)
                        && (!slug.bytes().all(|b| b.is_ascii_digit())
                            || pid.is_none_or(|p| p == *slug))
                        && is_valid_cf_id(file)
                        && fid.is_none_or(|f| f == *file)
                }
                _ => false,
            }
        }
    };

    if !path_ok {
        return None;
    }

    let normalized = parsed.as_str();
    if !is_cmd_safe_url(normalized) {
        return None;
    }
    Some(normalized.to_owned())
}

fn source_label(raw: &str) -> String {
    match parse_trusted_source(raw) {
        Some(TrustedSource::Modrinth) => "Modrinth".into(),
        Some(TrustedSource::CurseForge) => "CurseForge".into(),
        None => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "未知来源".into()
            } else {
                trimmed.to_owned()
            }
        }
    }
}

fn format_ids(item: &Item) -> String {
    let pid = item
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let fid = item
        .file_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (pid, fid) {
        (Some(p), Some(f)) => format!("项目 {p} · 文件 {f}"),
        (Some(p), None) => format!("项目 {p}"),
        (None, Some(f)) => format!("文件 {f}"),
        (None, None) => "—".into(),
    }
}

fn to_ui_item(item: &Item) -> PackMissingItem {
    let path = item
        .relative_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("（未提供目标路径）");
    let reason = item.reason.trim();
    let reason = if reason.is_empty() {
        "文件缺失"
    } else {
        reason
    };
    PackMissingItem {
        key: SharedString::from(item.key.as_str()),
        source: SharedString::from(source_label(&item.source)),
        ids: SharedString::from(format_ids(item)),
        path: SharedString::from(path),
        reason: SharedString::from(reason),
        retryable: item.retryable,
        has_link: validate_official_url(item).is_some(),
    }
}

fn to_ui_items(items: &[Item]) -> Vec<PackMissingItem> {
    items.iter().map(to_ui_item).collect()
}

fn open_official_url(u: &AppWindow, url: &str) {
    #[cfg(test)]
    {
        if let Ok(mut g) = LAST_OPENED_URL.get_or_init(|| Mutex::new(None)).lock() {
            *g = Some(url.to_owned());
        }
    }
    if std::env::var_os("GLAZE_NO_OPEN").is_some() {
        push_log(u, &format!("[Glaze] (测试) 官网链接：{url}"));
        u.set_toast_text(SharedString::from(format!("(测试) 官网链接：{url}")));
        u.set_show_toast(true);
        return;
    }
    open_url(url);
    u.set_toast_text(SharedString::from("已在浏览器打开官方页面"));
    u.set_show_toast(true);
}

enum GuardKind {
    Load { view_gen: u64 },
    Recheck { op_gen: u64 },
    Retry { op_gen: u64, cancel: Arc<AtomicBool> },
}

/// 保证后台线程任何异常退出（含 panic unwind）都能清理自身业务所有权并释放自身安装槽位
struct WorkerGuard {
    weak: slint::Weak<AppWindow>,
    target: Target,
    kind: GuardKind,
    disarmed: bool,
}

impl WorkerGuard {
    fn new(weak: slint::Weak<AppWindow>, target: Target, kind: GuardKind) -> Self {
        Self {
            weak,
            target,
            kind,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let weak = self.weak.clone();
        let target = self.target.clone();
        let kind = match &self.kind {
            GuardKind::Load { view_gen } => GuardKind::Load {
                view_gen: *view_gen,
            },
            GuardKind::Recheck { op_gen } => GuardKind::Recheck { op_gen: *op_gen },
            GuardKind::Retry { op_gen, cancel } => GuardKind::Retry {
                op_gen: *op_gen,
                cancel: Arc::clone(cancel),
            },
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            let key = InstanceKey::of(&target);
            match kind {
                GuardKind::Load { view_gen } => {
                    PANEL.with_borrow_mut(|panel| {
                        if let Some(p) = panel.as_mut() {
                            if p.view_gen == view_gen && InstanceKey::of(&p.target) == key {
                                p.loading = false;
                            }
                        }
                    });
                }
                GuardKind::Recheck { op_gen } => {
                    clear_active_op(&key, op_gen);
                }
                GuardKind::Retry { op_gen, cancel } => {
                    release_own_install_slot(&u, &cancel);
                    clear_active_op(&key, op_gen);
                }
            }
            if panel_tracks_instance(&key) {
                sync_panel_ui(&u);
            }
        });
    }
}

fn finish_load(u: &AppWindow, load_gen: u64, target: &Target, res: Result<Vec<Item>, String>) {
    // 只有当前面板仍是此次打开的视图才允许落盘到 UI；
    // 旧打开请求的晚返回既不能改计数，也不能改面板或弹旧错误。
    let key = InstanceKey::of(target);
    let is_current_view = PANEL.with_borrow(|panel| {
        panel
            .as_ref()
            .is_some_and(|p| p.view_gen == load_gen && p.target == *target)
    });
    if !is_current_view {
        return;
    }

    match res {
        Ok(items) => {
            if is_latest_target_gen(&key, load_gen) && target_matches_selected(target) {
                u.set_pack_missing_count(items.len() as i32);
            }
            PANEL.with_borrow_mut(|panel| {
                if let Some(p) = panel.as_mut() {
                    if p.view_gen == load_gen && p.target == *target {
                        p.items = items;
                        p.loading = false;
                        p.load_error = None;
                    }
                }
            });
            sync_panel_ui(u);
        }
        Err(e) => {
            log_warn!("读取整合包缺失清单失败（{}）：{e}", target.name);
            PANEL.with_borrow_mut(|panel| {
                if let Some(p) = panel.as_mut() {
                    if p.view_gen == load_gen && p.target == *target {
                        p.items.clear();
                        p.loading = false;
                        p.load_error = Some(e.clone());
                    }
                }
            });
            sync_panel_ui(u);
            // 仅在面板仍处于可见打开状态时弹错误弹窗，关闭后不得弹出旧错误
            if is_showing_target(u, &key) {
                show_error_brief(u, format!("读取缺失文件列表失败：{e}"));
            }
        }
    }
}

/// 打开共用缺失文件补全面板（按固定目标加载只读清单；若同实例正在执行业务操作则恢复忙碌态）
pub(crate) fn open_target(u: &AppWindow, target: Target) {
    let view_gen = next_generation();
    let key = InstanceKey::of(&target);

    // 若同实例（同 game_root + name，不论 isolated 是否变化）已有进行中的重检/重试操作，
    // 不重置业务忙碌、不启动并发读取，直接恢复展示。
    if active_op_for(&key).is_some() {
        let prev_items = PANEL.with_borrow(|panel| {
            panel
                .as_ref()
                .filter(|p| InstanceKey::of(&p.target) == key)
                .map(|p| p.items.clone())
                .unwrap_or_default()
        });
        PANEL.set(Some(PanelView {
            view_gen,
            target,
            items: prev_items,
            loading: false,
            load_error: None,
        }));
        sync_panel_ui(u);
        u.set_show_pack_missing(true);
        return;
    }

    bump_target_gen(&key, view_gen);
    PANEL.set(Some(PanelView {
        view_gen,
        target: target.clone(),
        items: Vec::new(),
        loading: true,
        load_error: None,
    }));
    sync_panel_ui(u);
    u.set_show_pack_missing(true);

    let weak = u.as_weak();
    let target_bg = target.clone();
    let spawned = std::thread::Builder::new().spawn(move || {
        let mut guard = WorkerGuard::new(
            weak.clone(),
            target_bg.clone(),
            GuardKind::Load { view_gen },
        );
        let res = missing::load(&target_bg);
        let _ = slint::invoke_from_event_loop(move || {
            guard.disarm();
            let Some(u) = weak.upgrade() else { return };
            finish_load(&u, view_gen, &target_bg, res);
        });
    });

    if let Err(e) = spawned {
        finish_load(u, view_gen, &target, Err(format!("启动读取任务失败：{e}")));
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    APP_STATE.set(Some(Rc::downgrade(&state)));

    // 版本页打开缺失文件面板：严格按 AppState.sel -> versions[i].name
    {
        let u = ui.as_weak();
        let st = state;
        ui.on_open_pack_missing(move || {
            let Some(u) = u.upgrade() else { return };
            let cur = {
                let s = st.borrow();
                s.sel.and_then(|i| s.versions.get(i).map(|v| v.name.clone()))
            };
            let Some(name) = cur else {
                u.set_toast_text(SharedString::from("先在左边选一个版本"));
                u.set_show_toast(true);
                return;
            };
            let target = Target {
                game_root: paths::game_dir(),
                name,
                isolated: settings::Settings::load().version_isolation,
            };
            open_target(&u, target);
        });
    }

    // 重新检测本地文件并持久化更新清单
    {
        let u = ui.as_weak();
        ui.on_recheck_pack_missing(move || {
            let Some(u) = u.upgrade() else { return };
            let Some(panel) = current_panel() else { return };
            let target = panel.target;
            let key = InstanceKey::of(&target);
            if let Some(msg) =
                super::cloning::busy_conflict_for_instance(&u, &target.game_root, &target.name)
                    .or_else(|| crate::ui::resource::busy_message(&u))
                    .or_else(|| super::saves::busy_message_if_busy(&u))
                    .or_else(|| super::upgrade::busy_message_if_busy(&u))
                    .or_else(|| super::health::busy_message_if_busy(&u))
                    .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(msg) =
                crate::ui::mods::busy_conflict_for_mods(&target.game_root, &target.name, target.isolated)
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(op) = active_op_for(&key) {
                let msg = match op.kind {
                    OpKind::Delete => "该版本正在删除，无法重新检测缺失文件",
                    OpKind::Recheck | OpKind::Retry { .. } => "正在处理缺失文件，请稍候",
                };
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if panel.loading {
                u.set_toast_text(SharedString::from("正在处理缺失文件，请稍候"));
                u.set_show_toast(true);
                return;
            }

            let op_gen = next_generation();
            let had_load_error = panel.load_error.is_some();
            set_active_op(
                &key,
                ActiveOp {
                    op_gen,
                    kind: OpKind::Recheck,
                },
            );
            PANEL.with_borrow_mut(|p| {
                if let Some(view) = p.as_mut() {
                    if InstanceKey::of(&view.target) == key {
                        view.load_error = None;
                    }
                }
            });
            sync_panel_ui(&u);

            let weak = u.as_weak();
            let target_bg = target.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = WorkerGuard::new(
                    weak.clone(),
                    target_bg.clone(),
                    GuardKind::Recheck { op_gen },
                );
                let res = missing::recheck(&target_bg);
                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    let Some(u) = weak.upgrade() else { return };
                    let key_bg = InstanceKey::of(&target_bg);
                    clear_active_op(&key_bg, op_gen);

                    let latest_for_target = is_latest_target_gen(&key_bg, op_gen);
                    let tracks_same = panel_tracks_instance(&key_bg);
                    let visible_same = is_showing_target(&u, &key_bg);

                    if latest_for_target {
                        if let Ok(items) = &res {
                            if target_matches_selected(&target_bg) {
                                u.set_pack_missing_count(items.len() as i32);
                            }
                        }
                    }

                    if !tracks_same || !latest_for_target {
                        if let Err(e) = &res {
                            log_warn!("后台重新检测缺失文件失败（{}）：{e}", target_bg.name);
                        }
                        if tracks_same {
                            sync_panel_ui(&u);
                        }
                        return;
                    }

                    match res {
                        Ok(items) => {
                            let remain = items.len();
                            PANEL.with_borrow_mut(|p| {
                                if let Some(view) = p.as_mut() {
                                    if InstanceKey::of(&view.target) == key_bg {
                                        view.items = items;
                                        view.loading = false;
                                        view.load_error = None;
                                    }
                                }
                            });
                            sync_panel_ui(&u);
                            if visible_same {
                                let msg = if remain == 0 {
                                    format!("{} 的缺失文件已全部补齐", target_bg.name)
                                } else {
                                    format!("重新检测完成，剩余 {remain} 个缺失文件")
                                };
                                u.set_toast_text(SharedString::from(msg));
                                u.set_show_toast(true);
                            }
                        }
                        Err(e) => {
                            log_warn!("重新检测缺失文件失败（{}）：{e}", target_bg.name);
                            if had_load_error {
                                PANEL.with_borrow_mut(|p| {
                                    if let Some(view) = p.as_mut() {
                                        if InstanceKey::of(&view.target) == key_bg
                                            && view.items.is_empty()
                                        {
                                            view.load_error = Some(e.clone());
                                        }
                                    }
                                });
                            }
                            sync_panel_ui(&u);
                            if visible_same {
                                show_error_brief(&u, format!("重新检测失败：{e}"));
                            }
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                clear_active_op(&key, op_gen);
                if had_load_error {
                    PANEL.with_borrow_mut(|p| {
                        if let Some(view) = p.as_mut() {
                            if InstanceKey::of(&view.target) == key && view.items.is_empty() {
                                view.load_error = Some(format!("启动检测任务失败：{e}"));
                            }
                        }
                    });
                }
                if panel_tracks_instance(&key) {
                    sync_panel_ui(&u);
                }
                if is_showing_target(&u, &key) {
                    show_error_brief(&u, format!("启动检测任务失败：{e}"));
                }
            }
        });
    }

    // 仅重试允许自动下载的缺件，复用 DownloadSlot::Install 管理忙碌与取消
    {
        let u = ui.as_weak();
        ui.on_retry_pack_missing(move || {
            let Some(u) = u.upgrade() else { return };
            let Some(panel) = current_panel() else { return };
            let target = panel.target;
            let key = InstanceKey::of(&target);
            if let Some(msg) =
                super::cloning::busy_conflict_for_instance(&u, &target.game_root, &target.name)
                    .or_else(|| crate::ui::resource::busy_message(&u))
                    .or_else(|| super::saves::busy_message_if_busy(&u))
                    .or_else(|| super::upgrade::busy_message_if_busy(&u))
                    .or_else(|| super::health::busy_message_if_busy(&u))
                    .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(&u))
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(msg) =
                crate::ui::mods::busy_conflict_for_mods(&target.game_root, &target.name, target.isolated)
            {
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if let Some(op) = active_op_for(&key) {
                let msg = match op.kind {
                    OpKind::Delete => "该版本正在删除，无法重试缺失文件",
                    OpKind::Recheck | OpKind::Retry { .. } => "正在处理缺失文件，请稍候",
                };
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
                return;
            }
            if panel.loading {
                u.set_toast_text(SharedString::from("正在处理缺失文件，请稍候"));
                u.set_show_toast(true);
                return;
            }
            if panel.load_error.is_some() {
                u.set_toast_text(SharedString::from("请先点击「重新检测」重新加载缺失清单"));
                u.set_show_toast(true);
                return;
            }
            let before_count = panel.items.len();
            if !panel.items.iter().any(|it| it.retryable) {
                u.set_toast_text(SharedString::from(if before_count == 0 {
                    "当前没有缺失文件"
                } else {
                    "没有可自动重试的缺失文件，请通过官网手动下载"
                }));
                u.set_show_toast(true);
                return;
            }
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在执行其他安装任务，先等它完成"));
                u.set_show_toast(true);
                return;
            }

            let op_gen = next_generation();
            let (prog, emitter) = DownloadSlot::Install.start(
                &u,
                &target.name,
                "缺失文件补全",
                "正在检测并重试缺失文件",
            );
            let op_cancel = Arc::clone(&prog.cancel);
            set_active_op(
                &key,
                ActiveOp {
                    op_gen,
                    kind: OpKind::Retry {
                        cancel: Arc::clone(&op_cancel),
                    },
                },
            );
            sync_panel_ui(&u);
            push_log(&u, &format!("[Glaze] 开始补全 {} 的整合包缺失文件", target.name));

            let weak = u.as_weak();
            let target_bg = target.clone();
            let cancel_bg = Arc::clone(&op_cancel);
            let spawned = std::thread::Builder::new().spawn(move || {
                let mut guard = WorkerGuard::new(
                    weak.clone(),
                    target_bg.clone(),
                    GuardKind::Retry {
                        op_gen,
                        cancel: Arc::clone(&cancel_bg),
                    },
                );
                let cfg = settings::Settings::load();
                let res = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("无法创建运行时：{e}"))
                    .and_then(|rt| {
                        rt.block_on(missing::retry(&target_bg, &emitter, &cfg, &prog))
                    });
                let cancelled =
                    prog.cancelled() || res.as_ref().is_err_and(|e| e.contains("取消"));
                let fallback = if res.is_err() {
                    missing::load(&target_bg).ok()
                } else {
                    None
                };

                let _ = slint::invoke_from_event_loop(move || {
                    guard.disarm();
                    let Some(u) = weak.upgrade() else { return };
                    let key_bg = InstanceKey::of(&target_bg);
                    // 所有退出路径均释放自身占用的安装任务槽位并解除业务忙碌
                    release_own_install_slot(&u, &cancel_bg);
                    clear_active_op(&key_bg, op_gen);

                    let latest_for_target = is_latest_target_gen(&key_bg, op_gen);
                    let tracks_same = panel_tracks_instance(&key_bg);
                    let visible_same = is_showing_target(&u, &key_bg);

                    let latest = res.as_ref().ok().or(fallback.as_ref());
                    if latest_for_target {
                        if let Some(items) = latest {
                            if target_matches_selected(&target_bg) {
                                u.set_pack_missing_count(items.len() as i32);
                            }
                        }
                    }

                    if tracks_same && latest_for_target {
                        if let Some(items) = latest {
                            PANEL.with_borrow_mut(|p| {
                                if let Some(view) = p.as_mut() {
                                    if InstanceKey::of(&view.target) == key_bg {
                                        view.items = items.clone();
                                        view.loading = false;
                                        view.load_error = None;
                                    }
                                }
                            });
                        }
                        sync_panel_ui(&u);
                    } else if tracks_same {
                        sync_panel_ui(&u);
                    }

                    // 始终记日志；仅在面板仍实际打开且展示该实例最新态时弹 Toast / 错误弹窗
                    match res {
                        Ok(remaining) => {
                            let fixed = before_count.saturating_sub(remaining.len());
                            if remaining.is_empty() {
                                push_log(
                                    &u,
                                    &format!("[Glaze] {} 的缺失文件已全部补齐", target_bg.name),
                                );
                                if visible_same && latest_for_target {
                                    u.set_toast_text(SharedString::from(format!(
                                        "{} 的缺失文件已全部补齐",
                                        target_bg.name
                                    )));
                                    u.set_show_toast(true);
                                }
                            } else if fixed > 0 {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] {} 已补齐 {} 个缺失文件，剩余 {} 个",
                                        target_bg.name,
                                        fixed,
                                        remaining.len()
                                    ),
                                );
                                if visible_same && latest_for_target {
                                    u.set_toast_text(SharedString::from(format!(
                                        "已补齐 {fixed} 个，剩余 {} 个缺失文件",
                                        remaining.len()
                                    )));
                                    u.set_show_toast(true);
                                }
                            } else {
                                push_log(
                                    &u,
                                    &format!(
                                        "[Glaze] {} 重试完成，仍有 {} 个缺失文件",
                                        target_bg.name,
                                        remaining.len()
                                    ),
                                );
                                if visible_same && latest_for_target {
                                    u.set_toast_text(SharedString::from(format!(
                                        "重试完成，仍有 {} 个缺失文件",
                                        remaining.len()
                                    )));
                                    u.set_show_toast(true);
                                }
                            }
                        }
                        Err(_) if cancelled => {
                            push_log(
                                &u,
                                &format!("[Glaze] 已取消补全 {} 的缺失文件", target_bg.name),
                            );
                            if visible_same && latest_for_target {
                                u.set_toast_text(SharedString::from("已取消补全缺失文件"));
                                u.set_show_toast(true);
                            }
                        }
                        Err(e) => {
                            push_log(
                                &u,
                                &format!(
                                    "[Glaze] 补全 {} 缺失文件失败：{e}",
                                    target_bg.name
                                ),
                            );
                            if visible_same && latest_for_target {
                                show_error_brief(&u, format!("补全缺失文件失败：{e}"));
                            }
                        }
                    }
                });
            });

            if let Err(e) = spawned {
                release_own_install_slot(&u, &op_cancel);
                clear_active_op(&key, op_gen);
                if panel_tracks_instance(&key) {
                    sync_panel_ui(&u);
                }
                if is_showing_target(&u, &key) {
                    show_error_brief(&u, format!("启动补全任务失败：{e}"));
                }
            }
        });
    }

    // 专属重试取消：严格核对当前面板实例的重试 cancel 句柄与 install_slot 的 Arc::ptr_eq，绝不取消其他安装
    {
        let u = ui.as_weak();
        ui.on_cancel_pack_missing_retry(move || {
            let Some(u) = u.upgrade() else { return };
            let Some(panel) = current_panel() else {
                u.set_pack_missing_can_cancel(false);
                return;
            };
            let key = InstanceKey::of(&panel.target);
            let Some(op_cancel) = active_retry_cancel(&key) else {
                u.set_pack_missing_can_cancel(false);
                return;
            };
            let matched = {
                let slot = install_slot().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(prog) = slot.as_ref() {
                    if Arc::ptr_eq(&prog.cancel, &op_cancel) {
                        prog.cancel.store(true, Ordering::Relaxed);
                        prog.set_label("正在取消…");
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if !matched {
                u.set_pack_missing_can_cancel(false);
                return;
            }
            let mut task = u.get_install_task();
            task.cancelling = true;
            task.stage = "正在取消…".into();
            task.speed = SharedString::default();
            u.set_install_task(task);
            u.set_pack_missing_can_cancel(false);
            push_log(
                &u,
                &format!("[Glaze] 已请求取消补全 {} 的缺失文件", panel.target.name),
            );
            u.set_toast_text(SharedString::from("正在取消补全缺失文件…"));
            u.set_show_toast(true);
        });
    }

    // 逐项官网：仅接收稳定 key，从当前快照读取后端可信 official_url 并二次严格校验
    {
        let u = ui.as_weak();
        ui.on_open_pack_missing_link(move |key| {
            let Some(u) = u.upgrade() else { return };
            let Some(item) = current_panel()
                .and_then(|p| p.items.into_iter().find(|it| it.key == key.as_str()))
            else {
                u.set_toast_text(SharedString::from("未找到对应的缺失文件条目"));
                u.set_show_toast(true);
                return;
            };
            let Some(safe_url) = validate_official_url(&item) else {
                u.set_toast_text(SharedString::from("该条目没有受信任的官方页面链接"));
                u.set_show_toast(true);
                return;
            };
            open_official_url(&u, &safe_url);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};
    use slint::Model;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicU8;
    use std::time::Instant;

    fn sample_item(
        source: &str,
        project_id: Option<&str>,
        file_id: Option<&str>,
        official_url: Option<&str>,
    ) -> Item {
        Item {
            key: "k1".into(),
            source: source.into(),
            project_id: project_id.map(str::to_owned),
            file_id: file_id.map(str::to_owned),
            relative_path: Some("mods/example.jar".into()),
            reason: "作者未授权分发".into(),
            retryable: false,
            official_url: official_url.map(str::to_owned),
        }
    }

    #[test]
    fn validate_official_url_accepts_trusted_modrinth_and_curseforge_urls() {
        let mr_proj = sample_item(
            "modrinth",
            Some("AANobbMI"),
            Some("v1234567"),
            Some("https://modrinth.com/project/AANobbMI/version/v1234567"),
        );
        assert_eq!(
            validate_official_url(&mr_proj).as_deref(),
            Some("https://modrinth.com/project/AANobbMI/version/v1234567")
        );

        let mr_slug = sample_item(
            "Modrinth",
            Some("AANobbMI"),
            None,
            Some("https://modrinth.com/mod/sodium/"),
        );
        assert_eq!(
            validate_official_url(&mr_slug).as_deref(),
            Some("https://modrinth.com/mod/sodium")
        );

        let cf_proj = sample_item(
            "curseforge",
            Some("238222"),
            Some("5101363"),
            Some("https://www.curseforge.com/projects/238222/files/5101363"),
        );
        assert_eq!(
            validate_official_url(&cf_proj).as_deref(),
            Some("https://www.curseforge.com/projects/238222/files/5101363")
        );

        let cf_slug = sample_item(
            "CurseForge",
            Some("238222"),
            Some("5101363"),
            Some("https://www.curseforge.com/minecraft/mc-mods/jei/files/5101363"),
        );
        assert_eq!(
            validate_official_url(&cf_slug).as_deref(),
            Some("https://www.curseforge.com/minecraft/mc-mods/jei/files/5101363")
        );
    }

    #[test]
    fn validate_official_url_rejects_untrusted_malformed_and_cmd_injection_urls() {
        let bad_cases = [
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://cdn.modrinth.com/data/AANobbMI/versions/abc/sodium.jar"),
            ),
            sample_item(
                "curseforge",
                Some("238222"),
                Some("5101363"),
                Some("https://edge.forgecdn.net/files/5101/363/jei.jar"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://evil.example/mod/sodium"),
            ),
            sample_item(
                "modrinth",
                Some("238222"),
                None,
                Some("https://www.curseforge.com/projects/238222"),
            ),
            sample_item(
                "curseforge",
                Some("238222"),
                None,
                Some("https://modrinth.com/mod/sodium"),
            ),
            sample_item(
                "unknown",
                Some("AANobbMI"),
                None,
                Some("https://modrinth.com/mod/sodium"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("http://modrinth.com/mod/sodium"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("javascript:alert(1)"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://modrinth.com@evil.example/mod/sodium"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://modrinth.com:8443/mod/sodium"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://modrinth.com/mod/../admin"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://modrinth.com/mod/sodium?a=1&calc.exe"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                None,
                Some("https://modrinth.com/mod/sodium&calc.exe"),
            ),
            sample_item(
                "curseforge",
                Some("238222"),
                None,
                Some("https://www.curseforge.com/projects/238222|calc"),
            ),
            sample_item(
                "curseforge",
                Some("238222"),
                None,
                Some("https://www.curseforge.com/projects/238222%PATH%"),
            ),
            sample_item(
                "curseforge",
                Some("not-a-num"),
                Some("5101363"),
                Some("https://www.curseforge.com/minecraft/mc-mods/jei"),
            ),
            sample_item(
                "curseforge",
                Some("0"),
                Some("5101363"),
                Some("https://www.curseforge.com/projects/238222/files/5101363"),
            ),
            sample_item(
                "curseforge",
                Some("999999"),
                Some("5101363"),
                Some("https://www.curseforge.com/projects/238222/files/5101363"),
            ),
            sample_item(
                "curseforge",
                Some("238222"),
                Some("111111"),
                Some("https://www.curseforge.com/projects/238222/files/5101363"),
            ),
            sample_item(
                "modrinth",
                Some("AANobbMI"),
                Some("otherVer"),
                Some("https://modrinth.com/project/AANobbMI/version/v1234567"),
            ),
            sample_item(
                "modrinth",
                Some("bad&id"),
                None,
                Some("https://modrinth.com/mod/sodium"),
            ),
        ];

        for item in &bad_cases {
            assert!(
                validate_official_url(item).is_none(),
                "应当拒绝非法官方链接：{item:?}"
            );
        }
    }

    #[test]
    fn to_ui_item_formats_fields_and_computes_has_link() {
        let trusted = sample_item(
            "curseforge",
            Some("238222"),
            Some("5101363"),
            Some("https://www.curseforge.com/projects/238222/files/5101363"),
        );
        let ui_trusted = to_ui_item(&trusted);
        assert_eq!(ui_trusted.key.as_str(), "k1");
        assert_eq!(ui_trusted.source.as_str(), "CurseForge");
        assert_eq!(ui_trusted.ids.as_str(), "项目 238222 · 文件 5101363");
        assert_eq!(ui_trusted.path.as_str(), "mods/example.jar");
        assert_eq!(ui_trusted.reason.as_str(), "作者未授权分发");
        assert!(!ui_trusted.retryable);
        assert!(ui_trusted.has_link);

        let untrusted = Item {
            key: "k2".into(),
            source: String::new(),
            project_id: None,
            file_id: None,
            relative_path: None,
            reason: String::new(),
            retryable: true,
            official_url: Some("https://evil.example/file.jar".into()),
        };
        let ui_untrusted = to_ui_item(&untrusted);
        assert_eq!(ui_untrusted.source.as_str(), "未知来源");
        assert_eq!(ui_untrusted.ids.as_str(), "—");
        assert_eq!(ui_untrusted.path.as_str(), "（未提供目标路径）");
        assert_eq!(ui_untrusted.reason.as_str(), "文件缺失");
        assert!(ui_untrusted.retryable);
        assert!(!ui_untrusted.has_link);
    }

    #[test]
    fn stale_generation_and_target_guards_prevent_cross_instance_overwrite() {
        TARGETS.with_borrow_mut(Vec::clear);
        PANEL.take();

        let root_a = PathBuf::from("root-a");
        let root_b = PathBuf::from("root-b");
        let target_a_iso = Target {
            game_root: root_a.clone(),
            name: "PackA".into(),
            isolated: true,
        };
        let target_a_shared = Target {
            game_root: root_a.clone(),
            name: "PackA".into(),
            isolated: false,
        };
        let key_a = InstanceKey::of(&target_a_iso);
        let key_a_shared = InstanceKey::of(&target_a_shared);
        let key_b = InstanceKey::new(&root_a, "PackB");
        let key_other_root = InstanceKey::new(&root_b, "PackA");

        // 切换 isolated 不改变实例标识，不能绕过同实例互斥；同名不同根互不阻塞
        assert_eq!(key_a, key_a_shared);
        assert_ne!(key_a, key_other_root);

        let gen1 = next_generation();
        bump_target_gen(&key_a, gen1);
        PANEL.set(Some(PanelView {
            view_gen: gen1,
            target: target_a_iso,
            items: Vec::new(),
            loading: false,
            load_error: None,
        }));
        assert!(panel_tracks_instance(&key_a));
        assert!(panel_tracks_instance(&key_a_shared));
        assert!(!panel_tracks_instance(&key_b));
        assert!(!panel_tracks_instance(&key_other_root));
        assert!(is_latest_target_gen(&key_a, gen1));

        let gen2 = next_generation();
        bump_target_gen(&key_a, gen2);
        assert!(!is_latest_target_gen(&key_a, gen1));
        assert!(is_latest_target_gen(&key_a, gen2));

        let op_gen = next_generation();
        set_active_op(
            &key_a,
            ActiveOp {
                op_gen,
                kind: OpKind::Recheck,
            },
        );
        assert!(instance_busy(&root_a, "PackA"));
        assert!(
            active_op_for(&key_a_shared).is_some(),
            "切换版本隔离不得绕过同实例忙碌态"
        );
        assert!(!instance_busy(&root_a, "PackB"));
        assert!(
            !instance_busy(&root_b, "PackA"),
            "同名不同游戏根目录的实例互不阻塞"
        );
        clear_active_op(&key_a, gen1);
        assert!(instance_busy(&root_a, "PackA"), "旧代次不得清掉当前活跃操作");
        clear_active_op(&key_a, op_gen);
        assert!(!instance_busy(&root_a, "PackA"));

        PANEL.take();
        TARGETS.with_borrow_mut(Vec::clear);
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha1::digest(bytes))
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
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(25), move || {
            if weak.upgrade().is_none_or(|u| pred_timer(&u)) || Instant::now() >= deadline {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(predicate(ui), "{message}");
    }

    fn write_mrpack(path: &Path, index_json: &str) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("modrinth.index.json", opts).unwrap();
        zip.write_all(index_json.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    struct MockServer {
        base_url: String,
        /// 0 = 404, 1 = 慢响应后断流（用于取消测试）, 2 = 立即 200, 3 = 慢响应放行后返回 200（用于重开后完成测试）
        mode: Arc<AtomicU8>,
        slow_hit: Arc<AtomicBool>,
        release_slow: Arc<AtomicBool>,
    }

    fn start_mock_server(client_bytes: &'static [u8], mod_bytes: &'static [u8]) -> MockServer {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let mode = Arc::new(AtomicU8::new(0));
        let slow_hit = Arc::new(AtomicBool::new(false));
        let release_slow = Arc::new(AtomicBool::new(false));

        let server_url = base_url.clone();
        let mode_bg = mode.clone();
        let slow_hit_bg = slow_hit.clone();
        let release_slow_bg = release_slow.clone();
        let client_sha1 = sha1_hex(client_bytes);

        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let server_url = server_url.clone();
                let mode = mode_bg.clone();
                let slow_hit = slow_hit_bg.clone();
                let release_slow = release_slow_bg.clone();
                let client_sha1 = client_sha1.clone();
                std::thread::spawn(move || {
                    let mut req = [0u8; 4096];
                    let n = stream.read(&mut req).unwrap_or(0);
                    let head = String::from_utf8_lossy(&req[..n]);
                    let first_line = head.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    if path == "/version.json" {
                        let body = format!(
                            r#"{{"id":"1.21.1","type":"release","mainClass":"net.minecraft.client.main.Main","libraries":[],"downloads":{{"client":{{"url":"{server_url}/client.jar","sha1":"{client_sha1}","size":{}}}}}}}"#,
                            client_bytes.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        if method != "HEAD" {
                            let _ = stream.write_all(body.as_bytes());
                        }
                    } else if path == "/client.jar" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            client_bytes.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        if method != "HEAD" {
                            let _ = stream.write_all(client_bytes);
                        }
                    } else if path == "/mod-retry.jar" {
                        match mode.load(Ordering::SeqCst) {
                            0 => {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                            1 => {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    mod_bytes.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.flush();
                                if method != "HEAD" {
                                    slow_hit.store(true, Ordering::SeqCst);
                                    for _ in 0..160 {
                                        if release_slow.load(Ordering::Relaxed) {
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_millis(50));
                                    }
                                    // 取消测试释放后直接断开连接，避免竞态写入完整正文导致误判成功
                                }
                            }
                            3 => {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    mod_bytes.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.flush();
                                if method != "HEAD" {
                                    slow_hit.store(true, Ordering::SeqCst);
                                    for _ in 0..160 {
                                        if release_slow.load(Ordering::Relaxed) {
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_millis(50));
                                    }
                                    let _ = stream.write_all(mod_bytes);
                                }
                            }
                            _ => {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    mod_bytes.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                if method != "HEAD" {
                                    let _ = stream.write_all(mod_bytes);
                                }
                            }
                        }
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                });
            }
        });

        MockServer {
            base_url,
            mode,
            slow_hit,
            release_slow,
        }
    }

    #[test]
    #[ignore = "单独运行 Slint 真实回调与本地 HTTP，使用 Temp/ 独立临时游戏根"]
    fn pack_missing_callbacks() {
        const CLIENT_BYTES: &[u8] = b"PKclient";
        const MOD_BYTES: &[u8] = b"mod-bytes";
        const MANUAL_BYTES: &[u8] = b"manual-bytes";

        TARGETS.with_borrow_mut(Vec::clear);
        PANEL.take();

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join(format!("test-pack-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::env::set_var("GLAZE_ROOT", &root);
        std::env::set_var("GLAZE_NO_OPEN", "1");
        assert_eq!(paths::init(), root);
        paths::set_game_root("");
        paths::ensure_dirs().unwrap();

        let mut cfg = settings::Settings::load();
        cfg.mirror = "official".into();
        cfg.version_isolation = true;
        cfg.save().unwrap();

        let server = start_mock_server(CLIENT_BYTES, MOD_BYTES);

        // 写本地版本清单缓存，使原版底座完全走本地 HTTP，不触碰外网
        let manifest_json = format!(
            r#"{{"latest":{{"release":"1.21.1","snapshot":"1.21.1"}},"versions":[{{"id":"1.21.1","type":"release","url":"{}/version.json","releaseTime":"2024-08-08T00:00:00+00:00"}}]}}"#,
            server.base_url
        );
        std::fs::write(
            paths::cache_dir().join("version_manifest_v2.json"),
            manifest_json,
        )
        .unwrap();

        // 预置已存在的实例 ExistingInst（无缺件），并设为当前选中
        let existing_dir = paths::versions_dir().join("ExistingInst");
        std::fs::create_dir_all(&existing_dir).unwrap();
        std::fs::write(
            existing_dir.join("ExistingInst.json"),
            r#"{"id":"ExistingInst","type":"release","mainClass":"net.minecraft.client.main.Main","libraries":[]}"#,
        )
        .unwrap();
        std::fs::write(existing_dir.join("ExistingInst.jar"), CLIENT_BYTES).unwrap();

        // 构造临时 .mrpack：1 个 404 可重试文件 + 1 个无直链需手动补齐文件
        let mrpack_path = root.join("ImportedPack.mrpack");
        let index_json = format!(
            r#"{{
                "formatVersion": 1,
                "game": "minecraft",
                "versionId": "1.0.0",
                "name": "ImportedPack",
                "dependencies": {{ "minecraft": "1.21.1" }},
                "files": [
                    {{
                        "path": "mods/retryable.jar",
                        "hashes": {{ "sha1": "{}" }},
                        "downloads": ["{}/mod-retry.jar"],
                        "fileSize": {},
                        "env": {{ "client": "required", "server": "unsupported" }}
                    }},
                    {{
                        "path": "mods/manual.jar",
                        "hashes": {{ "sha1": "{}" }},
                        "downloads": [],
                        "fileSize": {},
                        "env": {{ "client": "required", "server": "unsupported" }}
                    }}
                ]
            }}"#,
            sha1_hex(MOD_BYTES),
            server.base_url,
            MOD_BYTES.len(),
            sha1_hex(MANUAL_BYTES),
            MANUAL_BYTES.len()
        );
        write_mrpack(&mrpack_path, &index_json);

        let ui = AppWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState {
            root: root.clone(),
            versions: Vec::new(),
            manifest: Vec::new(),
            accounts: Vec::new(),
            sel: None,
            dl_filter: String::new(),
            dl_search: String::new(),
            ip_edited: false,
            res_cat: 0,
            res_q: String::new(),
            res_all_mc: false,
            res_loader: "auto".into(),
            res_sort: 0,
            res_src: 0,
            res_page: 1,
        }));

        {
            let weak = ui.as_weak();
            let st = state.clone();
            ui.on_rescan(move || {
                if let Some(u) = weak.upgrade() {
                    let mut s = st.borrow_mut();
                    rescan_into(&u, &mut s);
                }
            });
        }
        {
            let weak = ui.as_weak();
            let st = state.clone();
            ui.on_select_version(move |name| {
                let Some(u) = weak.upgrade() else { return };
                {
                    let mut s = st.borrow_mut();
                    s.sel = s.versions.iter().position(|v| v.name == name.as_str());
                    let items = version_items(&s.versions, s.sel);
                    u.set_versions(ModelRc::new(VecModel::from(items)));
                }
                fill_sel(&u, &st.borrow());
            });
        }
        bind(&ui, state.clone());
        crate::ui::version::edit::bind(&ui, state.clone());
        crate::ui::downloads::bind(&ui);

        // 1. 初始扫描并选中 ExistingInst（无缺件）
        ui.invoke_rescan();
        ui.invoke_select_version("ExistingInst".into());
        assert_eq!(ui.get_sel_name().as_str(), "ExistingInst");
        assert_eq!(ui.get_pack_missing_count(), 0);

        // 2. 通过 pack::start 导入 ImportedPack：按 r.name 打开共用面板，不覆盖 ExistingInst 计数
        crate::ui::pack::start(&ui, mrpack_path);
        wait_until(
            &ui,
            |u| !u.get_install_busy() && !u.get_pack_missing_busy() && u.get_show_pack_missing(),
            Duration::from_secs(45),
            "整合包导入后应自动打开缺失文件面板并完成加载",
        );
        assert!(install_slot().lock().unwrap().is_none(), "导入后安装槽未释放");
        assert!(ui.get_toast_text().contains("有 2 个缺失文件"));
        assert_eq!(ui.get_sel_name().as_str(), "ExistingInst");
        assert_eq!(ui.get_pack_missing_count(), 0, "当前选中 ExistingInst 不应被导入实例计数覆盖");
        assert_eq!(ui.get_pack_missing_name().as_str(), "ImportedPack");
        assert_eq!(ui.get_pack_missing_items().row_count(), 2);
        assert_eq!(ui.get_pack_missing_retryable(), 1);
        assert!(ui.get_pack_missing_error().is_empty());

        // 校验本地未受信 URL 不暴露为可打开的官方链接
        let first_item = ui.get_pack_missing_items().row_data(0).unwrap();
        assert!(!first_item.has_link);
        if let Ok(mut g) = LAST_OPENED_URL.get_or_init(|| Mutex::new(None)).lock() {
            *g = None;
        }
        ui.invoke_open_pack_missing_link(first_item.key);
        assert!(
            LAST_OPENED_URL
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap()
                .is_none(),
            "未受信链接不得交给系统打开"
        );

        // 3. 可信官网回调正例（Modrinth / CurseForge，尊重 GLAZE_NO_OPEN）
        let saved_panel = current_panel().unwrap();
        let trusted_cf = Item {
            key: "trusted-cf".into(),
            source: "curseforge".into(),
            project_id: Some("238222".into()),
            file_id: Some("5101363".into()),
            relative_path: Some("mods/jei.jar".into()),
            reason: "作者未授权分发".into(),
            retryable: false,
            official_url: Some("https://www.curseforge.com/projects/238222/files/5101363".into()),
        };
        let trusted_mr = Item {
            key: "trusted-mr".into(),
            source: "modrinth".into(),
            project_id: Some("AANobbMI".into()),
            file_id: Some("v1234567".into()),
            relative_path: Some("mods/sodium.jar".into()),
            reason: "需要手动下载".into(),
            retryable: false,
            official_url: Some("https://modrinth.com/project/AANobbMI/version/v1234567".into()),
        };
        PANEL.set(Some(PanelView {
            items: vec![trusted_cf, trusted_mr],
            ..saved_panel.clone()
        }));
        sync_panel_ui(&ui);
        assert!(ui.get_pack_missing_items().row_data(0).unwrap().has_link);
        assert!(ui.get_pack_missing_items().row_data(1).unwrap().has_link);
        assert_eq!(ui.get_pack_missing_retryable(), 0, "全为不可重试项时 retryable 计数应为 0");

        ui.invoke_open_pack_missing_link("trusted-cf".into());
        assert_eq!(
            LAST_OPENED_URL
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap()
                .as_deref(),
            Some("https://www.curseforge.com/projects/238222/files/5101363")
        );
        assert!(ui
            .get_toast_text()
            .contains("https://www.curseforge.com/projects/238222/files/5101363"));

        ui.invoke_open_pack_missing_link("trusted-mr".into());
        assert_eq!(
            LAST_OPENED_URL
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap()
                .as_deref(),
            Some("https://modrinth.com/project/AANobbMI/version/v1234567")
        );
        PANEL.set(Some(saved_panel));
        sync_panel_ui(&ui);

        // 4. 切换选中到 ImportedPack，验证 fill_sel / clear_sel 与版本页 open-pack-missing
        ui.invoke_select_version("ImportedPack".into());
        assert_eq!(ui.get_pack_missing_count(), 2);
        clear_sel(&ui);
        assert_eq!(ui.get_pack_missing_count(), 0);
        fill_sel(&ui, &state.borrow());
        assert_eq!(ui.get_pack_missing_count(), 2);

        ui.invoke_select_version("ExistingInst".into());
        assert_eq!(ui.get_pack_missing_count(), 0);
        ui.invoke_open_pack_missing();
        wait_until(
            &ui,
            |u| !u.get_pack_missing_busy(),
            Duration::from_secs(15),
            "打开 ExistingInst 缺失面板超时",
        );
        assert_eq!(ui.get_pack_missing_name().as_str(), "ExistingInst");
        assert_eq!(ui.get_pack_missing_items().row_count(), 0);
        assert_eq!(ui.get_pack_missing_retryable(), 0);

        // 5. 旧加载晚返回：不得覆写新实例、计数，也不得弹出旧错误
        let imported_target = Target {
            game_root: paths::game_dir(),
            name: "ImportedPack".into(),
            isolated: true,
        };
        let stale_gen = 1; // 远早于当前 view_gen 与 latest_gen
        ui.set_show_error(false);
        ui.set_toast_text(SharedString::from("steady"));
        finish_load(&ui, stale_gen, &imported_target, Err("旧加载超时".into()));
        assert_eq!(ui.get_pack_missing_name().as_str(), "ExistingInst");
        assert_eq!(ui.get_pack_missing_items().row_count(), 0);
        assert_eq!(ui.get_pack_missing_count(), 0);
        assert!(!ui.get_show_error(), "旧加载失败不得弹出错误弹窗");
        assert!(ui.get_pack_missing_error().is_empty());

        // 当前加载失败时必须进入独立错误态，而非显示空态齐全
        let current_view = current_panel().unwrap();
        finish_load(
            &ui,
            current_view.view_gen,
            &current_view.target,
            Err("清单文件损坏".into()),
        );
        assert!(ui.get_pack_missing_error().contains("清单文件损坏"));
        assert!(ui.get_show_error());
        ui.set_show_error(false);

        // 关闭面板后，即使当前视图的延迟读取失败到达，也不得弹出旧错误弹窗
        ui.set_show_pack_missing(false);
        finish_load(
            &ui,
            current_view.view_gen,
            &current_view.target,
            Err("关闭后迟到的错误".into()),
        );
        assert!(
            !ui.get_show_error(),
            "面板已关闭时不得弹出迟到的读取错误弹窗"
        );
        assert!(ui.get_pack_missing_error().contains("关闭后迟到的错误"));

        ui.invoke_select_version("ImportedPack".into());
        ui.invoke_open_pack_missing();
        wait_until(
            &ui,
            |u| !u.get_pack_missing_busy(),
            Duration::from_secs(15),
            "打开 ImportedPack 缺失面板超时",
        );
        assert_eq!(ui.get_pack_missing_name().as_str(), "ImportedPack");
        assert_eq!(ui.get_pack_missing_items().row_count(), 2);
        assert_eq!(ui.get_pack_missing_retryable(), 1);
        assert!(ui.get_pack_missing_error().is_empty());

        // 6. 其他安装占用槽位时：拒绝重试且专属取消回调绝不能取消其他安装
        let (other_prog, _) = DownloadSlot::Install.start(&ui, "other-install", "测试", "占位");
        assert!(ui.get_install_busy());
        assert!(!ui.get_pack_missing_can_cancel(), "非本次重试不得显示专属取消");
        ui.invoke_retry_pack_missing();
        assert!(!ui.get_pack_missing_busy());
        ui.invoke_cancel_pack_missing_retry();
        assert!(!other_prog.cancelled(), "专属取消回调不得取消其他安装任务");
        assert!(install_slot()
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(&p.cancel, &other_prog.cancel)));
        DownloadSlot::Install.finish(&ui);

        // 7. 重试中途取消：明确断言 slow_hit 且 install_busy 后通过专属取消回调取消，释放槽位并保留清单
        server.mode.store(1, Ordering::SeqCst);
        server.slow_hit.store(false, Ordering::SeqCst);
        server.release_slow.store(false, Ordering::SeqCst);
        ui.invoke_retry_pack_missing();
        assert!(ui.get_install_busy());
        assert!(ui.get_pack_missing_busy());
        assert!(ui.get_pack_missing_can_cancel());
        let slow_hit_ref = server.slow_hit.clone();
        wait_until(
            &ui,
            move |u| slow_hit_ref.load(Ordering::SeqCst) || !u.get_install_busy(),
            Duration::from_secs(15),
            "等待重试命中本地慢响应超时",
        );
        assert!(server.slow_hit.load(Ordering::SeqCst), "重试应已命中慢响应");
        assert!(ui.get_install_busy(), "取消前安装槽应处于忙碌状态");
        ui.invoke_cancel_pack_missing_retry();
        server.release_slow.store(true, Ordering::SeqCst);
        wait_until(
            &ui,
            |u| !u.get_install_busy() && !u.get_pack_missing_busy(),
            Duration::from_secs(20),
            "取消重试后未释放槽位或忙碌态",
        );
        assert!(install_slot().lock().unwrap().is_none(), "取消后安装槽未释放");
        assert!(!ui.get_pack_missing_can_cancel());
        assert_eq!(ui.get_pack_missing_items().row_count(), 2, "取消后应保留可恢复清单");
        assert_eq!(ui.get_pack_missing_count(), 2);

        // 8. 旧回调隔离：ImportedPack 重试进行中切到 ExistingInst，不能取消或覆盖 ExistingInst，但安装槽必须释放
        server.mode.store(1, Ordering::SeqCst);
        server.slow_hit.store(false, Ordering::SeqCst);
        server.release_slow.store(false, Ordering::SeqCst);
        ui.invoke_retry_pack_missing();
        let slow_hit_ref = server.slow_hit.clone();
        wait_until(
            &ui,
            move |u| slow_hit_ref.load(Ordering::SeqCst) || !u.get_install_busy(),
            Duration::from_secs(15),
            "等待第二次慢响应超时",
        );
        assert!(server.slow_hit.load(Ordering::SeqCst));
        assert!(ui.get_install_busy());

        open_target(
            &ui,
            Target {
                game_root: paths::game_dir(),
                name: "ExistingInst".into(),
                isolated: true,
            },
        );
        wait_until(
            &ui,
            |u| !u.get_pack_missing_busy(),
            Duration::from_secs(15),
            "切换至 ExistingInst 加载超时",
        );
        assert!(!ui.get_pack_missing_can_cancel(), "切到另一实例后不得展示旧重试取消按钮");
        ui.set_show_error(false);
        ui.set_toast_text(SharedString::from("on-existing"));
        // 通过下载管理侧全局取消结束后台旧重试
        ui.invoke_cancel_install();
        server.release_slow.store(true, Ordering::SeqCst);
        wait_until(
            &ui,
            |u| !u.get_install_busy(),
            Duration::from_secs(20),
            "旧重试任务退出后未释放安装槽",
        );
        assert!(install_slot().lock().unwrap().is_none());
        assert_eq!(ui.get_pack_missing_name().as_str(), "ExistingInst");
        assert_eq!(ui.get_pack_missing_items().row_count(), 0);
        assert!(!ui.get_show_error(), "旧重试退出不得对新实例弹错误");
        assert_ne!(
            ui.get_toast_text().as_str(),
            "已取消补全缺失文件",
            "旧重试退出不得覆盖新实例 Toast"
        );

        // 9. 关闭并重开同一实例（ImportedPack）：恢复忙碌与专属取消、阻止并发 recheck，完成后刷新同目标最新面板
        ui.invoke_select_version("ImportedPack".into());
        ui.invoke_open_pack_missing();
        wait_until(
            &ui,
            |u| !u.get_pack_missing_busy(),
            Duration::from_secs(15),
            "重新打开 ImportedPack 超时",
        );
        server.mode.store(3, Ordering::SeqCst);
        server.slow_hit.store(false, Ordering::SeqCst);
        server.release_slow.store(false, Ordering::SeqCst);
        ui.invoke_retry_pack_missing();
        let slow_hit_ref = server.slow_hit.clone();
        wait_until(
            &ui,
            move |u| slow_hit_ref.load(Ordering::SeqCst) || !u.get_install_busy(),
            Duration::from_secs(15),
            "等待重开测试慢响应超时",
        );
        assert!(server.slow_hit.load(Ordering::SeqCst));
        assert!(ui.get_install_busy());

        ui.set_show_pack_missing(false);
        ui.invoke_open_pack_missing();
        assert!(ui.get_show_pack_missing());
        assert!(ui.get_pack_missing_busy(), "关闭重开同实例应恢复忙碌状态");
        assert!(ui.get_pack_missing_can_cancel(), "关闭重开同实例应恢复本次重试取消能力");
        // 重试进行中点击重新检测应被拦截，不启动并发 recheck
        ui.invoke_recheck_pack_missing();
        assert!(ui.get_pack_missing_busy());
        assert!(ui.get_pack_missing_can_cancel());

        // 切换版本隔离设置后重开同实例：仍须保持忙碌与互斥，且同名不同根不阻塞
        let mut toggled_cfg = settings::Settings::load();
        toggled_cfg.version_isolation = false;
        toggled_cfg.save().unwrap();
        assert!(instance_busy(&paths::game_dir(), "ImportedPack"));
        assert!(
            !instance_busy(&root.join("other-game-root"), "ImportedPack"),
            "同名不同游戏根不应互相阻塞"
        );
        assert!(!instance_busy(&paths::game_dir(), "ExistingInst"));
        ui.set_show_pack_missing(false);
        ui.invoke_open_pack_missing();
        assert!(ui.get_pack_missing_busy(), "切换隔离后重开同实例不得绕过忙碌互斥");
        assert!(ui.get_pack_missing_can_cancel(), "切换隔离后重开同实例仍可取消本次重试");
        ui.invoke_recheck_pack_missing();
        assert!(ui.get_pack_missing_busy());
        toggled_cfg.version_isolation = true;
        toggled_cfg.save().unwrap();
        ui.set_show_pack_missing(false);
        ui.invoke_open_pack_missing();
        assert!(ui.get_pack_missing_busy());

        // 在途重试期间阻止同实例重命名与删除（真实 edit::bind 回调）
        ui.set_edit_note(false);
        ui.set_edit_value("ImportedPackRenamed".into());
        ui.set_show_edit(true);
        ui.invoke_edit_confirm();
        assert!(!ui.get_show_edit());
        assert!(ui.get_toast_text().contains("缺失文件"));
        assert!(paths::versions_dir().join("ImportedPack").is_dir());
        assert!(!paths::versions_dir().join("ImportedPackRenamed").exists());

        ui.set_show_del(true);
        ui.invoke_delete_version();
        assert!(!ui.get_show_del());
        assert!(ui.get_toast_text().contains("缺失文件"));
        assert!(paths::versions_dir().join("ImportedPack").is_dir());

        // 放行慢响应返回 200：重试完成后自动刷新重开后的同目标面板
        server.release_slow.store(true, Ordering::SeqCst);
        wait_until(
            &ui,
            |u| !u.get_install_busy() && !u.get_pack_missing_busy(),
            Duration::from_secs(30),
            "重开同实例后重试完成超时",
        );
        assert!(!instance_busy(&paths::game_dir(), "ImportedPack"));
        assert!(install_slot().lock().unwrap().is_none(), "重试成功后安装槽未释放");
        assert!(!ui.get_pack_missing_can_cancel());
        let inst_dir = paths::instance_dir("ImportedPack", true);
        assert_eq!(
            std::fs::read(inst_dir.join("mods").join("retryable.jar")).unwrap(),
            MOD_BYTES
        );
        assert_eq!(ui.get_pack_missing_items().row_count(), 1);
        assert_eq!(ui.get_pack_missing_retryable(), 0);
        assert_eq!(ui.get_pack_missing_count(), 1);
        let remain = ui.get_pack_missing_items().row_data(0).unwrap();
        assert!(!remain.retryable, "剩余项应为不可自动重试项");

        // 仅剩不可重试项时点击重试不应占用安装槽
        ui.invoke_retry_pack_missing();
        assert!(!ui.get_install_busy());
        assert!(!ui.get_pack_missing_busy());

        // 10. 模拟重启持久：清空内存态并重新扫描，仍能恢复剩余 1 条记录
        PANEL.take();
        TARGETS.with_borrow_mut(Vec::clear);
        ui.set_show_pack_missing(false);
        clear_sel(&ui);
        assert_eq!(ui.get_pack_missing_count(), 0);
        state.borrow_mut().sel = None;
        ui.invoke_rescan();
        ui.invoke_select_version("ImportedPack".into());
        assert_eq!(ui.get_pack_missing_count(), 1, "重启后应恢复剩余缺件计数");
        ui.invoke_open_pack_missing();
        wait_until(
            &ui,
            |u| !u.get_pack_missing_busy(),
            Duration::from_secs(15),
            "重启后打开 ImportedPack 缺失面板超时",
        );
        assert_eq!(ui.get_pack_missing_items().row_count(), 1);
        assert_eq!(ui.get_pack_missing_retryable(), 0);

        // 11. 本地手动补齐后重新检测：计数清零且重启后持久化保持 0
        std::fs::create_dir_all(inst_dir.join("mods")).unwrap();
        std::fs::write(inst_dir.join("mods").join("manual.jar"), MANUAL_BYTES).unwrap();
        ui.invoke_recheck_pack_missing();
        wait_until(
            &ui,
            |u| !u.get_pack_missing_busy(),
            Duration::from_secs(15),
            "重新检测超时",
        );
        assert_eq!(ui.get_pack_missing_items().row_count(), 0);
        assert_eq!(ui.get_pack_missing_retryable(), 0);
        assert_eq!(ui.get_pack_missing_count(), 0);

        PANEL.take();
        TARGETS.with_borrow_mut(Vec::clear);
        clear_sel(&ui);
        state.borrow_mut().sel = None;
        ui.invoke_rescan();
        ui.invoke_select_version("ImportedPack".into());
        assert_eq!(ui.get_pack_missing_count(), 0, "全部补齐后重启应保持 0 缺件");

        let _ = std::fs::remove_dir_all(&root);
    }
}
