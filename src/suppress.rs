//! Non-destructive suppression of native Windows 10/11 toast popup banners.
//!
//! Uses out-of-context `SetWinEventHook` hooks (`EVENT_OBJECT_CREATE`..=`EVENT_OBJECT_SHOW`
//! and `EVENT_OBJECT_LOCATIONCHANGE`..=`EVENT_OBJECT_NAMECHANGE`), an immediate startup
//! `EnumWindows` sweep, and a lightweight periodic timer backstop targeting native
//! `ShellExperienceHost.exe` toast `CoreWindow` popups.
//!
//! Restores cleanly on exit without modifying permanent Windows registry settings
//! (preserving `wpndatabase.db` notification delivery while blocking native popups).

/// Returns `true` if the executable path belongs to Windows Shell Experience Host.
#[must_use]
pub fn is_shell_experience_host_path(path: &str) -> bool {
    path.rsplit(['\\', '/'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("ShellExperienceHost.exe"))
}

/// Returns `true` if the window title explicitly identifies a Windows native toast banner.
#[must_use]
pub fn is_known_toast_title(title: &str) -> bool {
    title.trim().eq_ignore_ascii_case("New notification")
}

/// Returns `true` if the title belongs to a non-toast Shell Experience Host flyout.
///
/// Excludes Action Center, Notification Center, Quick Settings, Volume, Network, Clock,
/// Battery, Start/Search, and the generic/empty uninitialized host title.
#[must_use]
pub fn is_excluded_shell_flyout_title(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return true;
    }
    [
        "Windows Shell Experience Host",
        "Action center",
        "Notification Center",
        "Control Center",
        "Quick settings",
        "Volume Control",
        "Network Connections",
        "Date and Time Information",
        "Battery Information",
        "Jump List",
        "Clock",
        "Calendar",
        "Start",
        "Search",
    ]
    .iter()
    .any(|excluded| trimmed.eq_ignore_ascii_case(excluded))
}

