//! Non-destructive suppression of native Windows 10/11 toast popup banners.
//!
//! Uses a lightweight out-of-context `SetWinEventHook` (`EVENT_OBJECT_SHOW`)
//! targeting the native Shell Experience Host toast `CoreWindow` (`New notification`).
//! Restores cleanly on exit without modifying permanent registry settings.

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use tracing::{debug, info};
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetClassNameW, GetMessageW, GetWindowRect, GetWindowTextW,
        PostThreadMessageW, ShowWindow, TranslateMessage, EVENT_OBJECT_SHOW, MSG, OBJID_WINDOW,
        SW_HIDE, WINEVENT_OUTOFCONTEXT, WM_QUIT,
    };

    /// Guard that hides native Windows 10/11 toast banners while alive.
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
        /// Spawn the background `WinEvent` hook thread.
        #[must_use]
        pub fn start() -> Self {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let flag_clone = Arc::clone(&stop_flag);
            let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();

            let worker = std::thread::Builder::new()
                .name("native-toast-suppressor".to_owned())
                .spawn(move || {
                    // SAFETY: `GetCurrentThreadId` is always safe.
                    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                    let _ = tid_tx.send(tid);

                    // SAFETY: Out-of-context WinEvent hook does not inject DLLs into other processes.
                    let hook = unsafe {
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

                    if hook.is_invalid() {
                        return;
                    }
                    info!("native Windows toast UI suppression hook active");

                    let mut msg = MSG::default();
                    // SAFETY: Standard Win32 message loop for the hook thread.
                    unsafe {
                        while !flag_clone.load(Ordering::Relaxed)
                            && GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool()
                        {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let _ = UnhookWinEvent(hook);
                    }
                    debug!("native Windows toast UI suppression hook stopped");
                })
                .ok();

            let thread_id = tid_rx.recv().unwrap_or(0);
            Self {
                stop_flag,
                thread_id,
                worker,
            }
        }
    }

    impl Drop for NativeToastSuppressor {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::Relaxed);
            if self.thread_id != 0 {
                // SAFETY: Posting `WM_QUIT` to our own hook thread wakes `GetMessageW`.
                unsafe {
                    let _ = PostThreadMessageW(
                        self.thread_id,
                        WM_QUIT,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }

    unsafe extern "system" fn win_event_proc(
        _hook: HWINEVENTHOOK,
        _event: u32,
        hwnd: HWND,
        id_object: i32,
        _id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if id_object != OBJID_WINDOW.0 || hwnd.0.is_null() {
            return;
        }
        if is_native_windows_toast_window(hwnd) {
            // SAFETY: Hiding the native Shell toast banner window.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            debug!("suppressed native Windows toast popup window");
        }
    }

    fn is_native_windows_toast_window(hwnd: HWND) -> bool {
        let mut class_buf = [0u16; 128];
        let mut title_buf = [0u16; 128];
        // SAFETY: Valid fixed-size UTF-16 buffers passed to Win32 queries.
        let (class_len, title_len) = unsafe {
            (
                GetClassNameW(hwnd, &mut class_buf) as usize,
                GetWindowTextW(hwnd, &mut title_buf) as usize,
            )
        };
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);
        if class_name != "Windows.UI.Core.CoreWindow" {
            return false;
        }

        let title = String::from_utf16_lossy(&title_buf[..title_len]);
        let title_matches = title.eq_ignore_ascii_case("New notification")
            || title.eq_ignore_ascii_case("Windows Shell Experience Host");
        if !title_matches {
            return false;
        }

        let mut rect = RECT::default();
        // SAFETY: Valid `RECT` pointer.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return false;
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        // Native Windows 10/11 toast popups are ~360-440px wide and < 460px tall
        // (excluding Action Center panel which spans full monitor height).
        (250..=520).contains(&w) && (60..=480).contains(&h)
    }
}

#[cfg(windows)]
pub use imp::NativeToastSuppressor;
