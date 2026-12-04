//! 拖放入口：
//! - 「导入整合包」按钮（.mrpack / .zip）
//! - 从资源管理器把文件拖进窗口任意位置
//! - 把皮肤站的「外置登录」卡片从浏览器拖进窗口：自动填好认证服务器地址
//!
//! Slint 自带的 DropArea 只处理应用内部拖拽，winit 后端不会把系统的
//! WM_DROPFILES 转给它，所以这里自己给窗口挂上拖放目标，再把落进来的
//! 路径 / 链接通过 channel 交回 UI 线程。

use std::path::PathBuf;
use std::time::Duration;

use crate::prelude::*;


/// 真正开始导入：UI 线程调用，内部再开线程跑网络/解压
pub(crate) fn start(u: &AppWindow, path: PathBuf) {
    // .url / .weblink 是链接文件（浏览器拖链接、资源管理器拖快捷方式），
    // 当作外置登录地址处理，别丢给整合包导入
    if let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()) {
        if ext == "url" || ext == "weblink" {
            match std::fs::read_to_string(&path) {
                Ok(text) => apply_dropped_link(u, &text),
                Err(e) => {
                    u.set_toast_text(SharedString::from(format!("读取链接文件失败：{e}")));
                    u.set_show_toast(true);
                }
            }
            return;
        }
    }
    if u.get_install_busy() {
        u.set_toast_text(SharedString::from("正在安装，先等它完成"));
        u.set_show_toast(true);
        return;
    }
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "整合包".into());

    u.set_install_busy(true);
    u.set_install_stage(SharedString::from("读取整合包"));
    u.set_install_id(SharedString::from(file_name.as_str()));
    u.set_toast_text(SharedString::from(format!("开始导入 {file_name}")));
    u.set_show_toast(true);

    let weak = u.as_weak();
    // 进度卡在游戏下载页，切过去让用户看得见（拖进来时可能正停在别的页）
    u.invoke_nav(1);

    std::thread::spawn(move || {
        let cfg = settings::Settings::load();
        let emitter = make_progress_emitter(weak.clone());
        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = weak.upgrade() {
                        u.set_install_busy(false);
                        u.set_toast_text(SharedString::from(format!("导入失败：{e}")));
                        u.set_show_toast(true);
                    }
                });
                return;
            }
        };
        let prog = net::Progress::new("读取整合包");
        *install_slot().lock().unwrap() = Some(prog.clone());
        let res = rt.block_on(mc::modpack::import(&emitter, &cfg, &path, "", &prog));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            if let Ok(mut s) = install_slot().lock() {
                *s = None;
            }
            u.set_install_busy(false);
            let text = match res {
                Ok(r) => {
                    push_log(&u, &format!("[Glaze] 整合包导入完成：{}", r.name));
                    if r.files_missing.is_empty() {
                        format!("已导入 {}", r.name)
                    } else {
                        format!("已导入 {}（{} 个文件需手动补）", r.name, r.files_missing.len())
                    }
                }
                Err(e) => {
                    let cancelled = e.contains("取消");
                    push_log(
                        &u,
                        &format!(
                            "[Glaze] 整合包导入{}：{e}",
                            if cancelled { "已取消" } else { "失败" }
                        ),
                    );
                    if cancelled {
                        "已取消导入".to_string()
                    } else {
                        // 底部提示条放不下太长的报错，日志里留全文
                        let short: String = if e.chars().count() > 40 {
                            format!("{}…", e.chars().take(40).collect::<String>())
                        } else {
                            e.clone()
                        };
                        format!("导入失败：{short}")
                    }
                }
            };
            // 先刷新列表（它会弹「已扫描到 N 个版本」），再用结果文案盖回去，
            // 否则失败提示会被扫描提示吃掉
            u.invoke_rescan();
            u.set_toast_text(SharedString::from(text));
            u.set_show_toast(true);
        });
    });
}

/// 拖进来的文件 → UI 线程（window proc 不能直接碰 Slint）
static DROP_TX: std::sync::OnceLock<std::sync::Mutex<Option<std::sync::mpsc::Sender<PathBuf>>>> =
    std::sync::OnceLock::new();

