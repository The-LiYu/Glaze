//! 服务器列表与直连弹窗（G14）
//!
//! 只读当前所选实例实际游戏目录的 `servers.dat`，支持手动状态查询与直连：
//! - 仅在用户点击「测状态」时在后台线程发起单次手动查询，不后台扫描，
//!   通过单调代次阻止旧异步结果覆写新结果或已切换的实例列表；
//! - 切换实例 / 游戏目录 / 版本隔离时立即刷新当前实例列表并作废旧确认；
//! - 直连启动前冻结当前 `paths::game_dir()`、`sel-name` 与隔离开关，校验地址、
//!   版本支持与互斥忙态，并明确展示目标服务器与当前实例等待用户显式确认；
//! - 确认瞬间再次核验上下文一致、目标仍存在、无忙态/运行中冲突、且未重复提交，
//!   通过后仅调用一次冻结回调 `AppWindow::invoke_server_launch(address, root, version)`，
//!   由根模块完成二次核验并复用 G13 启动路径。

use crate::mc::install::servers::{self as backend, ServerAddress, ServerEntry, SupportProof};
use crate::prelude::*;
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
    isolated: bool,
    proof: ConfirmProof,
    ready: bool,
    consumed: bool,
}

#[derive(Clone)]
struct ServerRowData {
    id: String,
    name: String,
    address: String,
    icon_png: Option<Vec<u8>>,
    icon: Option<slint::Image>,
}

#[derive(Clone, PartialEq, Eq)]
struct ServerContext {
    root_path: PathBuf,
    version: String,
    isolated: bool,
}

struct LoadedContext {
    root_path: PathBuf,
    version: String,
    isolated: bool,
}

struct ServersUiState {
    rows: Vec<ServerRowData>,
    statuses: BTreeMap<String, RowStatus>,
    status_seq: u64,
    list_gen: u64,
    confirm_gen: u64,
    pending: Option<PendingConfirm>,
    dispatch_lock: bool,
    loaded_context: Option<LoadedContext>,
}

