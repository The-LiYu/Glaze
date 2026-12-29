//! 启动器窗口的大小记忆：关闭时记录，下次打开按原尺寸居中显示

use crate::prelude::*;
use crate::settings::{Settings, DEFAULT_LAUNCHER_H, DEFAULT_LAUNCHER_W};

/// 太小/太大的尺寸不恢复（多半是插拔显示器或改了缩放导致的脏数据）
const MIN_W: u32 = 640;
const MIN_H: u32 = 480;
/// 宽度超过这个值才算主窗口（Slint 在 Windows 上还会开几个几十像素的辅助窗口）
const MAIN_WIDTH: i32 = 600;

/// 主屏分辨率（物理像素）。winit 初始化后进程已是 per-monitor DPI aware，
/// 这里拿到的和 Slint 的物理坐标是同一套数值。
#[cfg(windows)]
fn screen_size() -> (u32, u32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    if w > 0 && h > 0 {
        (w as u32, h as u32)
    } else {
        (0, 0)
    }
}

#[cfg(not(windows))]
fn screen_size() -> (u32, u32) {
    (0, 0)
}

/// 目标尺寸：上次关闭时记的；屏幕变小了就压回屏幕内
fn target_size(s: &Settings) -> Option<(u32, u32)> {
    let (sw, sh) = screen_size();
    let (mut w, mut h) = if s.launcher_w == 0 || s.launcher_h == 0 {
        (DEFAULT_LAUNCHER_W, DEFAULT_LAUNCHER_H)
    } else {
        (s.launcher_w, s.launcher_h)
    };
    if sw > 0 && sh > 0 {
        w = w.min(sw);
        h = h.min(sh);
    }
    if w >= MIN_W && h >= MIN_H {
        Some((w, h))
    } else {
        None
    }
}

/// 屏幕正中（物理像素）
fn center_of(w: u32, h: u32) -> Option<(i32, i32)> {
    let (sw, sh) = screen_size();
    if sw == 0 || sh == 0 {
        return None;
    }
    let x = ((sw as i64 - w as i64) / 2).max(0) as i32;
    let y = ((sh as i64 - h as i64) / 2).max(0) as i32;
    Some((x, y))
}

/// 用 Slint 自己的接口摆一次（窗口还没真正建出来时会被存成"待创建属性"）
fn slint_apply(win: &slint::Window, s: &Settings) {
    if let Some((w, h)) = target_size(s) {
        win.set_size(slint::WindowSize::Physical(slint::PhysicalSize::new(w, h)));
    }
    let cur = win.size();
    if let Some((x, y)) = center_of(cur.width, cur.height) {
        win.set_position(slint::WindowPosition::Physical(slint::PhysicalPosition::new(x, y)));
    }
    if s.launcher_max {
        win.set_maximized(true);
    }
}