/// 拖进来的链接文本（皮肤站卡片、.url 文件）→ UI 线程
static LINK_TX: std::sync::OnceLock<std::sync::Mutex<Option<std::sync::mpsc::Sender<String>>>> =
    std::sync::OnceLock::new();

/// 从拖进来的文本里认出认证服务器地址。
///
/// 浏览器拖链接给的是 text/uri-list（可能多行、带 `#` 注释行），
/// 资源管理器拖 `.url` 给的是 `URL=https://…` 这种 ini 内容，
/// 所以逐行挑第一条像地址的。
pub(crate) fn parse_drop_url(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let line = line.trim().trim_matches(['"', '\'', '\u{feff}']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cand = line
            .strip_prefix("URL=")
            .unwrap_or(line)
            .trim()
            .trim_matches(['"', '\'']);
        if cand.is_empty() || cand.chars().any(|c| c.is_whitespace()) {
            continue;
        }
        // 查询串与锚点对认证地址没意义，先切掉
        let cut = cand.find(['?', '#']).unwrap_or(cand.len());
        let head = &cand[..cut];
        let has_scheme = head.starts_with("http://") || head.starts_with("https://");
        if !has_scheme {
            // 只接受“像域名”的裸地址（littleskin.cn 这种），
            // 随手拖一段中文或代码不会被当成地址
            let host_like = head.contains('.')
                && !head.contains('\\')
                && !head.contains('/')
                && head.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
            if !host_like {
                continue;
            }
        }
        let mut api = auth::normalize_api_root(head);
        // 皮肤站首页（地址里没带 /api/yggdrasil 这类路径）按惯例补上标准入口
        if let Some((_, rest)) = api.split_once("://") {
            let path = rest.split_once('/').map(|(_, p)| p).unwrap_or("");
            if path.is_empty() {
                api.push_str("/api/yggdrasil");
            }
        }
        if api.contains("://") {
            return Some(api);
        }
    }
    None
}

/// 拖进来的链接：填进外置登录并打开账号弹窗
pub(crate) fn apply_dropped_link(u: &AppWindow, raw: &str) {
    let Some(api) = parse_drop_url(raw) else {
        u.set_toast_text(SharedString::from("拖进来的内容里没有可用的地址"));
        u.set_show_toast(true);
        return;
    };
    u.set_show_account(true);
    u.set_ygg_busy(false);
    u.set_ygg_server(SharedString::from(api.as_str()));
    u.set_ygg_msg(SharedString::from("已填入皮肤站地址，补上用户名与密码即可登录"));
    u.set_toast_text(SharedString::from("已识别外置登录地址"));
    u.set_show_toast(true);
}

pub fn bind(ui: &AppWindow) {
    // 1. 窗口挂拖放目标（Windows）
    // femtovg/winit 后端不给 raw window handle，而且窗口要等事件循环跑起来才真正建出来：
    // 所以隔 300ms 重试几次，拿到 HWND 就挂上。
    #[cfg(windows)]
    hook_retry(ui.as_weak(), 12);

    // 2. UI 线程轮询落进来的路径
    let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
    if let Ok(mut slot) = DROP_TX.get_or_init(|| std::sync::Mutex::new(None)).lock() {
        *slot = Some(tx);
    }
    let weak = ui.as_weak();
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_millis(120), move || {
        while let Ok(p) = rx.try_recv() {
            if let Some(u) = weak.upgrade() {
                start(&u, p);
            }
        }
    });
    // 与主循环同寿，泄漏一份最省事
    Box::leak(Box::new(t));

    // 3. UI 线程轮询落进来的链接
    let (tx_link, rx_link) = std::sync::mpsc::channel::<String>();
    if let Ok(mut slot) = LINK_TX.get_or_init(|| std::sync::Mutex::new(None)).lock() {
        *slot = Some(tx_link);
    }
    let weak_link = ui.as_weak();
    let t2 = slint::Timer::default();
    t2.start(slint::TimerMode::Repeated, Duration::from_millis(120), move || {
        while let Ok(text) = rx_link.try_recv() {
            if let Some(u) = weak_link.upgrade() {
                apply_dropped_link(&u, &text);
            }
        }
    });
    Box::leak(Box::new(t2));
}