impl ServersUiState {
    const fn new() -> Self {
        Self {
            rows: Vec::new(),
            statuses: BTreeMap::new(),
            status_seq: 0,
            list_gen: 0,
            confirm_gen: 0,
            pending: None,
            dispatch_lock: false,
            loaded_context: None,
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
    if !version.is_empty() && crate::ui::version::edit::is_deleting(game_root, version) {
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

fn instance_servers_dir_at(
    root_path: &Path,
    version: &str,
    isolated: bool,
) -> Result<PathBuf, String> {
    if version.trim().is_empty() {
        return Err("请先在主页左侧选择一个游戏实例".into());
    }
    if version.trim() != version {
        return Err("实例名称无效".into());
    }
    mc::install::validate_name(version).map_err(|e| format!("实例名称无效：{e}"))?;
    Ok(paths::instance_dir_at(root_path, version, isolated))
}

fn current_context(u: &AppWindow) -> ServerContext {
    let root_path = paths::game_dir();
    let version = u.get_sel_name().to_string();
    let isolated = instance::effective(&settings::Settings::load(), &version).version_isolation;
    ServerContext {
        root_path,
        version,
        isolated,
    }
}

fn load_entries(ctx: &ServerContext) -> Result<Vec<ServerEntry>, String> {
    if ctx.version.trim().is_empty() {
        return Ok(Vec::new());
    }
    let dir = instance_servers_dir_at(&ctx.root_path, &ctx.version, ctx.isolated)?;
    backend::read_servers_dat(&dir)
}

const MAX_SERVER_ICON_BYTES: usize = 256 * 1024;
const MAX_SERVER_ICON_DIMENSION: u32 = 256;
const MAX_SERVER_ICON_ALLOC_BYTES: u64 = 4 * 1024 * 1024;

fn decode_icon(png: &[u8]) -> Option<slint::Image> {
    let rgba = crate::skin::decode_image_bounded(
        png,
        Some(image::ImageFormat::Png),
        MAX_SERVER_ICON_BYTES,
        MAX_SERVER_ICON_DIMENSION,
        MAX_SERVER_ICON_ALLOC_BYTES,
    )?
    .to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0
        || height == 0
        || width > MAX_SERVER_ICON_DIMENSION
        || height > MAX_SERVER_ICON_DIMENSION
    {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.as_raw().len() != expected {
        return None;
    }
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(rgba.as_raw());
    Some(slint::Image::from_rgba8(buffer))
}

fn build_rows(entries: Vec<ServerEntry>, previous: &[ServerRowData]) -> Vec<ServerRowData> {
    entries
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| {
            let address = entry.address;
            let id = format!("srv-{idx}-{address}");
            let icon_png = entry.icon;
            let icon = match icon_png.as_deref() {
                Some(png) => previous
                    .iter()
                    .find(|row| row.icon_png.as_deref() == Some(png))
                    .and_then(|row| row.icon.clone())
                    .or_else(|| decode_icon(png)),
                None => None,
            };
            ServerRowData {
                id,
                name: entry.name,
                address,
                icon_png,
                icon,
            }
        })
        .collect()
}

fn sync_items(u: &AppWindow, state: &ServersUiState) {
    let selected_id = state.pending.as_ref().map(|p| p.server_id.as_str());
    let rows: Vec<ServerItem> = state
        .rows
        .iter()
        .map(|row| {
            let status = state.statuses.get(&row.id);
            let status_kind = status.map_or("idle", |s| s.kind);
            let status_text = status.map_or("", |s| s.text.as_str());
            let icon = row.icon.clone();
            ServerItem {
                id: SharedString::from(row.id.as_str()),
                name: SharedString::from(sanitize_inline(&row.name, 120)),
                address: SharedString::from(sanitize_inline(&row.address, 200)),
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
                status_kind: SharedString::from(status_kind),
                status_text: SharedString::from(status_text),
                testing: status_kind == "testing",
                selected: selected_id == Some(row.id.as_str()),
            }
        })
        .collect();
    u.set_servers_items(ModelRc::new(VecModel::from(rows)));
}

fn reload_rows(u: &AppWindow, clear_statuses: bool) {
    let ctx = current_context(u);
    let loaded_ctx = LoadedContext {
        root_path: ctx.root_path.clone(),
        version: ctx.version.clone(),
        isolated: ctx.isolated,
    };
    match load_entries(&ctx) {
        Ok(list) => {
            SERVERS_STATE.with_borrow_mut(|st| {
                st.list_gen = st.list_gen.wrapping_add(1);
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                let rows = build_rows(list, &st.rows);
                st.rows = rows;
                st.loaded_context = Some(loaded_ctx);
                if clear_statuses {
                    st.statuses.clear();
                } else {
                    let rows = &st.rows;
                    st.statuses.retain(|k, v| {
                        rows.iter().any(|r| r.id == *k) && v.kind != "testing"
                    });
                }
                sync_items(u, st);
            });
            u.set_servers_error(SharedString::default());
        }
        Err(err) => {
            SERVERS_STATE.with_borrow_mut(|st| {
                st.list_gen = st.list_gen.wrapping_add(1);
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                st.rows.clear();
                st.statuses.clear();
                st.loaded_context = Some(loaded_ctx);
                sync_items(u, st);
            });
            u.set_servers_status(SharedString::default());
            u.set_servers_error(SharedString::from(sanitize_inline(
                &format!("读取当前实例 servers.dat 失败：{err}"),
                280,
            )));
        }
    }
}

fn reload_list(u: &AppWindow, clear_statuses: bool) {
    reload_rows(u, clear_statuses);
    clear_confirm_ui(u);
}

fn loaded_context_matches(ctx: &ServerContext, st: &ServersUiState) -> bool {
    st.loaded_context.as_ref().is_some_and(|loaded| {
        loaded.version == ctx.version
            && loaded.isolated == ctx.isolated
            && path_eq(&loaded.root_path, &ctx.root_path)
    })
}

/// 发起测状态或直连请求前确认列表仍对应当前上下文；不一致则刷新并返回 false 防串。
fn ensure_loaded_context(u: &AppWindow) -> bool {
    let ctx = current_context(u);
    if SERVERS_STATE.with_borrow(|st| loaded_context_matches(&ctx, st)) {
        return true;
    }
    u.set_servers_status(SharedString::default());
    reload_list(u, true);
    u.set_servers_error(SharedString::from(
        "实例或目录已变化，已刷新服务器列表，请重新操作",
    ));
    false
}

fn reload_if_context_changed(u: &AppWindow) {
    if !u.get_show_servers() {
        return;
    }
    let ctx = current_context(u);
    let changed = SERVERS_STATE.with_borrow(|st| !loaded_context_matches(&ctx, st));
    if changed {
        u.set_servers_status(SharedString::default());
        reload_rows(u, true);
    }
}

/// 同步通知实例或目录上下文变化（重扫、切换目录、隔离设置变化）。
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
    reload_if_context_changed(u);
}

pub(crate) fn bind(ui: &AppWindow, _state: Rc<RefCell<AppState>>) {
    // 打开弹窗：只加载当前实例的 servers.dat，不自动发起任何网络状态检测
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

    // 手动刷新当前实例 servers.dat
    {
        let u = ui.as_weak();
        ui.on_servers_refresh(move || {
            let Some(u) = u.upgrade() else { return };
            u.set_servers_status(SharedString::default());
            reload_list(&u, false);
        });
    }

    // 手动测状态：后台执行 + 异步代次防旧结果覆盖
    {
        let u = ui.as_weak();
        ui.on_servers_test_status(move |id| {
            let Some(u) = u.upgrade() else { return };
            let target_id = id.to_string();
            u.set_servers_error(SharedString::default());
            if !ensure_loaded_context(&u) {
                return;
            }

            let entry = SERVERS_STATE.with_borrow(|st| {
                st.rows
                    .iter()
                    .find(|row| row.id == target_id)
                    .map(|row| row.address.clone())
            });
            let Some(address) = entry else {
                u.set_servers_error(SharedString::from("未找到该服务器条目，请刷新列表"));
                return;
            };

            let parsed = match run_parse_address(&address) {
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
                        if !st.rows.iter().any(|row| row.id == target_id) {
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
            if !ensure_loaded_context(&u) {
                return;
            }

            let entry = SERVERS_STATE.with_borrow_mut(|st| {
                st.confirm_gen = st.confirm_gen.wrapping_add(1);
                st.pending = None;
                st.dispatch_lock = false;
                st.rows
                    .iter()
                    .find(|row| row.id == target_id)
                    .map(|row| (row.id.clone(), row.name.clone(), row.address.clone()))
            });
            let Some((entry_id, entry_name, entry_address)) = entry else {
                clear_confirm_ui(&u);
                SERVERS_STATE.with_borrow(|st| sync_items(&u, st));
                u.set_servers_error(SharedString::from("未找到该服务器条目，请刷新列表"));
                return;
            };

            let ctx = current_context(&u);
            let root_path = ctx.root_path;
            let root_str = root_path.to_string_lossy().into_owned();
            let version = ctx.version;
            let isolated = ctx.isolated;

            u.set_servers_confirm_open(true);
            u.set_servers_confirm_name(SharedString::from(sanitize_inline(&entry_name, 120)));
            u.set_servers_confirm_address(SharedString::from(sanitize_inline(&entry_address, 200)));
            u.set_servers_confirm_root(SharedString::from(sanitize_inline(&root_str, 400)));
            u.set_servers_confirm_version(SharedString::from(sanitize_inline(&version, 160)));

            let proof = if let Some(msg) = launch_busy_reason(&u, &root_path, &version) {
                Err(msg)
            } else if version.trim().is_empty() {
                Err("请先在主页左侧选择一个游戏实例".to_string())
            } else if let Err(err) = run_parse_address(&entry_address) {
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
                    server_id: entry_id,
                    address: entry_address,
                    root: root_str,
                    root_path,
                    version,
                    isolated,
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
            let ctx = current_context(&u);
            let cur_game_path = u.get_game_path().to_string();

            let invalidated = SERVERS_STATE.with_borrow_mut(|st| {
                let Some(pending) = st.pending.as_ref() else {
                    return false;
                };
                let still_matches = pending.version == ctx.version
                    && path_eq(&ctx.root_path, &pending.root_path)
                    && pending.isolated == ctx.isolated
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
            reload_if_context_changed(&u);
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
                    .rows
                    .iter()
                    .any(|row| row.id == pending.server_id && row.address == pending.address);
                if !still_in_list {
                    st.confirm_gen = st.confirm_gen.wrapping_add(1);
                    return Err(Some("所选服务器已不在当前实例列表中，请重新确认"));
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

            let cur_ctx = current_context(&u);
            let cur_root_path = cur_ctx.root_path;
            let cur_root_str = cur_root_path.to_string_lossy().into_owned();
            let cur_version = cur_ctx.version;
            let cur_game_path = u.get_game_path().to_string();

            let context_ok = !cur_version.trim().is_empty()
                && cur_version == pending.version
                && cur_ctx.isolated == pending.isolated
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
            DISPATCH_PROOF.with_borrow_mut(|slot| {
                *slot = None;
            });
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

    fn row_id_by_address(ui: &AppWindow, address: &str) -> Option<String> {
        let model = ui.get_servers_items();
        (0..model.row_count())
            .filter_map(|idx| model.row_data(idx))
            .find(|row| row.address.as_str() == address)
            .map(|row| row.id.to_string())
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

    fn push_ui_nbt_str(out: &mut Vec<u8>, s: &str) {
        let bytes = s.as_bytes();
        out.extend_from_slice(
            &u16::try_from(bytes.len())
                .expect("NBT 字符串过长")
                .to_be_bytes(),
        );
        out.extend_from_slice(bytes);
    }

    fn build_ui_servers_nbt(entries: &[(&str, &str, Option<&str>, bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(10);
        push_ui_nbt_str(&mut out, "");
        out.push(9);
        push_ui_nbt_str(&mut out, "servers");
        out.push(10);
        out.extend_from_slice(&i32::try_from(entries.len()).unwrap().to_be_bytes());
        for (name, ip, icon, hidden) in entries {
            if *hidden {
                out.push(1);
                push_ui_nbt_str(&mut out, "hidden");
                out.push(1);
            }
            out.push(8);
            push_ui_nbt_str(&mut out, "name");
            push_ui_nbt_str(&mut out, name);
            out.push(8);
            push_ui_nbt_str(&mut out, "ip");
            push_ui_nbt_str(&mut out, ip);
            if let Some(icon) = icon {
                out.push(8);
                push_ui_nbt_str(&mut out, "icon");
                push_ui_nbt_str(&mut out, icon);
            }
            out.push(0);
        }
        out.push(0);
        out
    }

    fn write_instance_servers(
        game_root: &Path,
        instance: &str,
        entries: &[(&str, &str, Option<&str>, bool)],
    ) {
        let dir = game_root.join("versions").join(instance);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("servers.dat"), build_ui_servers_nbt(entries)).unwrap();
    }

    fn tiny_png() -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
                ])
                .unwrap();
        }
        out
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
    fn decode_icon_accepts_small_png_and_rejects_oversized_dimensions() {
        let img = decode_icon(&tiny_png()).expect("valid small server icon");
        assert_eq!(img.size().width, 2);
        assert_eq!(img.size().height, 2);

        let mut wide = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut wide, MAX_SERVER_ICON_DIMENSION + 1, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().unwrap();
            wr.write_image_data(&vec![0u8; (MAX_SERVER_ICON_DIMENSION as usize + 1) * 2 * 4])
                .unwrap();
        }
        assert!(decode_icon(&wide).is_none());
        assert!(decode_icon(b"not-a-png").is_none());
    }

    #[test]
    fn status_worker_slots_are_bounded_and_released() {
        let slots: Vec<_> = (0..MAX_STATUS_WORKERS).map(|_| StatusSlot::acquire().unwrap()).collect();
        assert!(StatusSlot::acquire().is_none());
        drop(slots);
        assert!(StatusSlot::acquire().is_some());
    }

    #[test]
    fn instance_servers_dir_uses_isolation_and_rejects_invalid_names() {
        let root = Path::new("game-root");
        assert_eq!(
            instance_servers_dir_at(root, "InstA", true).unwrap(),
            root.join("versions").join("InstA")
        );
        assert_eq!(
            instance_servers_dir_at(root, "InstA", false).unwrap(),
            root.to_path_buf()
        );
        assert!(instance_servers_dir_at(root, "", true).is_err());
        assert!(instance_servers_dir_at(root, "InstA ", true).is_err());
        assert!(instance_servers_dir_at(root, "../escape", true).is_err());
    }

    #[test]
    fn load_entries_follows_selected_instance_and_isolation() {
        let base = crate::util::temp_test_dir("servers-context");
        let root = base.join("game");
        write_instance_servers(
            &root,
            "InstA",
            &[("A", "a.example.test", None, false)],
        );
        write_instance_servers(
            &root,
            "InstB",
            &[("B", "b.example.test", None, false)],
        );
        std::fs::write(
            root.join("servers.dat"),
            build_ui_servers_nbt(&[("Shared", "shared.example.test", None, false)]),
        )
        .unwrap();

        let ctx = |version: &str, isolated: bool| ServerContext {
            root_path: root.clone(),
            version: version.to_string(),
            isolated,
        };
        let isolated_a = load_entries(&ctx("InstA", true)).unwrap();
        assert_eq!(isolated_a.len(), 1);
        assert_eq!(isolated_a[0].address, "a.example.test:25565");
        let isolated_b = load_entries(&ctx("InstB", true)).unwrap();
        assert_eq!(isolated_b.len(), 1);
        assert_eq!(isolated_b[0].address, "b.example.test:25565");
        let shared = load_entries(&ctx("InstA", false)).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].address, "shared.example.test:25565");
        assert!(load_entries(&ctx("Missing", true)).unwrap().is_empty());
        assert!(load_entries(&ctx("", true)).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&base);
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
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = true;
        cfg.save().unwrap();

        let png = tiny_png();
        use base64::Engine;
        let icon_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        write_instance_servers(
            &root_a,
            "InstA",
            &[
                ("Alpha", "alpha.example.test:25565", Some(icon_b64.as_str()), false),
                ("Beta", "beta.example.test", None, false),
                ("Hidden", "hidden.example.test:25565", None, true),
                ("BadAddr", "http://bad.invalid", None, false),
            ],
        );
        write_instance_servers(
            &root_a,
            "InstB",
            &[("Gamma", "gamma.example.test:25566", None, false)],
        );
        write_instance_servers(
            &root_a,
            "25w15a",
            &[("快照服", "snapshot.example.test", None, false)],
        );
        let err_dir = root_a.join("versions").join("InstErr");
        std::fs::create_dir_all(&err_dir).unwrap();
        std::fs::write(err_dir.join("servers.dat"), b"broken").unwrap();
        std::fs::create_dir_all(root_a.join("versions").join("InstMissing")).unwrap();
        write_instance_servers(
            &root_b,
            "InstA",
            &[("RootB", "rootb.example.test", None, false)],
        );

        let status_calls: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        let alpha_probe_count: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        let (stale_tx, stale_rx) = mpsc::channel::<()>();
        let stale_rx = Arc::new(Mutex::new(Some(stale_rx)));
        let (stale_started_tx, stale_started_rx) = mpsc::channel::<()>();
        let stale_started_tx = Arc::new(Mutex::new(Some(stale_started_tx)));
        let (stale_done_tx, stale_done_rx) = mpsc::channel::<()>();
        let stale_done_tx = Arc::new(Mutex::new(Some(stale_done_tx)));

        type ParseHook = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
        let parse_fn: ParseHook = Arc::new(|raw: &str| {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.contains("://")
                || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err("非法服务器地址".to_string());
            }
            Ok(trimmed.to_string())
        });

        let status_calls_hook = Arc::clone(&status_calls);
        let alpha_probe_hook = Arc::clone(&alpha_probe_count);
        let stale_rx_hook = Arc::clone(&stale_rx);
        let stale_started_hook = Arc::clone(&stale_started_tx);
        let stale_done_hook = Arc::clone(&stale_done_tx);

        set_test_servers_hook(Some(TestServersHooks {
            parse_address: parse_fn,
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
                if addr == "beta.example.test:25565" {
                    return Err("连接超时".to_string());
                }
                Err("未知测试地址".to_string())
            }),
            validate_support: Arc::new(|_root, version| {
                if version == "1.20.1" || version == "1.21.4" || version == "InstA" || version == "InstB" {
                    Ok(())
                } else {
                    Err("当前版本不支持启动器直连（仅支持已确认的稳定版）".to_string())
                }
            }),
        }));

        let ui = AppWindow::new().unwrap();
        let launch_calls: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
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
        ui.set_sel_name(SharedString::from("InstA"));

        // ===== 1. 打开弹窗只读当前实例 servers.dat，跳过 hidden/非法项，不自动测状态 =====
        ui.invoke_open_servers();
        assert!(ui.get_show_servers());
        assert_eq!(ui.get_servers_items().row_count(), 2);
        assert_eq!(status_calls.load(Ordering::SeqCst), 0);
        let alpha_id = row_id_by_address(&ui, "alpha.example.test:25565").expect("alpha row");
        let beta_id = row_id_by_address(&ui, "beta.example.test:25565").expect("beta row");
        let alpha_row = find_row(&ui, &alpha_id).expect("alpha row data");
        assert_eq!(alpha_row.name.as_str(), "Alpha");
        assert!(alpha_row.has_icon, "PNG 图标应解码显示");

        // ===== 2. 手动测状态：异步代次阻止旧结果覆写新结果 + 错误展示 =====
        ui.invoke_servers_test_status(SharedString::from(alpha_id.as_str()));
        let first_row = find_row(&ui, &alpha_id).expect("alpha row testing");
        assert_eq!(first_row.status_kind.as_str(), "testing");
        stale_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first probe should start");

        ui.invoke_servers_test_status(SharedString::from(alpha_id.as_str()));
        let alpha_wait = alpha_id.clone();
        wait_until(
            &ui,
            move |u| {
                find_row(u, &alpha_wait).is_some_and(|r| {
                    r.status_kind.as_str() == "online"
                        && r.status_text.as_str() == "在线 12/20 · Newer"
                })
            },
            Duration::from_secs(5),
            "新代次状态检测未写回 UI",
        );

        let _ = stale_tx.send(());
        stale_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stale probe should finish");
        pump_event_loop(Duration::from_millis(120));
        let after_stale = find_row(&ui, &alpha_id).expect("alpha row after stale");
        assert_eq!(after_stale.status_kind.as_str(), "online");
        assert_eq!(after_stale.status_text.as_str(), "在线 12/20 · Newer");
        assert!(after_stale.has_icon);

        ui.invoke_servers_test_status(SharedString::from(beta_id.as_str()));
        let beta_wait = beta_id.clone();
        wait_until(
            &ui,
            move |u| {
                find_row(u, &beta_wait).is_some_and(|r| {
                    r.status_kind.as_str() == "error" && r.status_text.as_str().contains("连接超时")
                })
            },
            Duration::from_secs(5),
            "状态错误未展示到列表行",
        );

        // ===== 3. 手动刷新读取磁盘最新内容，保留同一条目已测状态 =====
        write_instance_servers(
            &root_a,
            "InstA",
            &[
                ("Alpha", "alpha.example.test:25565", Some(icon_b64.as_str()), false),
                ("Beta", "beta.example.test", None, false),
                ("NewSrv", "new.example.test", None, false),
            ],
        );
        ui.invoke_servers_refresh();
        assert_eq!(ui.get_servers_items().row_count(), 3);
        assert!(row_id_by_address(&ui, "new.example.test:25565").is_some());
        assert_eq!(
            find_row(&ui, &alpha_id).map(|r| r.status_kind.to_string()),
            Some("online".to_string())
        );

        // ===== 4. 切换实例自动刷新列表并清空旧状态/旧确认 =====
        ui.set_sel_name(SharedString::from("InstA"));
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(ui.get_servers_confirm_open());
        assert!(ui.get_servers_confirm_ready());
        ui.set_sel_name(SharedString::from("InstB"));
        ui.invoke_servers_context_changed();
        assert_eq!(ui.get_servers_items().row_count(), 1);
        let gamma_id = row_id_by_address(&ui, "gamma.example.test:25566").expect("gamma row");
        let gamma_row = find_row(&ui, &gamma_id).expect("gamma row data");
        assert_eq!(gamma_row.status_text.as_str(), "", "旧实例状态不得串到新实例");
        assert!(!ui.get_servers_confirm_ready());
        assert!(!ui.get_servers_confirm_error().is_empty());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // 损坏 ≠ 缺失：损坏提示错误并清空，缺失为空且无错误
        ui.set_sel_name(SharedString::from("InstErr"));
        ui.invoke_servers_context_changed();
        assert_eq!(ui.get_servers_items().row_count(), 0);
        assert!(!ui.get_servers_error().is_empty());
        assert!(ui.get_servers_error().contains("servers.dat"));

        ui.set_sel_name(SharedString::from("InstMissing"));
        ui.invoke_servers_context_changed();
        assert_eq!(ui.get_servers_items().row_count(), 0);
        assert!(ui.get_servers_error().is_empty());

        // ===== 5. 切换实例后直连上下文防串（不支持版本 / 未选择实例 / 取消 / 同步失效 / ABA / 切目录） =====
        ui.set_sel_name(SharedString::from("25w15a"));
        ui.invoke_servers_context_changed();
        let snap_id = row_id_by_address(&ui, "snapshot.example.test:25565").expect("snapshot row");
        ui.invoke_servers_prepare_launch(SharedString::from(snap_id.as_str()));
        assert!(ui.get_servers_confirm_open());
        assert!(!ui.get_servers_confirm_ready());
        assert!(ui.get_servers_confirm_error().as_str().contains("不支持"));
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        ui.set_sel_name(SharedString::from(""));
        ui.invoke_servers_context_changed();
        assert_eq!(ui.get_servers_items().row_count(), 0);
        ui.invoke_servers_prepare_launch(SharedString::from(snap_id.as_str()));
        assert!(!ui.get_servers_confirm_ready());
        assert!(!ui.get_servers_error().is_empty());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        ui.set_sel_name(SharedString::from("InstA"));
        ui.invoke_servers_context_changed();
        assert_eq!(ui.get_servers_items().row_count(), 3);
        let alpha_id = row_id_by_address(&ui, "alpha.example.test:25565").expect("alpha row again");

        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(ui.get_servers_confirm_open());
        assert!(ui.get_servers_confirm_ready());
        assert_eq!(ui.get_servers_confirm_name().as_str(), "Alpha");
        assert_eq!(ui.get_servers_confirm_address().as_str(), "alpha.example.test:25565");
        assert_eq!(ui.get_servers_confirm_version().as_str(), "InstA");
        assert_eq!(ui.get_servers_confirm_root().as_str(), root_a_str.as_str());
        ui.invoke_servers_cancel_confirm();
        assert!(!ui.get_servers_confirm_open());
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // 同步上下文回调即便当前标签相同也必须作废确认（重扫或同名替换）。
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(ui.get_servers_confirm_ready());
        on_context_changed(&ui);
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());

        // ABA：切到另一实例触发上下文刷新后再切回，旧确认依然失效
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(ui.get_servers_confirm_ready());
        ui.set_sel_name(SharedString::from("InstB"));
        ui.invoke_servers_context_changed();
        ui.set_sel_name(SharedString::from("InstA"));
        ui.invoke_servers_context_changed();
        let alpha_id = row_id_by_address(&ui, "alpha.example.test:25565").expect("alpha row ABA");
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());

        // 切游戏目录：作废确认并刷新到新目录当前实例
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(ui.get_servers_confirm_ready());
        paths::set_game_root(&root_b_str);
        ui.set_game_path(SharedString::from(root_b_str.as_str()));
        ui.invoke_servers_context_changed();
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());
        assert!(row_id_by_address(&ui, "rootb.example.test:25565").is_some());
        paths::set_game_root(&root_a_str);
        ui.set_game_path(SharedString::from(root_a_str.as_str()));
        ui.invoke_servers_context_changed();
        let alpha_id = row_id_by_address(&ui, "alpha.example.test:25565").expect("alpha row restored");

        // ===== 6. 既有 busy / launching / game-running 拒绝直连 =====
        ui.set_launching(true);
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        ui.set_launching(false);

        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(ui.get_servers_confirm_ready());
        ui.set_game_running(true);
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        assert!(!ui.get_servers_confirm_ready());
        ui.set_game_running(false);

        ui.set_del_busy(true);
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
        assert!(!ui.get_servers_confirm_ready());
        ui.invoke_servers_confirm_launch();
        assert!(launch_calls.lock().unwrap().is_empty());
        ui.set_del_busy(false);

        // ===== 7. 显式确认仅触发一次正确三参数，重复确认防重复 =====
        ui.invoke_servers_prepare_launch(SharedString::from(alpha_id.as_str()));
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
                "InstA".to_string()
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
            ("alpha.example.test:25565", root_a_str.as_str(), "InstA"),
        ] {
            ui.set_show_toast(false);
            ui.invoke_server_launch(address.into(), expected_root.into(), version.into());
            assert!(!ui.get_launching() && !ui.get_game_running());
            assert!(ui.get_show_toast(), "无效或过期直连必须给出错误");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
