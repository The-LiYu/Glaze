//! 服务器收藏与直连弹窗（G14）
//!
//! 严格通过冻结核心接口 `crate::mc::install::servers` 管理启动器级服务器收藏、
//! 手动状态查询与目标版本支持核验：
//! - 仅在用户点击「测状态」时在后台线程发起单次手动查询，不后台扫描，
//!   通过单调代次阻止旧异步结果覆写新结果或已移除/已关闭的界面状态；
//! - 直连启动前冻结当前 `paths::game_dir()` 与 `sel-name`，校验地址、版本支持与互斥忙态，
//!   并明确展示目标服务器与当前实例等待用户显式确认；
//! - 确认瞬间再次核验上下文一致、目标仍存在、无忙态/运行中冲突、且未重复提交，
//!   通过后仅调用一次冻结回调 `AppWindow::invoke_server_launch(address, root, version)`，
//!   由根模块完成二次核验并复用 G13 启动路径。

use crate::mc::install::servers::{self as backend, ServerAddress, ServerEntry, SupportProof};
use crate::prelude::*;
use crate::ui::version::missing::BusyReason;
use crate::ServerItem;
use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::Arc;

enum AddressHandle {
    Real(ServerAddress),
    #[cfg(test)]
    Fake(String),
}

struct RowStatus {
    probe_gen: u64,
    kind: &'static str,
    text: String,
}

enum ConfirmProof {
    Real(Box<SupportProof>),
    #[cfg(test)]
    Fake,
}

struct DispatchProof {
    address: String,
    root: String,
    version: String,
    proof: Box<SupportProof>,
}

struct PendingConfirm {
    confirm_gen: u64,
    server_id: String,
    address: String,
    root: String,
    root_path: PathBuf,
    version: String,
    proof: ConfirmProof,
    ready: bool,
    consumed: bool,
}

struct ServersUiState {
    entries: Vec<ServerEntry>,
    statuses: BTreeMap<String, RowStatus>,
    status_seq: u64,
    list_gen: u64,
    confirm_gen: u64,
    pending: Option<PendingConfirm>,
    dispatch_lock: bool,
}

impl ServersUiState {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            statuses: BTreeMap::new(),
            status_seq: 0,
            list_gen: 0,
            confirm_gen: 0,
            pending: None,
            dispatch_lock: false,
        }
    }
}

thread_local! {
    static SERVERS_STATE: RefCell<ServersUiState> = const { RefCell::new(ServersUiState::new()) };
    static DISPATCH_PROOF: RefCell<Option<DispatchProof>> = const { RefCell::new(None) };
}

/// 同步 Slint 回调一次性移交真实确认凭证，任意直接调用/旧回调无权启动。
pub(crate) fn take_confirmed_support(address: &str, root: &str, version: &str) -> Option<Box<SupportProof>> {
    DISPATCH_PROOF.with_borrow_mut(|slot| {
        let proof = slot.take()?;
        (proof.address == address && proof.root == root && proof.version == version).then_some(proof.proof)
    })
}

const MAX_STATUS_WORKERS: usize = 4;
static STATUS_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct StatusSlot;
impl StatusSlot {
    fn acquire() -> Option<Self> {
        use std::sync::atomic::Ordering;
        let mut active = STATUS_WORKERS.load(Ordering::Acquire);
        loop {
            if active >= MAX_STATUS_WORKERS { return None; }
            match STATUS_WORKERS.compare_exchange_weak(active, active + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self),
                Err(current) => active = current,
            }
        }
    }
}
impl Drop for StatusSlot {
    fn drop(&mut self) {
        STATUS_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
#[derive(Clone)]
struct TestServersHooks {
    parse_address: Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>,
    list: Arc<dyn Fn() -> Result<Vec<ServerEntry>, String> + Send + Sync>,
    save: Arc<dyn Fn(&str, &str) -> Result<ServerEntry, String> + Send + Sync>,
    remove: Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
    status: Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>,
    validate_support: Arc<dyn Fn(&Path, &str) -> Result<(), String> + Send + Sync>,
}

#[cfg(test)]
static TEST_SERVERS_HOOK: Mutex<Option<TestServersHooks>> = Mutex::new(None);

#[cfg(test)]
fn get_test_servers_hook() -> Option<TestServersHooks> {
    TEST_SERVERS_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn run_parse_address(raw: &str) -> Result<AddressHandle, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_servers_hook() {
        return (hook.parse_address)(raw).map(AddressHandle::Fake);
    }
    backend::parse_address(raw).map(AddressHandle::Real)
}

fn run_list() -> Result<Vec<ServerEntry>, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_servers_hook() {
        return (hook.list)();
    }
    backend::list()
}

fn run_save(name: &str, address: &str) -> Result<ServerEntry, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_servers_hook() {
        return (hook.save)(name, address);
    }
    backend::save(name, address)
}

fn run_remove(id: &str) -> Result<(), String> {
    #[cfg(test)]
    if let Some(hook) = get_test_servers_hook() {
        return (hook.remove)(id);
    }
    backend::remove(id)
}

fn run_status(address: &AddressHandle) -> Result<String, String> {
    match address {
        AddressHandle::Real(real) => backend::status(real),
        #[cfg(test)]
        AddressHandle::Fake(fake) => {
            if let Some(hook) = get_test_servers_hook() {
                (hook.status)(fake)
            } else {
                Err("测试假核心未注册".to_string())
            }
        }
    }
}