/// 需要重试的挂载：等窗口真正建出来
#[cfg(windows)]
fn hook_retry(weak: slint::Weak<AppWindow>, left: u32) {
    slint::Timer::single_shot(Duration::from_millis(300), move || {
        let Some(u) = weak.upgrade() else { return };
        let ok = unsafe { hook_window(&u) };
        if !ok && left > 0 {
            hook_retry(weak.clone(), left - 1);
        }
    });
}

#[cfg(windows)]
mod hook {
    use super::DROP_TX;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, WM_DROPFILES, WNDPROC,
    };

    pub(super) fn dlog(msg: &str) {
        if let Ok(p) = std::env::var("GLAZE_DROP_LOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{msg}");
            }
        }
    }

    static OLD_PROC: AtomicIsize = AtomicIsize::new(0);    static HWND_ATOM: AtomicIsize = AtomicIsize::new(0);
    static HOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// 首选 Slint 给的 raw handle；femtovg 后端会返回 NotSupported，
    /// 这时退回到「按本进程 PID + 可见 + 标题含 Glaze」找自己的顶层窗口。
    /// 返回是否挂成功（挂不上就由调用方稍后重试）。
    pub(super) unsafe fn hook_window(ui: &crate::AppWindow) -> bool {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use slint::ComponentHandle;
        if HOOKED.load(Ordering::Relaxed) {
            return true;
        }
        let from_slint = {
            let handle = ui.window().window_handle();
            match handle.window_handle() {
                Ok(info) => match info.as_raw() {
                    RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
                    _ => None,
                },
                Err(_) => None,
            }
        };
        let Some(hwnd) = from_slint.or_else(|| find_own_hwnd()) else {
            return false;
        };
        HWND_ATOM.store(hwnd as isize, Ordering::Relaxed);
        // winit 默认给自己注册了 OLE 拖放目标，Explorer 的拖拽会被 OLE 接走，
        // 反而收不到 WM_DROPFILES；这里撤掉它，退回经典拖放通道。
        use windows_sys::Win32::System::Ole::RevokeDragDrop;
        let revoked = RevokeDragDrop(hwnd);
        DragAcceptFiles(hwnd, 1);
        // 再挂一个自己的 OLE 拖放目标：浏览器把链接拖进来走的是 OLE（不产生
        // WM_DROPFILES），资源管理器的文件拖拽也一并交给它，Drop 里再分流。
        let ole_ok = super::ole_drop::register(hwnd);
        let old = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wnd_proc as *const () as usize as isize);
        OLD_PROC.store(old, Ordering::Relaxed);
        HOOKED.store(true, Ordering::Relaxed);
        dlog(&format!("hook ok hwnd={hwnd:?} old={old} revoke={revoked} ole={ole_ok}"));

        // 自测钩子：GLAZE_DROP=<文件> 挂好后把它当拖进来的文件走一遍
        if let Ok(p) = std::env::var("GLAZE_DROP") {
            if !p.trim().is_empty() {
                schedule_fake_drop(p);
            }
        }
        // 自测钩子：GLAZE_DROP_URL=<链接> 走一遍链接分支（不经过真实拖拽）
        if let Ok(u) = std::env::var("GLAZE_DROP_URL") {
            if !u.trim().is_empty() {
                let delay = std::time::Duration::from_millis(1200);
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    if let Some(slot) = super::LINK_TX.get() {
                        if let Ok(g) = slot.lock() {
                            if let Some(tx) = g.as_ref() {
                                let _ = tx.send(u);
                            }
                        }
                    }
                });
            }
        }
        true
    }

    /// 自测用：在本进程里拼一个 DROPFILES 块，PostMessage(WM_DROPFILES)
    /// （跨进程传 hDrop 无效，所以只能在同一进程里造）
    pub(super) fn schedule_fake_drop(path: String) {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let hwnd = HWND_ATOM.load(Ordering::Relaxed) as HWND;
            if hwnd.is_null() {
                return;
            }
            dlog(&format!("post to hwnd={:?} path={path}", hwnd));
            unsafe { post_drop(hwnd, &path) }
        });
    }

    unsafe fn post_drop(hwnd: HWND, path: &str) {
        use windows_sys::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(&20u32.to_le_bytes()); // pFiles：文件列表偏移
        buf.extend_from_slice(&0i32.to_le_bytes()); // pt.x
        buf.extend_from_slice(&0i32.to_le_bytes()); // pt.y
        buf.extend_from_slice(&0i32.to_le_bytes()); // fNC
        buf.extend_from_slice(&1i32.to_le_bytes()); // fWide
        for u in path.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        let h = GlobalAlloc(GMEM_MOVEABLE, buf.len());
        if h.is_null() {
            return;
        }
        let p = GlobalLock(h);
        if p.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(buf.as_ptr(), p as *mut u8, buf.len());
        GlobalUnlock(h);
        PostMessageW(hwnd, WM_DROPFILES, h as usize, 0);
    }

    unsafe fn find_own_hwnd() -> Option<HWND> {
        use windows_sys::Win32::Foundation::{BOOL, LPARAM};
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        };

        static FOUND: AtomicIsize = AtomicIsize::new(0);

        unsafe extern "system" fn cb(hwnd: HWND, _lp: LPARAM) -> BOOL {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != GetCurrentProcessId() || IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut buf = [0u16; 128];
            let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            if !title.contains("Glaze") {
                return 1;
            }
            FOUND.store(hwnd as isize, Ordering::Relaxed);
            0
        }

        EnumWindows(Some(cb), 0);
        let h = FOUND.load(Ordering::Relaxed) as HWND;
        if h.is_null() {
            None
        } else {
            Some(h)
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        if msg == WM_DROPFILES {
            let hdrop: HDROP = wp as HDROP;
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
            dlog(&format!("got WM_DROPFILES count={count}"));
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let n = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
                if n == 0 {
                    continue;
                }
                let path = String::from_utf16_lossy(&buf[..n as usize]);
                if let Some(slot) = DROP_TX.get() {
                    if let Ok(g) = slot.lock() {
                        if let Some(tx) = g.as_ref() {
                            let _ = tx.send(std::path::PathBuf::from(path));
                        }
                    }
                }
            }
            DragFinish(hdrop);
            return 0;
        }
        let old = OLD_PROC.load(Ordering::Relaxed);
        if old != 0 {
            let f: WNDPROC = std::mem::transmute(old);
            return CallWindowProcW(f, hwnd, msg, wp, lp);
        }
        0
    }
}