/// DPI-aware geometry check distinguishing toast banners from full-height Action Center panels.
#[must_use]
pub const fn is_toast_geometry(width: i32, height: i32, monitor_height: i32) -> bool {
    let valid_size = width >= 220 && width <= 1100 && height >= 48 && height <= 720;
    if !valid_size {
        return false;
    }
    if monitor_height > 0 {
        // Action Center spans the full monitor height; native toasts occupy < 55%.
        height * 100 < monitor_height * 55
    } else {
        true
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use tracing::{debug, info, warn};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Threading::{
        GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, EnumWindows, GetClassNameW, GetMessageW, GetWindowLongPtrW,
        GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, KillTimer,
        PostThreadMessageW, SetTimer, SetWindowPos, ShowWindow, TranslateMessage,
        EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, GWL_EXSTYLE,
        HWND_BOTTOM, MSG, OBJID_WINDOW, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
        SWP_NOSIZE, SW_HIDE, WINEVENT_OUTOFCONTEXT, WM_QUIT, WM_TIMER, WS_EX_NOACTIVATE,
        WS_EX_TOPMOST,
    };

    use super::{
        is_excluded_shell_flyout_title, is_known_toast_title, is_shell_experience_host_path,
        is_toast_geometry,
    };

    const SWEEP_TIMER_INTERVAL_MS: u32 = 150;

    /// Guard that actively shuts and prevents native Windows 10/11 toast banners while alive.
    pub struct NativeToastSuppressor {
        stop_flag: Arc<AtomicBool>,
        thread_id: u32,
        worker: Option<JoinHandle<()>>,
    }

    impl std::fmt::Debug for NativeToastSuppressor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("NativeToastSuppressor")
                .field("thread_id", &self.thread_id)
                .finish_non_exhaustive()
        }
    }

    impl NativeToastSuppressor {
        /// Spawn the background `WinEvent` hook + sweep thread and immediately shut any
        /// currently visible native Windows toast popups.
        ///
        /// # Errors
        /// Returns an error if the suppressor thread or `WinEvent` hooks fail to initialize.
        pub fn start() -> Result<Self, String> {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let flag_clone = Arc::clone(&stop_flag);
            let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<u32, String>>();

            let worker = std::thread::Builder::new()
                .name("native-toast-suppressor".to_owned())
                .spawn(move || {
                    // SAFETY: `GetCurrentThreadId` is always safe.
                    let tid = unsafe { GetCurrentThreadId() };

                    // Immediately hide any native Windows toast already visible at startup.
                    suppress_existing_native_toasts();

                    // SAFETY: Out-of-context WinEvent hooks do not inject DLLs into other processes.
                    // Hook `EVENT_OBJECT_SHOW` (not `EVENT_OBJECT_CREATE`) so hidden/pre-warmed
                    // Action Center / Notification Center CoreWindows are never touched before layout.
                    let hook_lifecycle = unsafe {
                        SetWinEventHook(
                            EVENT_OBJECT_SHOW,
                            EVENT_OBJECT_SHOW,
                            None,
                            Some(win_event_proc),
                            0,
                            0,
                            WINEVENT_OUTOFCONTEXT,
                        )
                    };
                    if hook_lifecycle.is_invalid() {
                        let _ = init_tx.send(Err(
                            "SetWinEventHook(EVENT_OBJECT_SHOW) failed".to_owned(),
                        ));
                        return;
                    }

                    // SAFETY: Second out-of-context hook catches XAML reposition/reuse events.
                    let hook_updates = unsafe {
                        SetWinEventHook(
                            EVENT_OBJECT_LOCATIONCHANGE,
                            EVENT_OBJECT_NAMECHANGE,
                            None,
                            Some(win_event_proc),
                            0,
                            0,
                            WINEVENT_OUTOFCONTEXT,
                        )
                    };
                    if hook_updates.is_invalid() {
                        warn!("secondary WinEvent hook (LOCATIONCHANGE..NAMECHANGE) failed; relying on primary hook + timer sweep");
                    }

                    // SAFETY: Thread-local timer (NULL HWND) delivers `WM_TIMER` to this loop.
                    let timer_id = unsafe { SetTimer(HWND::default(), 0, SWEEP_TIMER_INTERVAL_MS, None) };

                    info!("native Windows toast suppression active (WinEvent hooks + sweep)");
                    let _ = init_tx.send(Ok(tid));

                    let mut msg = MSG::default();
                    // SAFETY: Standard Win32 message loop for the hook thread.
                    unsafe {
                        while !flag_clone.load(Ordering::Relaxed)
                            && GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool()
                        {
                            if msg.message == WM_TIMER {
                                suppress_existing_native_toasts();
                                continue;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if timer_id != 0 {
                            let _ = KillTimer(HWND::default(), timer_id);
                        }
                        let _ = UnhookWinEvent(hook_lifecycle);
                        if !hook_updates.is_invalid() {
                            let _ = UnhookWinEvent(hook_updates);
                        }
                    }
                    debug!("native Windows toast suppression stopped");
                })
                .map_err(|e| format!("failed to spawn native toast suppressor thread: {e}"))?;

            let thread_id = init_rx.recv().map_err(|_| {
                "native toast suppressor thread exited before initialization".to_owned()
            })??;

            Ok(Self {
                stop_flag,
                thread_id,
                worker: Some(worker),
            })
        }
    }

    impl Drop for NativeToastSuppressor {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::Relaxed);
            if self.thread_id != 0 {
                // SAFETY: Posting `WM_QUIT` to our own hook thread wakes `GetMessageW`.
                unsafe {
                    let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    /// Enumerate all top-level windows and immediately shut any visible native Windows toast.
    fn suppress_existing_native_toasts() {
        // SAFETY: `enum_windows_proc` only inspects handles and hides matching native toasts.
        unsafe {
            let _ = EnumWindows(Some(enum_windows_proc), LPARAM(0));
        }
    }

    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        // SAFETY: `IsWindowVisible` is safe for any HWND reported by `EnumWindows`.
        if unsafe { IsWindowVisible(hwnd) }.as_bool() && is_native_windows_toast_window(hwnd) {
            suppress_window(hwnd);
        }
        BOOL(1)
    }

    unsafe extern "system" fn win_event_proc(
        _hook: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        id_object: i32,
        _id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if id_object != OBJID_WINDOW.0 || hwnd.0.is_null() {
            return;
        }
        // Only act on visible windows (or windows being shown) so hidden/pre-warmed
        // Action Center / Notification Center CoreWindows are never disturbed.
        // SAFETY: `IsWindowVisible` is safe for any HWND reported by WinEvent hooks.
        if event != EVENT_OBJECT_SHOW && !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return;
        }
        if is_native_windows_toast_window(hwnd) {
            suppress_window(hwnd);
        }
    }

    fn suppress_window(hwnd: HWND) {
        // SAFETY: Hiding and moving the native Shell toast banner off-screen prevents
        // ShellExperienceHost animations from re-exposing it on the desktop.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                -32_000,
                -32_000,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_HIDEWINDOW | SWP_NOOWNERZORDER,
            );
        }
        debug!("suppressed native Windows toast popup window");
    }

    fn is_native_windows_toast_window(hwnd: HWND) -> bool {
        let mut class_buf = [0u16; 128];
        // SAFETY: Valid fixed-size UTF-16 buffer passed to `GetClassNameW`.
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) } as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);
        if class_name != "Windows.UI.Core.CoreWindow" {
            return false;
        }

        if !is_owned_by_shell_experience_host(hwnd) {
            return false;
        }

        let mut title_buf = [0u16; 128];
        // SAFETY: Valid fixed-size UTF-16 buffer passed to `GetWindowTextW`.
        let title_len = unsafe { GetWindowTextW(hwnd, &mut title_buf) } as usize;
        let title = String::from_utf16_lossy(&title_buf[..title_len]);

        if is_excluded_shell_flyout_title(&title) {
            return false;
        }

        let (w, h, mon_h) = window_and_monitor_size(hwnd);
        if !is_toast_geometry(w, h, mon_h) {
            return false;
        }

        if is_known_toast_title(&title) {
            return true;
        }

        // Locale-independent fallback for non-English Windows installations:
        // only match ShellExperienceHost CoreWindows with toast banner geometry AND
        // non-activating topmost banner styles so Action Center / Notification Center
        // and interactive flyouts are never suppressed.
        has_toast_banner_ex_style(hwnd)
    }

    fn has_toast_banner_ex_style(hwnd: HWND) -> bool {
        // SAFETY: `GetWindowLongPtrW` is safe for any valid HWND.
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        (ex_style & WS_EX_TOPMOST.0) != 0 && (ex_style & WS_EX_NOACTIVATE.0) != 0
    }

    fn is_owned_by_shell_experience_host(hwnd: HWND) -> bool {
        let mut pid = 0u32;
        // SAFETY: Valid pointer to `pid`.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            return false;
        }

        // SAFETY: Limited read-only process query handle; closed immediately below.
        let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return false;
        };

        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: Valid buffer and length pointer for `QueryFullProcessImageNameW`.
        let queried = unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        // SAFETY: Closing valid handle opened above.
        unsafe {
            let _ = CloseHandle(handle);
        }

        if queried.is_err() {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        is_shell_experience_host_path(&path)
    }

    fn window_and_monitor_size(hwnd: HWND) -> (i32, i32, i32) {
        let mut rect = RECT::default();
        // SAFETY: Valid `RECT` pointer.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return (0, 0, 0);
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;

        let mut mon_h = 0;
        // SAFETY: Standard monitor query for the window's host display.
        unsafe {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if !hmon.is_invalid() {
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..MONITORINFO::default()
                };
                if GetMonitorInfoW(hmon, &mut info).as_bool() {
                    mon_h = info.rcMonitor.bottom - info.rcMonitor.top;
                }
            }
        }
        (w, h, mon_h)
    }
}

