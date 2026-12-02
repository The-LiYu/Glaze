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
        let text = format!(
            "===== Glaze {} 崩溃 =====\n时间戳: {}\n线程: {thread}\n位置: {loc}\n消息: {msg}\n\n{}\n",
            env!("CARGO_PKG_VERSION"),
            unix_now(),
            std::backtrace::Backtrace::force_capture()
        );
        let dir = paths::logs_dir();
        let _ = std::fs::create_dir_all(&dir);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            let _ = f.write_all(text.as_bytes());
        }
        eprintln!("{text}");
        // 保留默认行为（控制台输出）
        previous(info);
    }));
}

/// 只允许一个实例：两个窗口同时改 config.json 会互相覆盖（保存是整体重写）。
/// 已有实例时把它的窗口拉到前台，然后直接退出。
#[cfg(windows)]
pub(crate) fn ensure_single_instance() -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};

    let name: Vec<u16> = "Local\\GlazeLauncher\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        // 互斥体都建不出来（权限异常等）就别拦着用户，正常运行
        return true;
    }
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return true;
    }
    let title: Vec<u16> = "Glaze\0".encode_utf16().collect();
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    false
}

/// 把 exe 内嵌的图标挂到窗口上（任务栏/标题栏图标），winit 自己不带图标
#[cfg(windows)]
pub(crate) fn apply_window_icon() {
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Shell::ExtractIconExW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, SendMessageW, SetClassLongPtrW,
        GCLP_HICON, GCLP_HICONSM, ICON_BIG, ICON_SMALL, WM_SETICON,
    };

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
            SetClassLongPtrW(hwnd, GCLP_HICON, icons[1]);
            SetClassLongPtrW(hwnd, GCLP_HICONSM, icons[0]);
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


#[cfg(not(windows))]
pub(crate) fn ensure_single_instance() -> bool {
    true
}

#[cfg(not(windows))]
pub(crate) fn apply_window_icon() {}
