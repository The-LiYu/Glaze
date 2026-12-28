//! 启动期基础设施：版本 UA、panic 兜底、单实例、窗口图标

use crate::prelude::*;

/// 所有对外请求统一用这一条 UA：产品名 + 版本号，避免改版后各处残留旧名字
pub const USER_AGENT: &str = concat!("Glaze/", env!("CARGO_PKG_VERSION"), " (personal launcher)");

/// release 用的是 `panic = "abort"`，panic 之后进程直接消失、什么都不留。
/// 这个 hook 会在 abort 之前把消息、位置、线程和调用栈写进 logs\crash.log。
pub(crate) fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "未知 panic（payload 不是字符串）".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".into());
        let thread = std::thread::current().name().unwrap_or("未命名线程").to_string();
        let backtrace = std::backtrace::Backtrace::force_capture();
        let text = format!(
            "===== Glaze {} 崩溃 =====\n时间戳: {}\n线程: {thread}\n位置: {loc}\n消息: {msg}\n\n{backtrace}\n",
            env!("CARGO_PKG_VERSION"),
            unix_now(),
        );
        // 会话日志里也留一份，用户只需要发 logs 目录里的最新文件
        crate::log_error!("程序崩溃\n线程: {thread}\n位置: {loc}\n消息: {msg}\n{backtrace}");
        let dir = paths::logs_dir();
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        let safe = crate::logging::scrub(&text);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            let _ = f.write_all(safe.as_bytes());
        }
        eprintln!("{safe}");
        // 保留默认行为（控制台输出）
        previous(info);
    }));
}

#[cfg(windows)]
static INSTANCE_MUTEX: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 只允许一个实例：两个窗口同时改 config.json 会互相覆盖（保存是整体重写）。
/// 已有实例时把它的窗口拉到前台，然后直接退出。
#[cfg(windows)]
pub(crate) fn ensure_single_instance(shortcut_requested: bool) -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};

    let name: Vec<u16> = "Local\\GlazeLauncher\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        // 普通启动保留原行为；快捷启动不能绕过单实例保护。
        if shortcut_requested {
            shortcut_notice("无法安全确认启动器是否已运行，已取消快捷启动。");
            return false;
        }
        return true;
    }
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        INSTANCE_MUTEX.store(handle as isize, std::sync::atomic::Ordering::SeqCst);
        return true;
    }
    // 已存在实例时不能让阻塞提示框延长命名互斥体生命周期。
    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle); }
    let title: Vec<u16> = "Glaze\0".encode_utf16().collect();
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    if shortcut_requested {
        shortcut_notice("Glaze 已经运行。本次快捷启动未启动任何游戏；请关闭启动器后重试，或在当前窗口手动选择实例。");
    }
    false
}

#[cfg(windows)]
pub(crate) fn shortcut_notice(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_OK, MB_ICONINFORMATION};
    let text: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    let title: Vec<u16> = "Glaze 快捷启动".encode_utf16().chain(Some(0)).collect();
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION); }
}

#[cfg(not(windows))]
pub(crate) fn shortcut_notice(message: &str) {
    eprintln!("{message}");
}

