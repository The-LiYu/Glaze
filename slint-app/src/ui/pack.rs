//! 整合包导入的统一入口：
//! - 「导入整合包」按钮（.mrpack / .zip）
//! - 从资源管理器把文件拖进窗口任意位置
//!
//! Slint 自带的 DropArea 只处理应用内部拖拽，winit 后端不会把系统的
//! WM_DROPFILES 转给它，所以这里自己给窗口挂上拖放目标，再把落进来的
//! 路径通过 channel 交回 UI 线程。

use std::path::PathBuf;
use std::time::Duration;

use crate::prelude::*;


/// 弹出本地整合包文件选择框（.mrpack / .zip），供普通导入与整合包升级共用。
pub(crate) fn pick_pack_file(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("整合包", &["mrpack", "zip"])
        .pick_file()
}

/// 真正开始导入：UI 线程调用，内部再开线程跑网络/解压
pub(crate) fn start(u: &AppWindow, path: PathBuf) {
    if let Some(msg) = crate::ui::version::cloning::busy_message_if_busy(u)
        .or_else(|| crate::ui::version::saves::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::upgrade::busy_message_if_busy(u))
        .or_else(|| crate::ui::version::health::busy_message_if_busy(u))
        .or_else(|| crate::ui::mods::bisect::busy_message_if_busy(u))
    {
        u.set_toast_text(SharedString::from(msg));
        u.set_show_toast(true);
        return;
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

    let (prog, emitter) = DownloadSlot::Install.start(u, &file_name, "整合包导入", "读取整合包");
    u.set_toast_text(SharedString::from(format!("开始导入 {file_name}")));
    u.set_show_toast(true);

    let game_root = paths::game_dir();
    let weak = u.as_weak();

    std::thread::spawn(move || {
        let cfg = settings::Settings::load();
        let isolated = cfg.version_isolation;

        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = weak.upgrade() {
                        DownloadSlot::Install.finish(&u);
                        show_error_brief(&u, format!("导入失败：{e}"));
                    }
                });
                return;
            }
        };
        let res = rt.block_on(mc::modpack::import(&emitter, &cfg, &path, "", &prog));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            DownloadSlot::Install.finish(&u);
            match res {
                Ok(r) => {
                    push_log(&u, &format!("[Glaze] 整合包导入完成：{}", r.name));
                    let text = if r.files_missing.is_empty() {
                        format!("已导入 {}", r.name)
                    } else {
                        format!("已导入 {}（有 {} 个缺失文件）", r.name, r.files_missing.len())
                    };
                    // 先刷新列表（它会弹「已扫描到 N 个版本」），再用结果文案盖回去
                    u.invoke_rescan();
                    u.set_toast_text(SharedString::from(text));
                    u.set_show_toast(true);
                    if !r.files_missing.is_empty() {
                        crate::ui::version::missing::open_target(
                            &u,
                            mc::modpack::missing::Target {
                                game_root,
                                name: r.name,
                                isolated,
                            },
                        );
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
                    u.invoke_rescan();
                    if cancelled {
                        u.set_toast_text(SharedString::from("已取消导入"));
                        u.set_show_toast(true);
                    } else {
                        show_error_brief(&u, format!("导入失败：{e}"));
                    }
                }
            }
        });
    });
}

/// 拖进来的文件 → UI 线程（window proc 不能直接碰 Slint）
static DROP_TX: std::sync::OnceLock<std::sync::Mutex<Option<std::sync::mpsc::Sender<PathBuf>>>> =
    std::sync::OnceLock::new();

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
        CallWindowProcW, GWLP_WNDPROC, WM_DROPFILES, WNDPROC,
    };

    // 32 位 Windows 没有 SetWindowLongPtrW，要用对应的 SetWindowLongW（参数/返回值是 i32）
    #[cfg(target_pointer_width = "64")]
    unsafe fn set_window_long(hwnd: HWND, index: i32, value: isize) -> isize {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, index, value)
    }
    #[cfg(target_pointer_width = "32")]
    unsafe fn set_window_long(hwnd: HWND, index: i32, value: isize) -> isize {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongW(hwnd, index, value as i32) as isize
    }

    pub(super) fn dlog(msg: &str) {
        if let Ok(p) = std::env::var("GLAZE_DROP_LOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{msg}");
            }
        }
    }

    static OLD_PROC: AtomicIsize = AtomicIsize::new(0);
    static HWND_ATOM: AtomicIsize = AtomicIsize::new(0);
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
        let old = set_window_long(hwnd, GWLP_WNDPROC, wnd_proc as *const () as usize as isize);
        OLD_PROC.store(old, Ordering::Relaxed);
        HOOKED.store(true, Ordering::Relaxed);
        dlog(&format!("hook ok hwnd={hwnd:?} old={old} revoke={revoked}"));

        // 自测钩子：GLAZE_DROP=<文件> 挂好后把它当拖进来的文件走一遍
        if let Ok(p) = std::env::var("GLAZE_DROP") {
            if !p.trim().is_empty() {
                schedule_fake_drop(p);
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
