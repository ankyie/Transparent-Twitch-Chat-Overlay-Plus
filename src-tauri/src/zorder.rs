//! Keeps overlays above games that make themselves "always on top".
//!
//! Overlays are WS_EX_TOPMOST, which beats normal borderless games. Some games
//! (e.g. Cyberpunk 2077) also flag their own window TOPMOST whenever they gain
//! focus, which puts them above every other topmost window, including the overlays.
//! They drop the flag again when they lose focus.
//!
//! A tiny background thread watches the foreground window. When it belongs to
//! another process, is TOPMOST, covers an overlay and sits above it in the
//! z-order, the overlay is raised back to the top of the topmost band once,
//! without activating it. The game keeps focus and input. Nothing happens for
//! games that don't do this, so they behave exactly as before.
//!
//! Games in real (exclusive) fullscreen are left on top by default: an overlay
//! covering them makes the game drop out of fullscreen and minimise.

use crate::config::{b, AppState};
use crate::windows::OVERLAY_PREFIX;
use tauri::AppHandle;

#[cfg(windows)]
pub fn start(app: AppHandle) {
    use std::time::Duration;
    use tauri::Manager;
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
        GetWindowThreadProcessId, IsWindowVisible, SetWindowPos, GWL_EXSTYLE, GW_HWNDPREV,
        HWND_TOPMOST, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
        SWP_NOSIZE, WS_EX_TOPMOST,
    };

    // Shell UI (taskbar, Alt+Tab, Start, flyouts) is also topmost and in the
    // foreground while open; overlays must stay below it.
    const SHELL_CLASSES: &[&str] = &[
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "XamlExplorerHostIslandWindow",
        "Windows.UI.Core.CoreWindow",
        "MultitaskingViewFrame",
        "TaskSwitcherWnd",
        "ForegroundStaging",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "Xaml_WindowedPopupClass",
        "#32768", // context menus
    ];

    fn class_name(h: HWND) -> String {
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn rect(h: HWND) -> Option<RECT> {
        let mut r: RECT = unsafe { std::mem::zeroed() };
        (unsafe { GetWindowRect(h, &mut r) } != 0).then_some(r)
    }

    fn overlaps(a: &RECT, b: &RECT) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    /// True while the foreground app holds Direct3D exclusive fullscreen.
    /// Borderless / windowed games report QUNS_BUSY instead.
    fn exclusive_fullscreen() -> bool {
        let mut state = 0;
        let hr = unsafe { SHQueryUserNotificationState(&mut state) };
        hr >= 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN
    }

    /// Is `other` above `ov` in the z-order?
    fn is_above(ov: HWND, other: HWND) -> bool {
        let mut h = unsafe { GetWindow(ov, GW_HWNDPREV) };
        let mut guard = 0;
        while !h.is_null() && guard < 4096 {
            if h == other {
                return true;
            }
            h = unsafe { GetWindow(h, GW_HWNDPREV) };
            guard += 1;
        }
        false
    }

    /// The foreground window if it is a foreign, TOPMOST, non-shell window that
    /// overlays should be raised above.
    fn topmost_game(my_pid: u32, above_exclusive: bool) -> Option<HWND> {
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() {
            return None;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(fg, &mut pid) };
        if pid == 0 || pid == my_pid {
            return None;
        }
        let ex = unsafe { GetWindowLongPtrW(fg, GWL_EXSTYLE) } as u32;
        if ex & WS_EX_TOPMOST == 0 {
            return None; // normal window: our topmost overlays are already above it
        }
        if SHELL_CLASSES.contains(&class_name(fg).as_str()) {
            return None;
        }
        if !above_exclusive && exclusive_fullscreen() {
            return None;
        }
        Some(fg)
    }

    let my_pid = std::process::id();

    std::thread::spawn(move || {
        // Only act once the same window qualified on two ticks in a row, so a game
        // that is still switching into exclusive fullscreen is never disturbed.
        let mut pending: usize = 0;
        loop {
            std::thread::sleep(Duration::from_millis(150));

            let (enabled, above_exclusive) = {
                let st = app.state::<AppState>();
                let Ok(cfg) = st.cfg.lock() else { return };
                let set = &cfg.settings;
                (
                    b(set, "keepAboveGames", true) && !b(set, "allHidden", false),
                    b(set, "keepAboveExclusive", false),
                )
            };
            let found = if enabled { topmost_game(my_pid, above_exclusive) } else { None };
            let Some(fg) = found else {
                pending = 0;
                continue;
            };
            if pending != fg as usize {
                pending = fg as usize;
                continue;
            }
            let Some(fg_rect) = rect(fg) else { continue };

            // Config mutex is NOT held here (see windows.rs).
            for (label, win) in app.webview_windows() {
                if !label.starts_with(OVERLAY_PREFIX) {
                    continue;
                }
                let Ok(h) = win.hwnd() else { continue };
                let ov = h.0 as HWND;
                if unsafe { IsWindowVisible(ov) } == 0 {
                    continue;
                }
                let Some(ov_rect) = rect(ov) else { continue };
                if overlaps(&fg_rect, &ov_rect) && is_above(ov, fg) {
                    // Async: never block on the UI thread; NOACTIVATE: the game keeps focus.
                    unsafe {
                        SetWindowPos(
                            ov,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
                        )
                    };
                }
            }
        }
    });
}

#[cfg(not(windows))]
pub fn start(_app: AppHandle) {}