/// 更新重启前先放掉单实例互斥体，否则新进程会以为旧实例还在而直接退出。
#[cfg(windows)]
pub(crate) fn release_single_instance() {
    use windows_sys::Win32::Foundation::CloseHandle;
    let h = INSTANCE_MUTEX.swap(0, std::sync::atomic::Ordering::SeqCst);
    if h != 0 {
        unsafe {
            CloseHandle(h as *mut core::ffi::c_void);
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn release_single_instance() {}

/// 把 exe 内嵌的图标挂到窗口上（任务栏/标题栏图标），winit 自己不带图标
#[cfg(windows)]
pub(crate) fn apply_window_icon() {
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Shell::ExtractIconExW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, SendMessageW,
        GCLP_HICON, GCLP_HICONSM, ICON_BIG, ICON_SMALL, WM_SETICON,
    };

    // 32 位 Windows 没有 SetClassLongPtrW，要用对应的 SetClassLongW（参数是 i32）
    #[cfg(target_pointer_width = "64")]
    unsafe fn set_class_long(hwnd: HWND, index: i32, value: isize) {
        windows_sys::Win32::UI::WindowsAndMessaging::SetClassLongPtrW(hwnd, index, value);
    }
    #[cfg(target_pointer_width = "32")]
    unsafe fn set_class_long(hwnd: HWND, index: i32, value: isize) {
        windows_sys::Win32::UI::WindowsAndMessaging::SetClassLongW(hwnd, index, value as i32);
    }

    static ICONS: Mutex<[isize; 2]> = Mutex::new([0, 0]);

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != lparam as u32 || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let icons = ICONS.lock().unwrap();
        if icons[1] != 0 {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, icons[1]);
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, icons[0]);
            set_class_long(hwnd, GCLP_HICON, icons[1]);
            set_class_long(hwnd, GCLP_HICONSM, icons[0]);
        }
        1
    }

    unsafe {
        // 从自己的 exe 里取第 0 个图标的 32x32 与 16x16 版本
        let mut big: isize = 0;
        let mut small: isize = 0;
        if let Ok(exe) = std::env::current_exe() {
            let mut path: Vec<u16> = exe.to_string_lossy().encode_utf16().collect();
            path.push(0);
            let n = ExtractIconExW(
                path.as_ptr(),
                0,
                &mut big as *mut isize as *mut *mut core::ffi::c_void,
                &mut small as *mut isize as *mut *mut core::ffi::c_void,
                1,
            );
            if n == 0 {
                return;
            }
        }
        if big == 0 && small == 0 {
            return;
        }
        *ICONS.lock().unwrap() = [small, big];
    }

    // 窗口要等事件循环跑起来才可见，所以在后台线程里反复试几秒
    std::thread::spawn(|| {
        for _ in 0..25 {
            unsafe {
                EnumWindows(Some(cb), GetCurrentProcessId() as LPARAM);
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    });
}


/// 窗口圆角：交给 DWM 做，Win11 起才有实际效果（Win10 上调用无副作用）。
/// 同时把 DWM 自带的一圈亮色描边去掉，避免深色窗口边缘出现白线。
///
/// 注意：进程里同时存在 Slint 的辅助小窗口和真正的窗口，且真正的窗口要过一会儿
/// 才可见，所以不能"设成功一次就收工"——必须一直轮询到**主窗口**真的变成圆角为止。
#[cfg(windows)]
pub(crate) fn apply_rounded_corners() {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_BORDER_COLOR,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
    };

    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    /// 宽度超过这个值才当作主窗口（辅助窗口只有几十像素）
    const MAIN_WIDTH: i32 = 600;

    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != lparam as u32 || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let width = rect.right - rect.left;

        let mut cur: i32 = -1;
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &mut cur as *mut i32 as *mut core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        if hr != 0 || cur != DWMWCP_ROUND {
            let pref: i32 = DWMWCP_ROUND;
            if DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &pref as *const i32 as *const core::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            ) == 0
            {
                let none: u32 = DWMWA_COLOR_NONE;
                DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_BORDER_COLOR as u32,
                    &none as *const u32 as *const core::ffi::c_void,
                    std::mem::size_of::<u32>() as u32,
                );
                cur = pref;
            }
        }
        if width >= MAIN_WIDTH && cur == DWMWCP_ROUND {
            DONE.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        1
    }

    // 最多轮询 8 秒，主窗口一旦确认是圆角就停
    std::thread::spawn(|| {
        use std::sync::atomic::Ordering;
        for _ in 0..80 {
            if DONE.load(Ordering::Relaxed) {
                break;
            }
            unsafe {
                EnumWindows(Some(cb), GetCurrentProcessId() as LPARAM);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
}

#[cfg(not(windows))]
pub(crate) fn ensure_single_instance(shortcut_requested: bool) -> bool {
    if shortcut_requested {
        shortcut_notice("快捷启动仅支持 Windows。");
        return false;
    }
    true
}

#[cfg(not(windows))]
pub(crate) fn apply_window_icon() {}

#[cfg(not(windows))]
pub(crate) fn apply_rounded_corners() {}