#[cfg(windows)]
mod win32 {
    use super::{center_of, target_size, MAIN_WIDTH};
    use crate::settings::Settings;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, SetWindowPos,
        SWP_NOACTIVATE, SWP_NOZORDER,
    };

    /// 找到本进程里已经可见的主窗口（指针按 isize 存，跨回调用）
    pub(super) fn find_main() -> Option<isize> {
        static FOUND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

        unsafe extern "system" fn cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != unsafe { GetCurrentProcessId() } || IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut rect: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return 1;
            }
            if rect.right - rect.left < MAIN_WIDTH {
                return 1;
            }
            FOUND.store(hwnd as isize, std::sync::atomic::Ordering::Relaxed);
            0
        }

        FOUND.store(0, std::sync::atomic::Ordering::Relaxed);
        unsafe { EnumWindows(Some(cb), 0) };
        let h = FOUND.load(std::sync::atomic::Ordering::Relaxed);
        if h == 0 { None } else { Some(h) }
    }

    pub(super) fn place(hwnd: isize, x: i32, y: i32, w: u32, h: u32) -> bool {
        unsafe {
            SetWindowPos(
                hwnd as HWND,
                std::ptr::null_mut(),
                x,
                y,
                w as i32,
                h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            ) != 0
        }
    }

    /// 等窗口真正建出来，再按目标尺寸摆到屏幕正中；Slint 之后还可能自己改一次，所以摆两遍
    pub(super) fn place_when_ready(s: Settings) {
        // 上次是最大化关的：这次也最大化，尺寸/位置交给系统
        if s.launcher_max {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MAXIMIZE};
            for _ in 0..80 {
                if let Some(hwnd) = find_main() {
                    unsafe { ShowWindow(hwnd as HWND, SW_MAXIMIZE) };
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            return;
        }
        let (w, h) = match target_size(&s) {
            Some(v) => v,
            None => {
                // 没记过尺寸：只等窗口出来量一下，再居中
                for _ in 0..80 {
                    if let Some(hwnd) = find_main() {
                        let (cw, ch) = current_size(hwnd);
                        if let Some((x, y)) = center_of(cw, ch) {
                            place(hwnd, x, y, cw, ch);
                            return;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                return;
            }
        };
        let Some((x, y)) = center_of(w, h) else { return };
        for _ in 0..80 {
            if let Some(hwnd) = find_main() {
                place(hwnd, x, y, w, h);
                std::thread::sleep(std::time::Duration::from_millis(120));
                place(hwnd, x, y, w, h);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn current_size(hwnd: isize) -> (u32, u32) {
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetWindowRect(hwnd as HWND, &mut rect) };
        ((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32)
    }
}

/// 打开窗口后调用：先恢复上次的尺寸，再摆到屏幕正中
pub(crate) fn restore(win: &slint::Window, s: &Settings) {
    slint_apply(win, s);
}

/// ui.show() 时 winit 窗口还没真正创建，Slint 的 set_size / set_position 会被吞掉，
/// 所以另起一个线程轮询到真窗口出现，再用 Win32 摆一次（Windows 专有）
pub(crate) fn restore_deferred(ui: &AppWindow, s: Settings) {
    #[cfg(windows)]
    {
        let _ = ui;
        std::thread::spawn(move || win32::place_when_ready(s));
    }
    #[cfg(not(windows))]
    {
        let u = ui.as_weak();
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(0), move || {
            if let Some(u) = u.upgrade() {
                slint_apply(u.window(), &s);
            }
        });
        Box::leak(Box::new(timer));
    }
}

/// 关闭前调用：把当前尺寸写回配置。最大化状态下保留上次的普通尺寸，
/// 下次还是按最大化打开，取消最大化时回到那个普通尺寸。
pub(crate) fn capture(win: &slint::Window) {
    let maxed = win.is_maximized();
    let size = win.size();
    let mut cfg = Settings::load();
    if !maxed && size.width >= MIN_W && size.height >= MIN_H {
        cfg.launcher_w = size.width;
        cfg.launcher_h = size.height;
    }
    cfg.launcher_max = maxed;
    let _ = cfg.save();
}

pub(crate) fn handle_close_request(u: &AppWindow) -> slint::CloseRequestResponse {
    if let Some(msg) = crate::ui::resource::busy_message(u) {
        u.set_toast_text(msg.into());
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if u.get_del_busy() {
        u.set_toast_text(SharedString::from(
            "正在备份并删除版本，请等待完成后再关闭启动器",
        ));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if u.get_mod_batch_busy() {
        u.set_toast_text(SharedString::from(
            "正在执行 Mod 批量更新或回滚，请等待完成后再关闭启动器",
        ));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if u.get_clone_busy() || crate::ui::version::cloning::busy() {
        u.set_toast_text(SharedString::from(
            "正在克隆实例，请等待完成或取消后再关闭启动器",
        ));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if u.get_saves_busy() || crate::ui::version::saves::busy() {
        u.set_toast_text(SharedString::from(
            "正在执行存档操作，请等待完成或取消后再关闭启动器",
        ));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if u.get_upgrade_busy() || crate::ui::version::upgrade::busy() {
        u.set_toast_text(SharedString::from(
            "正在升级整合包，请等待完成或取消后再关闭启动器",
        ));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if u.get_health_busy() || crate::ui::version::health::busy() {
        u.set_toast_text(SharedString::from("正在检查或修复实例，请等待完成或取消后再关闭启动器"));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    if crate::ui::mods::bisect::busy() && !crate::ui::mods::bisect::exit_with_record_allowed() {
        u.set_toast_text(SharedString::from("辅助排错事务未完成，请恢复原始状态或明确保留恢复记录后再退出"));
        u.set_show_toast(true);
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    capture(u.window());
    slint::CloseRequestResponse::HideWindow
}

/// 系统级关闭（Alt+F4、任务栏右键关闭）走这里；自绘的关闭按钮在 ui/shell.rs 里单独调 capture
pub(crate) fn watch_close(ui: &AppWindow) {
    let u = ui.as_weak();
    ui.window().on_close_requested(move || {
        if let Some(u) = u.upgrade() {
            handle_close_request(&u)
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
}