#[cfg(windows)]
use hook::hook_window;

#[cfg(test)]
mod tests {
    use super::parse_drop_url;

    #[test]
    fn uri_list_from_browser() {
        // 浏览器拖链接给的是 text/uri-list，可能带注释行和换行
        assert_eq!(
            parse_drop_url("# 皮肤站\r\nhttps://littleskin.cn/api/yggdrasil\r\n").as_deref(),
            Some("https://littleskin.cn/api/yggdrasil")
        );
    }

    #[test]
    fn strips_authserver_suffix() {
        assert_eq!(
            parse_drop_url("https://littleskin.cn/api/yggdrasil/authserver").as_deref(),
            Some("https://littleskin.cn/api/yggdrasil")
        );
    }

    #[test]
    fn bare_host_gets_default_api_path() {
        assert_eq!(
            parse_drop_url("https://littleskin.cn/").as_deref(),
            Some("https://littleskin.cn/api/yggdrasil")
        );
        assert_eq!(
            parse_drop_url("littleskin.cn").as_deref(),
            Some("https://littleskin.cn/api/yggdrasil")
        );
    }

    #[test]
    fn url_file_content() {
        assert_eq!(
            parse_drop_url("URL=https://skin.example.com/api/yggdrasil\r\n").as_deref(),
            Some("https://skin.example.com/api/yggdrasil")
        );
    }