#[cfg(windows)]
pub use imp::NativeToastSuppressor;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_shell_experience_host_process_paths() {
        assert!(is_shell_experience_host_path(
            r"C:\Windows\SystemApps\ShellExperienceHost_cw5n1h2txyewy\ShellExperienceHost.exe"
        ));
        assert!(is_shell_experience_host_path("shellexperiencehost.exe"));
        assert!(!is_shell_experience_host_path(r"C:\Windows\explorer.exe"));
        assert!(!is_shell_experience_host_path(
            r"C:\Program Files\Discord\Discord.exe"
        ));
    }

    #[test]
    fn distinguishes_toast_banners_from_action_center_and_flyouts() {
        assert!(is_known_toast_title("New notification"));
        assert!(!is_known_toast_title("Windows Shell Experience Host"));
        assert!(is_excluded_shell_flyout_title(
            "Windows Shell Experience Host"
        ));
        assert!(is_excluded_shell_flyout_title(""));
        assert!(is_excluded_shell_flyout_title("Action center"));
        assert!(is_excluded_shell_flyout_title("Notification Center"));
        assert!(is_excluded_shell_flyout_title("Quick settings"));
        assert!(!is_excluded_shell_flyout_title("New notification"));

        // Standard 100% DPI and 200% DPI toast banners on 1080p / 4K monitors
        assert!(is_toast_geometry(364, 140, 1080));
        assert!(is_toast_geometry(728, 280, 2160));
        // Full-height Action Center panel must NOT match
        assert!(!is_toast_geometry(396, 1040, 1080));
        assert!(!is_toast_geometry(100, 30, 1080));
    }
}