fn run_resolve_support(game_root: &Path, version: &str) -> Result<ConfirmProof, String> {
    #[cfg(test)]
    if let Some(hook) = get_test_servers_hook() {
        return (hook.validate_support)(game_root, version).map(|_| ConfirmProof::Fake);
    }
    backend::resolve_support(game_root, version).map(|proof| ConfirmProof::Real(Box::new(proof)))
}

fn run_verify_support(game_root: &Path, version: &str, proof: &ConfirmProof) -> Result<(), String> {
    match proof {
        ConfirmProof::Real(proof) => backend::verify_support_unchanged(game_root, version, proof).map(|_| ()),
        #[cfg(test)]
        ConfirmProof::Fake => get_test_servers_hook().ok_or_else(|| "测试支持证明已失效".to_string())
            .and_then(|hook| (hook.validate_support)(game_root, version)),
    }
}

fn clone_entry(entry: &ServerEntry) -> ServerEntry {
    ServerEntry {
        id: entry.id.clone(),
        name: entry.name.clone(),
        address: entry.address.clone(),
    }
}

fn path_eq(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = false;
    for ch in raw.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | ' ') {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn launch_busy_reason(u: &AppWindow, game_root: &Path, version: &str) -> Option<String> {
    if u.get_launching() || u.get_game_running() || mc::launch::game_info().is_some() {
        return Some("游戏正在启动或已经运行，无法直连服务器".to_string());
    }
    if u.get_del_busy() {
        return Some("正在备份并删除版本，请等待完成后再直连服务器".to_string());
    }
    if !version.is_empty()
        && crate::ui::version::missing::busy_reason(game_root, version) == Some(BusyReason::Delete)
    {
        return Some("正在备份并删除版本，请等待完成后再直连服务器".to_string());
    }
    if !version.is_empty() {
        if let Some(msg) = crate::ui::mods::busy_conflict_for_launch(u, game_root, version) {
            return Some(msg);
        }
    } else if u.get_mod_batch_busy() {
        return Some("正在执行 Mod 批量更新或回滚，请等待完成后再直连服务器".to_string());
    }
    if let Some(msg) = crate::ui::version::cloning::busy_conflict_for_launch(u, game_root, version)
        .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
    {
        return Some(msg);
    }
    if u.get_install_busy()
        || install_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    {
        return Some("正在执行安装或修复任务，请等待完成后再直连服务器".to_string());
    }
    if crate::ui::update::is_installing(u) {
        return Some("正在下载或安装启动器更新，请等待完成后再直连服务器".to_string());
    }
    None
}

fn clear_confirm_ui(u: &AppWindow) {
    u.set_servers_confirm_open(false);
    u.set_servers_confirm_name(SharedString::default());
    u.set_servers_confirm_address(SharedString::default());
    u.set_servers_confirm_root(SharedString::default());
    u.set_servers_confirm_version(SharedString::default());
    u.set_servers_confirm_error(SharedString::default());
    u.set_servers_confirm_ready(false);
}

fn sync_items(u: &AppWindow, state: &ServersUiState) {
    let selected_id = state.pending.as_ref().map(|p| p.server_id.as_str());
    let rows: Vec<ServerItem> = state
        .entries
        .iter()
        .map(|entry| {
            let status = state.statuses.get(&entry.id);
            let status_kind = status.map_or("idle", |s| s.kind);
            let status_text = status.map_or("", |s| s.text.as_str());
            ServerItem {
                id: SharedString::from(entry.id.as_str()),
                name: SharedString::from(sanitize_inline(&entry.name, 120)),
                address: SharedString::from(sanitize_inline(&entry.address, 200)),
                status_kind: SharedString::from(status_kind),
                status_text: SharedString::from(status_text),
                testing: status_kind == "testing",
                selected: selected_id == Some(entry.id.as_str()),
            }
        })
        .collect();
    u.set_servers_items(ModelRc::new(VecModel::from(rows)));
}

fn reload_list(u: &AppWindow, clear_statuses: bool) {
    match run_list() {
        Ok(list) => {
            SERVERS_STATE.with_borrow_mut(|st| {
                st.list_gen = st.list_gen.wrapping_add(1);
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                st.entries = list;
                if clear_statuses {
                    st.statuses.clear();
                } else {
                    let entries = &st.entries;
                    st.statuses.retain(|k, v| {
                        entries.iter().any(|e| e.id == *k) && v.kind != "testing"
                    });
                }
                sync_items(u, st);
            });
            clear_confirm_ui(u);
            u.set_servers_error(SharedString::default());
        }
        Err(err) => {
            SERVERS_STATE.with_borrow_mut(|st| {
                st.list_gen = st.list_gen.wrapping_add(1);
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                if clear_statuses {
                    st.entries.clear();
                    st.statuses.clear();
                }
                sync_items(u, st);
            });
            clear_confirm_ui(u);
            u.set_servers_status(SharedString::default());
            u.set_servers_error(SharedString::from(sanitize_inline(
                &format!("读取服务器收藏失败：{err}"),
                280,
            )));
        }
    }
}

/// 注册服务器收藏与直连弹窗回调（G14 冻结入口）。
pub(crate) fn on_context_changed(u: &AppWindow) {
    let invalidated = SERVERS_STATE.with_borrow_mut(|st| {
        if st.pending.take().is_none() { return false; }
        st.confirm_gen = st.confirm_gen.wrapping_add(1);
        st.dispatch_lock = false;
        sync_items(u, st);
        true
    });
    if invalidated {
        u.set_servers_confirm_ready(false);
        if u.get_servers_confirm_open() {
            u.set_servers_confirm_error("实例或目录已变化，请重新确认".into());
        }
    }
}

pub(crate) fn bind(ui: &AppWindow, _state: Rc<RefCell<AppState>>) {
    // 打开弹窗：只加载收藏列表，不自动发起任何网络状态检测
    {
        let u = ui.as_weak();
        ui.on_open_servers(move || {
            let Some(u) = u.upgrade() else { return };
            u.set_servers_status(SharedString::default());
            u.set_servers_error(SharedString::default());
            reload_list(&u, true);
            u.set_show_servers(true);
        });
    }

    // 关闭弹窗：立即作废未完成的状态查询与待确认直连，不触发启动
    {
        let u = ui.as_weak();
        ui.on_servers_close(move || {
            let Some(u) = u.upgrade() else { return };
            SERVERS_STATE.with_borrow_mut(|st| {
                st.list_gen = st.list_gen.wrapping_add(1);
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                sync_items(&u, st);
            });
            clear_confirm_ui(&u);
            u.set_servers_status(SharedString::default());
            u.set_servers_error(SharedString::default());
            u.set_show_servers(false);
        });
    }

    // 手动刷新收藏列表
    {
        let u = ui.as_weak();
        ui.on_servers_refresh(move || {
            let Some(u) = u.upgrade() else { return };
            u.set_servers_status(SharedString::default());
            reload_list(&u, false);
        });
    }

    // 添加服务器收藏
    {
        let u = ui.as_weak();
        ui.on_servers_add(move |name, address| {
            let Some(u) = u.upgrade() else { return };
            u.set_servers_error(SharedString::default());
            u.set_servers_status(SharedString::default());
            match run_save(name.as_str(), address.as_str()) {
                Ok(entry) => {
                    let saved_name = sanitize_inline(&entry.name, 80);
                    u.set_servers_new_name(SharedString::default());
                    u.set_servers_new_address(SharedString::default());
                    match run_list() {
                        Ok(list) => {
                            SERVERS_STATE.with_borrow_mut(|st| {
                                st.entries = list;
                                sync_items(&u, st);
                            });
                            u.set_servers_status(SharedString::from(format!(
                                "已收藏服务器「{saved_name}」"
                            )));
                        }
                        Err(err) => {
                            SERVERS_STATE.with_borrow_mut(|st| {
                                if !st.entries.iter().any(|e| e.id == entry.id) {
                                    st.entries.push(entry);
                                }
                                sync_items(&u, st);
                            });
                            u.set_servers_error(SharedString::from(sanitize_inline(
                                &format!("已保存，但刷新列表失败：{err}"),
                                260,
                            )));
                        }
                    }
                }
                Err(err) => {
                    u.set_servers_error(SharedString::from(sanitize_inline(
                        &format!("添加收藏失败：{err}"),
                        260,
                    )));
                }
            }
        });
    }

    // 移除服务器收藏（若正在确认该服务器，立即作废确认）
    {
        let u = ui.as_weak();
        ui.on_servers_remove(move |id| {
            let Some(u) = u.upgrade() else { return };
            let target_id = id.to_string();
            u.set_servers_error(SharedString::default());
            u.set_servers_status(SharedString::default());
            match run_remove(&target_id) {
                Ok(()) => {
                    let invalidated_confirm = SERVERS_STATE.with_borrow_mut(|st| {
                        st.entries.retain(|e| e.id != target_id);
                        st.statuses.remove(&target_id);
                        let hit = st
                            .pending
                            .as_ref()
                            .is_some_and(|p| p.server_id == target_id);
                        if hit {
                            st.confirm_gen = st.confirm_gen.wrapping_add(1);
                            st.pending = None;
                            st.dispatch_lock = false;
                        }
                        hit
                    });
                    if invalidated_confirm {
                        clear_confirm_ui(&u);
                    }
                    if let Ok(list) = run_list() {
                        SERVERS_STATE.with_borrow_mut(|st| {
                            st.entries = list;
                            sync_items(&u, st);
                        });
                    } else {
                        SERVERS_STATE.with_borrow(|st| sync_items(&u, st));
                    }
                    u.set_servers_status(SharedString::from("已移除服务器收藏"));
                }
                Err(err) => {
                    u.set_servers_error(SharedString::from(sanitize_inline(
                        &format!("移除收藏失败：{err}"),
                        260,
                    )));
                }
            }
        });
    }

    // 手动测状态：后台执行 + 异步代次防旧结果覆盖
    {
        let u = ui.as_weak();
        ui.on_servers_test_status(move |id| {
            let Some(u) = u.upgrade() else { return };
            let target_id = id.to_string();
            u.set_servers_error(SharedString::default());

            let entry = SERVERS_STATE.with_borrow(|st| {
                st.entries
                    .iter()
                    .find(|e| e.id == target_id)
                    .map(clone_entry)
            });
            let Some(entry) = entry else {
                u.set_servers_error(SharedString::from("未找到该服务器条目，请刷新列表"));
                return;
            };

            let parsed = match run_parse_address(&entry.address) {
                Ok(addr) => addr,
                Err(err) => {
                    SERVERS_STATE.with_borrow_mut(|st| {
                        st.status_seq = st.status_seq.wrapping_add(1);
                        let probe_gen = st.status_seq;
                        st.statuses.insert(
                            target_id.clone(),
                            RowStatus {
                                probe_gen,
                                kind: "error",
                                text: sanitize_inline(&format!("地址无效：{err}"), 180),
                            },
                        );
                        sync_items(&u, st);
                    });
                    return;
                }
            };

            let Some(slot) = StatusSlot::acquire() else {
                u.set_servers_error("检测任务较多，请稍后再试".into());
                return;
            };
            let (probe_gen, captured_list_gen) = SERVERS_STATE.with_borrow_mut(|st| {
                st.status_seq = st.status_seq.wrapping_add(1);
                let probe_gen = st.status_seq;
                let list_gen = st.list_gen;
                st.statuses.insert(
                    target_id.clone(),
                    RowStatus {
                        probe_gen,
                        kind: "testing",
                        text: "检测中…".to_string(),
                    },
                );
                sync_items(&u, st);
                (probe_gen, list_gen)
            });

            let weak = u.as_weak();
            let error_id = target_id.clone();
            let spawned = std::thread::Builder::new().name("glaze-server-status".into()).spawn(move || {
                let _slot = slot;
                let res = run_status(&parsed);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    if !u.get_show_servers() {
                        return;
                    }
                    SERVERS_STATE.with_borrow_mut(|st| {
                        if st.list_gen != captured_list_gen {
                            return;
                        }
                        if !st.entries.iter().any(|e| e.id == target_id) {
                            return;
                        }
                        let is_current = st
                            .statuses
                            .get(&target_id)
                            .is_some_and(|s| s.probe_gen == probe_gen);
                        if !is_current {
                            return;
                        }
                        let (kind, text) = match res {
                            Ok(summary) => {
                                let cleaned = sanitize_inline(&summary, 200);
                                let text = if cleaned.is_empty() {
                                    "在线".to_string()
                                } else {
                                    cleaned
                                };
                                ("online", text)
                            }
                            Err(err) => {
                                let cleaned = sanitize_inline(&err, 200);
                                let text = if cleaned.is_empty() {
                                    "状态查询失败".to_string()
                                } else {
                                    cleaned
                                };
                                ("error", text)
                            }
                        };
                        st.statuses.insert(
                            target_id.clone(),
                            RowStatus {
                                probe_gen,
                                kind,
                                text,
                            },
                        );
                        sync_items(&u, st);
                    });
                });
            });
            if let Err(err) = spawned {
                SERVERS_STATE.with_borrow_mut(|st| {
                    st.statuses.insert(error_id, RowStatus {
                        probe_gen, kind: "error", text: sanitize_inline(&format!("无法启动检测：{err}"), 180),
                    });
                    sync_items(&u, st);
                });
            }
        });
    }

    // 准备直连启动：冻结当前 root/version，校验地址、版本支持与忙态，等待显式确认
    {
        let u = ui.as_weak();
        ui.on_servers_prepare_launch(move |id| {
            let Some(u) = u.upgrade() else { return };
            let target_id = id.to_string();
            u.set_servers_error(SharedString::default());
            u.set_servers_status(SharedString::default());

            let entry = SERVERS_STATE.with_borrow_mut(|st| {
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                st.entries
                    .iter()
                    .find(|e| e.id == target_id)
                    .map(clone_entry)
            });
            let Some(entry) = entry else {
                clear_confirm_ui(&u);
                SERVERS_STATE.with_borrow(|st| sync_items(&u, st));
                u.set_servers_error(SharedString::from("未找到该服务器条目，请刷新列表"));
                return;
            };

            let root_path = paths::game_dir();
            let root_str = root_path.to_string_lossy().into_owned();
            let version = u.get_sel_name().to_string();

            u.set_servers_confirm_open(true);
            u.set_servers_confirm_name(SharedString::from(sanitize_inline(&entry.name, 120)));
            u.set_servers_confirm_address(SharedString::from(sanitize_inline(&entry.address, 200)));
            u.set_servers_confirm_root(SharedString::from(sanitize_inline(&root_str, 400)));
            u.set_servers_confirm_version(SharedString::from(sanitize_inline(&version, 160)));

            let proof = if let Some(msg) = launch_busy_reason(&u, &root_path, &version) {
                Err(msg)
            } else if version.trim().is_empty() {
                Err("请先在主页左侧选择一个游戏实例".to_string())
            } else if let Err(err) = run_parse_address(&entry.address) {
                Err(format!("服务器地址无效：{err}"))
            } else {
                run_resolve_support(&root_path, &version)
            };
            let proof = match proof {
                Ok(proof) => proof,
                Err(err_msg) => {
                    u.set_servers_confirm_ready(false);
                    u.set_servers_confirm_error(SharedString::from(sanitize_inline(&err_msg, 300)));
                    SERVERS_STATE.with_borrow(|st| sync_items(&u, st));
                    return;
                }
            };

            SERVERS_STATE.with_borrow_mut(|st| {
                let confirm_gen = st.confirm_gen;
                st.pending = Some(PendingConfirm {
                    confirm_gen,
                    server_id: entry.id.clone(),
                    address: entry.address.clone(),
                    root: root_str,
                    root_path,
                    version,
                    proof,
                    ready: true,
                    consumed: false,
                });
                sync_items(&u, st);
            });
            u.set_servers_confirm_error(SharedString::default());
            u.set_servers_confirm_ready(true);
        });
    }

    // 取消确认：清除待确认上下文，不调用 server-launch
    {
        let u = ui.as_weak();
        ui.on_servers_cancel_confirm(move || {
            let Some(u) = u.upgrade() else { return };
            SERVERS_STATE.with_borrow_mut(|st| {
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                sync_items(&u, st);
            });
            clear_confirm_ui(&u);
        });
    }

    // 当前实例或游戏目录变更时：若待确认上下文不再一致，立即作废确认
    {
        let u = ui.as_weak();
        ui.on_servers_context_changed(move || {
            let Some(u) = u.upgrade() else { return };
            let cur_sel = u.get_sel_name().to_string();
            let cur_root_path = paths::game_dir();
            let cur_game_path = u.get_game_path().to_string();

            let invalidated = SERVERS_STATE.with_borrow_mut(|st| {
                let Some(pending) = st.pending.as_ref() else {
                    return false;
                };
                let still_matches = pending.version == cur_sel
                    && path_eq(&cur_root_path, &pending.root_path)
                    && (cur_game_path.is_empty()
                        || path_eq(Path::new(&cur_game_path), &pending.root_path));
                if still_matches {
                    return false;
                }
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                sync_items(&u, st);
                true
            });

            if invalidated && u.get_servers_confirm_open() {
                u.set_servers_confirm_ready(false);
                u.set_servers_confirm_error(SharedString::from(
                    "当前实例或游戏目录已变更，旧确认已失效，请重新选择并确认直连启动",
                ));
            }
        });
    }

    // 显式确认直连启动：防重复、重核上下文与忙态、仅调用一次 server-launch(address, root, version)
    {
        let u = ui.as_weak();
        ui.on_servers_confirm_launch(move || {
            let Some(u) = u.upgrade() else { return };

            let taken = SERVERS_STATE.with_borrow_mut(|st| {
                if st.dispatch_lock {
                    return Err(None);
                }
                let Some(mut pending) = st.pending.take() else {
                    return Err(Some("直连确认已失效或已提交，请重新选择服务器并确认"));
                };
                if pending.consumed || !pending.ready || pending.confirm_gen != st.confirm_gen {
                    st.confirm_gen = st.confirm_gen.wrapping_add(1);
                    return Err(Some("直连确认已过期，请重新选择服务器并确认"));
                }
                let still_in_list = st
                    .entries
                    .iter()
                    .any(|e| e.id == pending.server_id && e.address == pending.address);
                if !still_in_list {
                    st.confirm_gen = st.confirm_gen.wrapping_add(1);
                    return Err(Some("所选服务器已不在收藏列表中，请重新确认"));
                }
                pending.consumed = true;
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.dispatch_lock = true;
                Ok(pending)
            });

            let pending = match taken {
                Ok(p) => p,
                Err(Some(msg)) => {
                    u.set_servers_confirm_ready(false);
                    if u.get_servers_confirm_open() {
                        u.set_servers_confirm_error(SharedString::from(msg));
                    }
                    SERVERS_STATE.with_borrow(|st| sync_items(&u, st));
                    return;
                }
                Err(None) => return,
            };

            let cur_root_path = paths::game_dir();
            let cur_root_str = cur_root_path.to_string_lossy().into_owned();
            let cur_version = u.get_sel_name().to_string();
            let cur_game_path = u.get_game_path().to_string();

            let context_ok = !cur_version.trim().is_empty()
                && cur_version == pending.version
                && path_eq(&cur_root_path, &pending.root_path)
                && cur_root_str == pending.root
                && (cur_game_path.is_empty()
                    || path_eq(Path::new(&cur_game_path), &pending.root_path));

            let reject_reason = if !context_ok {
                Some("当前实例或游戏目录已变化，已取消本次直连，请重新确认".to_string())
            } else if let Some(msg) = launch_busy_reason(&u, &cur_root_path, &cur_version) {
                Some(msg)
            } else if let Err(err) = run_parse_address(&pending.address) {
                Some(format!("服务器地址无效：{err}"))
            } else {
                run_verify_support(&cur_root_path, &cur_version, &pending.proof).err()
            };

            if let Some(reason) = reject_reason {
                SERVERS_STATE.with_borrow_mut(|st| {
                    st.dispatch_lock = false;
                    sync_items(&u, st);
                });
                u.set_servers_confirm_ready(false);
                if u.get_servers_confirm_open() {
                    u.set_servers_confirm_error(SharedString::from(sanitize_inline(&reason, 300)));
                } else {
                    u.set_servers_error(SharedString::from(sanitize_inline(&reason, 300)));
                }
                return;
            }

            SERVERS_STATE.with_borrow_mut(|st| {
                st.list_gen = st.list_gen.wrapping_add(1);
                sync_items(&u, st);
            });
            clear_confirm_ui(&u);
            u.set_show_servers(false);

            match pending.proof {
                ConfirmProof::Real(proof) => DISPATCH_PROOF.with_borrow_mut(|slot| {
                    *slot = Some(DispatchProof {
                        address: pending.address.clone(), root: pending.root.clone(), version: pending.version.clone(), proof,
                    });
                }),
                #[cfg(test)]
                ConfirmProof::Fake => {}
            }
            u.invoke_server_launch(
                SharedString::from(pending.address.as_str()),
                SharedString::from(pending.root.as_str()),
                SharedString::from(pending.version.as_str()),
            );
            DISPATCH_PROOF.with_borrow_mut(|slot| { *slot = None; });

            SERVERS_STATE.with_borrow_mut(|st| {
                st.dispatch_lock = false;
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model as _;
    use std::sync::mpsc;
    use std::time::Instant;

    struct TestServersHookGuard;

    impl Drop for TestServersHookGuard {
        fn drop(&mut self) {
            *TEST_SERVERS_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = None;
            SERVERS_STATE.with_borrow_mut(|st| {
                *st = ServersUiState::new();
            });
        }
    }

    fn set_test_servers_hook(hook: Option<TestServersHooks>) {
        *TEST_SERVERS_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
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

    fn pump_event_loop(duration: Duration) {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, duration, move || {
            let _ = slint::quit_event_loop();
        });
        slint::run_event_loop_until_quit().unwrap();
    }

    fn find_row(ui: &AppWindow, id: &str) -> Option<ServerItem> {
        let model = ui.get_servers_items();
        (0..model.row_count())
            .filter_map(|idx| model.row_data(idx))
            .find(|row| row.id.as_str() == id)
    }

    fn dummy_state(root: PathBuf) -> Rc<RefCell<AppState>> {
        Rc::new(RefCell::new(AppState {
            root,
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
        }))
    }

    #[test]
    fn sanitize_inline_strips_control_chars_and_bounds_length() {
        assert_eq!(
            sanitize_inline("  Hello\r\n\tWorld\x07!  ", 64),
            "Hello World!"
        );
        assert_eq!(sanitize_inline("abcdef", 4), "abcd…");
    }

    #[test]
    fn status_worker_slots_are_bounded_and_released() {
        let slots: Vec<_> = (0..MAX_STATUS_WORKERS).map(|_| StatusSlot::acquire().unwrap()).collect();
        assert!(StatusSlot::acquire().is_none());
        drop(slots);
        assert!(StatusSlot::acquire().is_some());
    }

    #[test]
    #[ignore = "G14 isolated Slint servers callback integration"]
    fn servers_callbacks() {
        let _guard = TestServersHookGuard;
        let temp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("project directory")
            .join("Temp");
        let root = temp_base.join(format!("g14-ui-{}", uuid::Uuid::new_v4()));
        let launcher_dir = root.join("launcher");
        let root_a = root.join("root-a");
        let root_b = root.join("root-b");
        std::fs::create_dir_all(&launcher_dir).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();

        std::env::set_var("GLAZE_ROOT", &launcher_dir);
        let _ = paths::init();
        assert!(
            paths::root().starts_with(&temp_base),
            "测试不得读写真实启动器根目录：{:?}",
            paths::root()
        );
        let root_a_str = root_a.to_string_lossy().into_owned();
        let root_b_str = root_b.to_string_lossy().into_owned();
        paths::set_game_root(&root_a_str);

        let store: Arc<Mutex<Vec<ServerEntry>>> = Arc::new(Mutex::new(vec![ServerEntry {
            id: "bad-stored".into(),
            name: "BrokenEntry".into(),
            address: "bad://invalid-uri".into(),
        }]));
        let next_id: Arc<AtomicU64> = Arc::new(AtomicU64::new(1));
        let status_calls: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        let alpha_probe_count: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        let (stale_tx, stale_rx) = mpsc::channel::<()>();
        let stale_rx = Arc::new(Mutex::new(Some(stale_rx)));
        let (stale_started_tx, stale_started_rx) = mpsc::channel::<()>();
        let stale_started_tx = Arc::new(Mutex::new(Some(stale_started_tx)));
        let (stale_done_tx, stale_done_rx) = mpsc::channel::<()>();
        let stale_done_tx = Arc::new(Mutex::new(Some(stale_done_tx)));

        type ParseHook = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
        let parse_fn: ParseHook =
            Arc::new(|raw: &str| {
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || trimmed.contains("://")
                    || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    return Err("非法服务器地址".to_string());
                }
                Ok(trimmed.to_string())
            });

        let store_list = Arc::clone(&store);
        let store_save = Arc::clone(&store);
        let store_remove = Arc::clone(&store);
        let parse_save = Arc::clone(&parse_fn);
        let next_id_save = Arc::clone(&next_id);
        let status_calls_hook = Arc::clone(&status_calls);
        let alpha_probe_hook = Arc::clone(&alpha_probe_count);
        let stale_rx_hook = Arc::clone(&stale_rx);
        let stale_started_hook = Arc::clone(&stale_started_tx);
        let stale_done_hook = Arc::clone(&stale_done_tx);

        set_test_servers_hook(Some(TestServersHooks {
            parse_address: parse_fn,
            list: Arc::new(move || {
                Ok(store_list
                    .lock()
                    .unwrap()
                    .iter()
                    .map(clone_entry)
                    .collect())
            }),
            save: Arc::new(move |name, address| {
                let name = name.trim();
                if name.is_empty() {
                    return Err("服务器名称不能为空".to_string());
                }
                let canonical = (parse_save)(address)?;
                let seq = next_id_save.fetch_add(1, Ordering::SeqCst);
                let entry = ServerEntry {
                    id: format!("srv-{seq}"),
                    name: name.to_string(),
                    address: canonical,
                };
                store_save.lock().unwrap().push(clone_entry(&entry));
                Ok(entry)
            }),
            remove: Arc::new(move |id| {
                let mut g = store_remove.lock().unwrap();
                let before = g.len();
                g.retain(|e| e.id != id);
                if g.len() == before {
                    return Err("条目不存在".to_string());
                }
                Ok(())
            }),
            status: Arc::new(move |addr| {
                status_calls_hook.fetch_add(1, Ordering::SeqCst);
                if addr == "alpha.example.test:25565" {
                    let n = alpha_probe_hook.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        if let Some(tx) = stale_started_hook.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = stale_rx_hook.lock().unwrap().take() {
                            let _ = rx.recv_timeout(Duration::from_secs(5));
                        }
                        if let Some(tx) = stale_done_hook.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        return Ok("STALE-OLD-RESULT".to_string());
                    }
                    return Ok("在线 12/20 · Newer".to_string());
                }
                if addr == "beta.example.test" {
                    return Err("连接超时".to_string());
                }
                Err("未知测试地址".to_string())
            }),
            validate_support: Arc::new(|_root, version| {
                if version == "1.20.1" || version == "1.21.4" {
                    Ok(())
                } else {
                    Err("当前版本不支持启动器直连（仅支持已确认的稳定版）".to_string())
                }
            }),
        }));

        let ui = AppWindow::new().unwrap();
        let launch_calls: Arc<Mutex<Vec<(String, String, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        {
            let recorded = Arc::clone(&launch_calls);
            ui.on_server_launch(move |addr, gr, ver| {
                recorded
                    .lock()
                    .unwrap()
                    .push((addr.to_string(), gr.to_string(), ver.to_string()));
            });
        }
        bind(&ui, dummy_state(launcher_dir));

        ui.set_game_path(SharedString::from(root_a_str.as_str()));
        ui.set_sel_name(SharedString::from("1.20.1"));

        // ===== 1. 打开弹窗仅加载列表，不后台自动测状态 =====
        ui.invoke_open_servers();
        assert!(ui.get_show_servers());
        assert_eq!(ui.get_servers_items().row_count(), 1);
        assert_eq!(status_calls.load(Ordering::SeqCst), 0);

        // ===== 2. 添加收藏：非法地址拒绝；合法地址保存且不自动测状态 =====
        ui.set_servers_new_name("Invalid".into());
        ui.set_servers_new_address("http://evil.invalid".into());
        ui.invoke_servers_add("Invalid".into(), "http://evil.invalid".into());
        assert!(!ui.get_servers_error().is_empty());
        assert_eq!(ui.get_servers_items().row_count(), 1);

        ui.invoke_servers_add("Alpha".into(), "alpha.example.test:25565".into());
        assert!(ui.get_servers_error().is_empty());
        assert!(ui.get_servers_new_name().is_empty());
        assert!(ui.get_servers_new_address().is_empty());
        assert_eq!(ui.get_servers_items().row_count(), 2);

        ui.invoke_servers_add("Beta".into(), "beta.example.test".into());
        assert!(ui.get_servers_error().is_empty());
        assert_eq!(ui.get_servers_items().row_count(), 3);
        assert_eq!(status_calls.load(Ordering::SeqCst), 0);

        // ===== 3. 手动测状态：异步代次阻止旧结果覆写新结果 + 错误展示 =====
        ui.invoke_servers_test_status("srv-1".into());
        let first_row = find_row(&ui, "srv-1").expect("alpha row");
        assert_eq!(first_row.status_kind.as_str(), "testing");
        stale_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first probe should start");

        // 发起第二次新代次测状态，先返回新结果
        ui.invoke_servers_test_status("srv-1".into());
        wait_until(
            &ui,
            |u| {
                find_row(u, "srv-1")
                    .is_some_and(|r| r.status_kind.as_str() == "online" && r.status_text.as_str() == "在线 12/20 · Newer")
            },
            Duration::from_secs(5),
            "新代次状态检测未写回 UI",
        );

        // 释放阻塞中的旧代次请求，验证旧结果不会覆盖新结果
        let _ = stale_tx.send(());
        stale_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale probe should finish");
        pump_event_loop(Duration::from_millis(120));
        let after_stale = find_row(&ui, "srv-1").expect("alpha row after stale");
        assert_eq!(after_stale.status_kind.as_str(), "online");
        assert_eq!(after_stale.status_text.as_str(), "在线 12/20 · Newer");

        // 测状态返回错误
        ui.invoke_servers_test_status("srv-2".into());
        wait_until(
            &ui,
            |u| {
                find_row(u, "srv-2")
                    .is_some_and(|r| r.status_kind.as_str() == "error" && r.status_text.as_str().contains("连接超时"))
            },
            Duration::from_secs(5),
            "状态错误未展示到列表行",
        );

        // ===== 4. 无效地址拒绝直连，确认不触发 server-launch =====
        ui.invoke_servers_prepare_launch("bad-stored".into());
        assert!(ui.get_servers_confirm_open());
        assert!(!ui.get_servers_confirm_ready());
        assert!(ui.get_servers_confirm_error().as_str().contains("地址无效"));
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // ===== 5. 不支持版本拒绝直连 =====
        ui.set_sel_name("25w15a".into());
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_open());
        assert!(!ui.get_servers_confirm_ready());
        assert!(ui.get_servers_confirm_error().as_str().contains("不支持"));
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // ===== 6. 未选择实例拒绝直连 =====
        ui.set_sel_name("".into());
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(!ui.get_servers_confirm_ready());
        assert!(!ui.get_servers_confirm_error().is_empty());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // ===== 7. 取消确认不发启动回调 =====
        ui.set_sel_name("1.20.1".into());
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_open());
        assert!(ui.get_servers_confirm_ready());
        assert_eq!(ui.get_servers_confirm_name().as_str(), "Alpha");
        assert_eq!(
            ui.get_servers_confirm_address().as_str(),
            "alpha.example.test:25565"
        );
        assert_eq!(ui.get_servers_confirm_version().as_str(), "1.20.1");
        assert_eq!(ui.get_servers_confirm_root().as_str(), root_a_str.as_str());
        assert!(launch_calls.lock().unwrap().is_empty());

        ui.invoke_servers_cancel_confirm();
        assert!(!ui.get_servers_confirm_open());
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // 同步上下文回调即便当前标签相同也必须作废确认（重扫或同名替换）。
        ui.set_sel_name("1.20.1".into());
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_ready());
        on_context_changed(&ui);
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());

        // ===== 8. 上下文过期（切版本 / ABA 回切 / 切游戏目录）拒绝启动 =====
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_ready());
        ui.set_sel_name("1.21.4".into());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());
        assert!(!ui.get_servers_confirm_error().is_empty());

        // ABA：切到另一版本触发上下文变更后再切回原版本，旧确认依然失效
        ui.set_sel_name("1.20.1".into());
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_ready());
        ui.set_sel_name("1.21.4".into());
        ui.invoke_servers_context_changed();
        assert!(!ui.get_servers_confirm_ready());
        ui.set_sel_name("1.20.1".into());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        ui.set_sel_name("1.21.4".into());
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_ready());
        paths::set_game_root(&root_b_str);
        ui.set_game_path(SharedString::from(root_b_str.as_str()));
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());
        assert!(!ui.get_servers_confirm_error().is_empty());

        paths::set_game_root(&root_a_str);
        ui.set_game_path(SharedString::from(root_a_str.as_str()));
        ui.set_sel_name("1.20.1".into());

        // ===== 9. 既有 busy / launching / game-running 拒绝直连 =====
        ui.set_launching(true);
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        ui.set_launching(false);

        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_ready());
        ui.set_game_running(true);
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());
        ui.set_game_running(false);

        ui.set_del_busy(true);
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        ui.set_del_busy(false);

        // ===== 10. 移除收藏作废对应确认 =====
        ui.invoke_servers_prepare_launch("srv-2".into());
        assert!(ui.get_servers_confirm_ready());
        ui.invoke_servers_remove("srv-2".into());
        assert!(find_row(&ui, "srv-2").is_none());
        assert!(!ui.get_servers_confirm_open());
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // ===== 11. 显式确认仅触发一次正确三参数，重复确认防重复 =====
        ui.invoke_servers_prepare_launch("srv-1".into());
        assert!(ui.get_servers_confirm_open());
        assert!(ui.get_servers_confirm_ready());
        assert!(ui.get_servers_confirm_error().is_empty());

        ui.invoke_servers_confirm_launch();
        ui.invoke_servers_confirm_launch();

        let calls = launch_calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(
                "alpha.example.test:25565".to_string(),
                root_a_str.clone(),
                "1.20.1".to_string()
            )]
        );
        assert!(!ui.get_show_servers());
        assert!(!ui.get_servers_confirm_open());

        // 根 shell 的真实二次校验不使用上述假启动回调。只测试应当拒绝的合成目标，
        // 不启动 Minecraft，也不连接服务器。
        crate::ui::shell::bind(&ui, dummy_state(root.join("launcher")));
        ui.set_launching(false);
        ui.set_game_running(false);
        for (address, expected_root, version) in [
            ("alpha.example.test:25565", root_b_str.as_str(), "1.20.1"),
            ("alpha.example.test:25565", root_a_str.as_str(), "1.21.4"),
            ("http://invalid.test", root_a_str.as_str(), "1.20.1"),
            ("alpha.example.test:25565", root_a_str.as_str(), "1.20.1"),
        ] {
            // 最后一项选择目录不含稳定版证据；真实核心必须拒绝。
            ui.set_show_toast(false);
            ui.invoke_server_launch(address.into(), expected_root.into(), version.into());
            assert!(!ui.get_launching() && !ui.get_game_running());
            assert!(ui.get_show_toast(), "无效或过期直连必须给出错误");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