    #[test]
    fn ignores_random_text() {
        assert_eq!(parse_drop_url("这是一段随手拖进来的文字"), None);
        assert_eq!(parse_drop_url(""), None);
    }
}

/// 自己实现的 OLE 拖放目标（IDropTarget）。
///
/// winit 后端自带的那个只认文件，而且会被我们撤掉；这里重新注册一个，
/// Drop 时按顺序取 CF_UNICODETEXT（浏览器拖链接）和 CF_HDROP（文件）。
/// 只用到这几个方法，所以 vtable 直接手写，省得引一整套 COM 绑定。
#[cfg(windows)]
mod ole_drop {
    use super::{DROP_TX, LINK_TX};
    use std::ffi::c_void;
    use std::ptr;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{OleInitialize, RegisterDragDrop};
    use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};

    // windows-sys 里 ReleaseStgMedium 要开 Gdi + Com 两个 feature，
    // 只为一处调用不值得把整包 feature 打开，这里自己声明一次。
    #[link(name = "ole32")]
    extern "system" {
        fn ReleaseStgMedium(medium: *mut StgMedium);
    }

    const S_OK: i32 = 0;
    const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
    const CF_UNICODETEXT: u16 = 13;
    const CF_HDROP: u16 = 15;
    const DVASPECT_CONTENT: u32 = 1;
    const TYMED_HGLOBAL: u32 = 1;
    const DROPEFFECT_COPY: u32 = 1;

    #[repr(C)]
    struct PointL {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct FormatEtc {
        cf_format: u16,
        target_device: *mut c_void,
        aspect: u32,
        index: i32,
        tymed: u32,
    }

    #[repr(C)]
    struct StgMedium {
        tymed: u32,
        data: *mut c_void,
        unknown: *mut c_void,
    }

    #[repr(C)]
    struct DataObject {
        vtbl: *const DataObjectVtbl,
    }

    /// 只需要前四个槽位（IUnknown 三件套 + GetData），其余留空占位
    #[repr(C)]
    struct DataObjectVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_data: unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> i32,
        rest: [usize; 8],
    }

    #[repr(C)]
    struct DropTarget {
        vtbl: *const DropTargetVtbl,
    }

    // vtable 是整进程常量，跨线程只读，手动声明一下
    unsafe impl Send for DropTarget {}
    unsafe impl Sync for DropTarget {}

    #[repr(C)]
    struct DropTargetVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        drag_enter: unsafe extern "system" fn(
            *mut c_void,
            *mut DataObject,
            u32,
            *const PointL,
            *mut u32,
        ) -> i32,
        drag_over:
            unsafe extern "system" fn(*mut c_void, u32, *const PointL, *mut u32) -> i32,
        drag_leave: unsafe extern "system" fn(*mut c_void) -> i32,
        drop: unsafe extern "system" fn(
            *mut c_void,
            *mut DataObject,
            *const PointL,
            *mut u32,
        ) -> i32,
    }

    static DROP_TARGET: DropTarget = DropTarget { vtbl: &VTBL };

    static VTBL: DropTargetVtbl = DropTargetVtbl {
        query_interface,
        add_ref,
        release,
        drag_enter,
        drag_over,
        drag_leave,
        drop: drop_impl,
    };

    /// 注册到窗口：OLE 只能在初始化过的线程里注册，且一个窗口只有一个目标
    pub(super) fn register(hwnd: HWND) -> bool {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| unsafe {
            // winit 一般已经初始化过，重复调用只会返回 S_FALSE
            let _ = OleInitialize(ptr::null());
        });
        let hr = unsafe { RegisterDragDrop(hwnd, &DROP_TARGET as *const DropTarget as *mut c_void) };
        super::hook::dlog(&format!("ole register hr={hr:#x}"));
        hr == S_OK
    }

    unsafe extern "system" fn query_interface(
        _this: *mut c_void,
        riid: *const u8,
        out: *mut *mut c_void,
    ) -> i32 {
        if out.is_null() {
            return E_NOINTERFACE;
        }
        *out = ptr::null_mut();
        // IUnknown 的 IID：00000000-0000-0000-C000-000000000046
        if !riid.is_null() {
            let bytes = std::slice::from_raw_parts(riid, 16);
            let unk: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46];
            if bytes == unk {
                *out = &DROP_TARGET as *const DropTarget as *mut c_void;
                return S_OK;
            }
        }
        E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(_this: *mut c_void) -> u32 {
        1
    }

    unsafe extern "system" fn release(_this: *mut c_void) -> u32 {
        1
    }

    unsafe extern "system" fn drag_enter(
        _this: *mut c_void,
        _obj: *mut DataObject,
        _keys: u32,
        _pt: *const PointL,
        effect: *mut u32,
    ) -> i32 {
        if !effect.is_null() {
            *effect = DROPEFFECT_COPY;
        }
        S_OK
    }

    unsafe extern "system" fn drag_over(
        _this: *mut c_void,
        _keys: u32,
        _pt: *const PointL,
        effect: *mut u32,
    ) -> i32 {
        if !effect.is_null() {
            *effect = DROPEFFECT_COPY;
        }
        S_OK
    }

    unsafe extern "system" fn drag_leave(_this: *mut c_void) -> i32 {
        S_OK
    }

    unsafe extern "system" fn drop_impl(
        _this: *mut c_void,
        obj: *mut DataObject,
        _pt: *const PointL,
        effect: *mut u32,
    ) -> i32 {
        if !effect.is_null() {
            *effect = DROPEFFECT_COPY;
        }
        if obj.is_null() {
            return S_OK;
        }
        // 1. 链接文本（浏览器拖皮肤站卡片走这条）
        if let Some(text) = read_text(obj) {
            if super::parse_drop_url(&text).is_some() {
                if let Some(slot) = LINK_TX.get() {
                    if let Ok(g) = slot.lock() {
                        if let Some(tx) = g.as_ref() {
                            let _ = tx.send(text);
                        }
                    }
                }
            }
        }
        // 2. 文件（资源管理器拖整合包走这条）
        for p in read_files(obj) {
            if let Some(slot) = DROP_TX.get() {
                if let Ok(g) = slot.lock() {
                    if let Some(tx) = g.as_ref() {
                        let _ = tx.send(std::path::PathBuf::from(p));
                    }
                }
            }
        }
        S_OK
    }

    unsafe fn get_medium(obj: *mut DataObject, cf: u16) -> Option<StgMedium> {
        let fe = FormatEtc {
            cf_format: cf,
            target_device: ptr::null_mut(),
            aspect: DVASPECT_CONTENT,
            index: -1,
            tymed: TYMED_HGLOBAL,
        };
        let mut medium = StgMedium { tymed: 0, data: ptr::null_mut(), unknown: ptr::null_mut() };
        let vtbl = &*(*obj).vtbl;
        let hr = (vtbl.get_data)(obj as *mut c_void, &fe, &mut medium);
        if hr != S_OK || medium.data.is_null() {
            return None;
        }
        Some(medium)
    }

    unsafe fn read_text(obj: *mut DataObject) -> Option<String> {
        let mut medium = get_medium(obj, CF_UNICODETEXT)?;
        let p = GlobalLock(medium.data);
        if p.is_null() {
            ReleaseStgMedium(&mut medium);
            return None;
        }
        let wide = p as *const u16;
        let mut len = 0usize;
        while *wide.add(len) != 0 && len < 65_536 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(wide, len));
        GlobalUnlock(medium.data);
        ReleaseStgMedium(&mut medium);
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    unsafe fn read_files(obj: *mut DataObject) -> Vec<String> {
        let mut out = Vec::new();
        let Some(mut medium) = get_medium(obj, CF_HDROP) else {
            return out;
        };
        let hdrop = medium.data as HDROP;
        let count = DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, ptr::null_mut(), 0);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let n = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
            if n == 0 {
                continue;
            }
            out.push(String::from_utf16_lossy(&buf[..n as usize]));
        }
        // OLE 给的 HDROP 用 ReleaseStgMedium 释放，不要 DragFinish
        ReleaseStgMedium(&mut medium);
        out
    }
}
