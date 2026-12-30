//! Native Win32 topmost floating toast windows backed by `softbuffer` + `tiny-skia`.
//!
//! Features:
//! - `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED`
//! - Hardware-composited opacity fades via `SetLayeredWindowAttributes`
//! - Zero focus theft on spawn or button clicks; activates focus only when clicking a text input
//! - Interactive text inputs, expandable selection dropdowns, corner-bracket buttons, and hover pause
//! - Multi-toast stacking with smooth reflow and low idle CPU usage

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use thiserror::Error;
use tracing::{debug, info, warn};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_BACK, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetWindowLongPtrW, LoadCursorW, PeekMessageW, RegisterClassExW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow, CS_HREDRAW,
    CS_VREDRAW, GWL_EXSTYLE, HWND_TOPMOST, IDC_ARROW, MA_NOACTIVATE, MSG, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_CHAR, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::animation::{
    composite_organic_grid_or_init, composite_uniform_alpha_frame, composite_wipe_frame,
    compute_stack_positions, AnimEffect, AnimPhase, OrganicGridDecay, ToastAnimator,
};
use crate::config::{Config, ControlsVisibility, MonitorTarget};
use crate::font::FontEngine;
use crate::render::{
    copy_pixmap_to_premul_bgra, render_toast, HitTarget, PreparedAssets, ToastLayout, ToastUiState,
};
use crate::security::validate_protocol_uri;
use crate::toast::{ActivationType, ToastDuration, ToastNotification};

const WINDOW_CLASS_NAME: PCWSTR = w!("CustomNotificationToastWindow");
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Errors produced by the Win32 windowing subsystem.
#[derive(Debug, Error)]
pub enum WindowError {
    /// Win32 API failure.
    #[error("Win32 API error: {0}")]
    Win32(#[from] windows::core::Error),
    /// Surface / DIB initialization or presentation error.
    #[error("surface error: {0}")]
    Softbuffer(String),
    /// Font loading failed.
    #[error("font error: {0}")]
    Font(#[from] crate::font::FontError),
}

/// Reusable 32-bit top-down premultiplied BGRA DIB section for zero-allocation
/// `UpdateLayeredWindow` per-pixel alpha presentation.
struct LayeredSurface {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u32,
    width: u32,
    height: u32,
}

impl LayeredSurface {
    fn new(width: u32, height: u32) -> Result<Self, WindowError> {
        let mut surface = Self {
            mem_dc: HDC::default(),
            bitmap: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
        };
        surface.ensure_size(width, height)?;
        Ok(surface)
    }

    fn ensure_size(&mut self, width: u32, height: u32) -> Result<(), WindowError> {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h && !self.bits.is_null() {
            return Ok(());
        }
        self.release_gdi();

        // SAFETY: Standard Win32 DIB section allocation for a 32-bit top-down BGRA surface.
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                if !screen_dc.is_invalid() {
                    let _ = ReleaseDC(HWND::default(), screen_dc);
                }
                return Err(WindowError::Softbuffer(
                    "CreateCompatibleDC failed".to_owned(),
                ));
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..BITMAPINFOHEADER::default()
                },
                ..BITMAPINFO::default()
            };

            let mut raw_bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut raw_bits, None, 0);
            if !screen_dc.is_invalid() {
                let _ = ReleaseDC(HWND::default(), screen_dc);
            }

            let bitmap = match bitmap {
                Ok(bmp) if !bmp.is_invalid() && !raw_bits.is_null() => bmp,
                _ => {
                    let _ = DeleteDC(mem_dc);
                    return Err(WindowError::Softbuffer(
                        "CreateDIBSection failed".to_owned(),
                    ));
                }
            };

            let old_obj = SelectObject(mem_dc, bitmap);
            self.mem_dc = mem_dc;
            self.bitmap = bitmap;
            self.old_obj = old_obj;
            self.bits = raw_bits.cast::<u32>();
            self.width = w;
            self.height = h;
        }
        Ok(())
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        let len = (self.width as usize).saturating_mul(self.height as usize);
        if self.bits.is_null() || len == 0 {
            return &mut [];
        }
        // SAFETY: `self.bits` points to `width * height` `u32` pixels owned by `self.bitmap`.
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    fn present(&self, hwnd: HWND, x: i32, y: i32) {
        if self.mem_dc.is_invalid() || self.width == 0 || self.height == 0 {
            return;
        }
        let dst_pt = POINT { x, y };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: Valid layered HWND and premultiplied 32-bit BGRA memory DC.
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                HDC::default(),
                Some(&dst_pt),
                Some(&size),
                self.mem_dc,
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    fn release_gdi(&mut self) {
        // SAFETY: Restoring previous GDI object before deleting owned bitmap and DC.
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                    self.old_obj = HGDIOBJ::default();
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap);
                    self.bitmap = HBITMAP::default();
                }
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.width = 0;
        self.height = 0;
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        self.release_gdi();
    }
}

/// UI events forwarded from `wnd_proc` to `ToastManager`.
#[derive(Debug, Clone)]
enum UiEvent {
    MouseMove { hwnd: isize, x: f32, y: f32 },
    MouseLeave { hwnd: isize },
    LeftDown { hwnd: isize, x: f32, y: f32 },
    QuickDismiss { hwnd: isize },
    KeyChar { hwnd: isize, ch: char },
    KeyBackspace { hwnd: isize },
    KeyEnter { hwnd: isize },
    KeyEscape { hwnd: isize },
    NeedsRepaint { hwnd: isize },
}

thread_local! {
    static PENDING_EVENTS: RefCell<VecDeque<UiEvent>> = const { RefCell::new(VecDeque::new()) };
}

/// An active floating notification window.
struct ToastWindow {
    hwnd: HWND,
    surface: LayeredSurface,
    base_bgra: Vec<u32>,
    organic_grid: Option<OrganicGridDecay>,
    grid_seed: u64,
    toast: ToastNotification,
    assets: PreparedAssets,
    ui: ToastUiState,
    layout: ToastLayout,
    animator: ToastAnimator,
    rest_x: i32,
    dirty: bool,
    needs_present: bool,
    tracking_mouse: bool,
    last_alpha: u8,
    last_effect: Option<AnimEffect>,
    last_pos: (i32, i32),
    last_size: (u32, u32),
    controls_anim_from: f32,
    controls_anim_to: f32,
    controls_anim_start: Instant,
}

impl ToastWindow {
    fn create(
        toast: ToastNotification,
        assets: PreparedAssets,
        config: &Config,
        font: &mut FontEngine,
        rest_x: i32,
        rest_y: i32,
        now: Instant,
    ) -> Result<Self, WindowError> {
        let initial_controls = match config.layout.show_controls {
            ControlsVisibility::Always => 1.0,
            ControlsVisibility::Hover => 0.0,
            ControlsVisibility::Interactive => {
                if toast.is_interactive() {
                    1.0
                } else {
                    0.0
                }
            }
        };
        let mut ui = ToastUiState::from_toast(&toast);
        ui.controls_alpha = initial_controls;
        let (pixmap, layout) =
            render_toast(&toast, &assets, &ui, config, font).ok_or_else(|| {
                WindowError::Softbuffer("failed to allocate initial pixmap".to_owned())
            })?;

        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
        // SAFETY: `WINDOW_CLASS_NAME` is registered before creating any toast window.
        let hwnd = unsafe {
            let hinstance = GetModuleHandleW(None)?;
            CreateWindowExW(
                ex_style,
                WINDOW_CLASS_NAME,
                w!("Custom Notification"),
                WS_POPUP,
                rest_x,
                rest_y,
                layout.width as i32,
                layout.height as i32,
                None,
                None,
                hinstance,
                None,
            )?
        };

        let mut base_bgra = vec![0u32; (pixmap.width() * pixmap.height()) as usize];
        copy_pixmap_to_premul_bgra(&pixmap, &mut base_bgra);
        let surface = LayeredSurface::new(pixmap.width(), pixmap.height())?;

        let lifetime_ms = match toast.duration {
            ToastDuration::Short => config.behavior.default_duration_ms,
            ToastDuration::Long => config.behavior.long_duration_ms,
        };
        let animator = ToastAnimator::new(
            rest_y as f32,
            Duration::from_millis(lifetime_ms),
            config.position.anchor,
            config.animation.clone(),
            now,
        );
        let initial_frame = animator.sample(now);
        let init_x = rest_x + initial_frame.offset_x.round() as i32;
        let init_y = rest_y + initial_frame.offset_y.round() as i32;
        let grid_seed = toast.id ^ (hwnd.0 as usize as u64) ^ 0xA5A5_5A5A_1234_5678;

        let mut window = Self {
            hwnd,
            surface,
            base_bgra,
            organic_grid: None,
            grid_seed,
            toast,
            assets,
            ui,
            layout,
            animator,
            rest_x,
            dirty: false,
            needs_present: true,
            tracking_mouse: false,
            last_alpha: 255,
            last_effect: None,
            last_pos: (init_x, init_y),
            last_size: (pixmap.width(), pixmap.height()),
            controls_anim_from: initial_controls,
            controls_anim_to: initial_controls,
            controls_anim_start: now,
        };

        window.apply_frame(initial_frame);

        // SAFETY: Valid topmost layered HWND; show without activating or stealing focus.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                init_x,
                init_y,
                window.last_size.0 as i32,
                window.last_size.1 as i32,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }

        Ok(window)
    }

    fn rerender(&mut self, config: &Config, font: &mut FontEngine) -> Result<bool, WindowError> {
        let Some((pixmap, layout)) =
            render_toast(&self.toast, &self.assets, &self.ui, config, font)
        else {
            return Ok(false);
        };
        let w = pixmap.width();
        let h = pixmap.height();
        let size_changed = (w, h) != self.last_size;
        self.layout = layout;
        self.base_bgra.resize((w * h) as usize, 0);
        copy_pixmap_to_premul_bgra(&pixmap, &mut self.base_bgra);
        self.surface.ensure_size(w, h)?;
        if size_changed {
            self.last_size = (w, h);
            self.organic_grid = None;
        }
        self.dirty = false;
        self.needs_present = true;
        Ok(size_changed)
    }

    fn apply_frame(&mut self, frame: crate::animation::AnimFrame) {
        let px = self.rest_x + frame.offset_x.round() as i32;
        let py = frame.screen_y.round() as i32 + frame.offset_y.round() as i32;
        let pos_changed = (px, py) != self.last_pos;
        let w = self.last_size.0 as usize;
        let h = self.last_size.1 as usize;

        let pixels_changed = match frame.effect {
            AnimEffect::Wipe {
                white_scale,
                content_scale,
            } => {
                composite_wipe_frame(
                    &self.base_bgra,
                    self.surface.pixels_mut(),
                    w,
                    h,
                    white_scale,
                    content_scale,
                );
                true
            }
            AnimEffect::OrganicGrid { elapsed_secs } => {
                composite_organic_grid_or_init(
                    &mut self.organic_grid,
                    self.grid_seed,
                    &self.base_bgra,
                    self.surface.pixels_mut(),
                    w,
                    h,
                    elapsed_secs,
                );
                true
            }
            AnimEffect::Uniform => {
                let needs_recomposite = self.needs_present
                    || self.last_effect != Some(AnimEffect::Uniform)
                    || frame.alpha_u8 != self.last_alpha;
                if needs_recomposite {
                    composite_uniform_alpha_frame(
                        &self.base_bgra,
                        self.surface.pixels_mut(),
                        frame.alpha_u8,
                    );
                    true
                } else {
                    false
                }
            }
        };

        self.last_alpha = frame.alpha_u8;
        self.last_effect = Some(frame.effect);

        if pixels_changed || self.needs_present {
            self.last_pos = (px, py);
            self.needs_present = false;
            self.surface.present(self.hwnd, px, py);
        } else if pos_changed {
            self.last_pos = (px, py);
            // SAFETY: Valid topmost toast HWND; move without redrawing pixels.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    px,
                    py,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOSIZE,
                );
            }
        }
    }

    fn tick_controls_animation(&mut self, now: Instant, visibility: ControlsVisibility) -> bool {
        const CONTROLS_ANIM_DURATION_SECS: f32 = 0.18;

        let target = match visibility {
            ControlsVisibility::Always => 1.0_f32,
            ControlsVisibility::Hover => {
                if self.ui.hovered || self.ui.menu_open {
                    1.0_f32
                } else {
                    0.0_f32
                }
            }
            ControlsVisibility::Interactive => {
                if self.toast.is_interactive() || self.ui.hovered || self.ui.menu_open {
                    1.0_f32
                } else {
                    0.0_f32
                }
            }
        };

        if (target - self.controls_anim_to).abs() > f32::EPSILON {
            self.controls_anim_from = self.ui.controls_alpha;
            self.controls_anim_to = target;
            self.controls_anim_start = now;
        }

        if (self.ui.controls_alpha - self.controls_anim_to).abs() <= 0.002 {
            if (self.ui.controls_alpha - self.controls_anim_to).abs() > f32::EPSILON {
                self.ui.controls_alpha = self.controls_anim_to;
                self.dirty = true;
            }
            return false;
        }

        let elapsed = now
            .saturating_duration_since(self.controls_anim_start)
            .as_secs_f32();
        let raw_t = (elapsed / CONTROLS_ANIM_DURATION_SECS).clamp(0.0, 1.0);
        let inv = 1.0 - raw_t;
        let eased = 1.0 - inv * inv * inv;
        let next =
            self.controls_anim_from + (self.controls_anim_to - self.controls_anim_from) * eased;

        if (next - self.ui.controls_alpha).abs() > 0.001 || raw_t >= 1.0 {
            self.ui.controls_alpha = if raw_t >= 1.0 {
                self.controls_anim_to
            } else {
                next
            };
            self.dirty = true;
        }

        raw_t < 1.0
    }

    fn allow_keyboard_focus(&self) {
        // SAFETY: Valid HWND; temporarily allow activation so user can type into input box.
        unsafe {
            let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let cleared = ex & !(WS_EX_NOACTIVATE.0 as isize);
            let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, cleared);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(self.hwnd);
        }
    }
}

impl Drop for ToastWindow {
    fn drop(&mut self) {
        // SAFETY: `self.hwnd` is owned exclusively by this `ToastWindow`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Orchestrates multiple stacked toast windows, animations, input, and lifecycle.
pub struct ToastManager {
    config: Config,
    font: FontEngine,
    active: Vec<ToastWindow>,
    queue: VecDeque<(ToastNotification, Option<PreparedAssets>)>,
}

impl std::fmt::Debug for ToastManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToastManager")
            .field("active_count", &self.active.len())
            .field("queued_count", &self.queue.len())
            .finish_non_exhaustive()
    }
}

impl ToastManager {
    /// Initialize Win32 DPI awareness, register window class, and load fonts.
    ///
    /// # Errors
    /// Returns [`WindowError`] if font loading or Win32 class registration fails.
    pub fn new(config: Config) -> Result<Self, WindowError> {
        enable_dpi_awareness();
        register_window_class()?;
        let font = FontEngine::load(&config.font)?;
        info!(
            font_path = ?font.source_path(),
            width = config.position.width,
            anchor = ?config.position.anchor,
            "initialized custom notification renderer"
        );
        Ok(Self {
            config,
            font,
            active: Vec::new(),
            queue: VecDeque::new(),
        })
    }

    /// Enqueue a notification to display as soon as a stack slot is available.
    pub fn push(&mut self, toast: ToastNotification) {
        if self.config.is_app_muted(&toast.app_id, &toast.app_name) {
            debug!(app = %toast.app_name, "ignoring notification from muted app");
            return;
        }
        self.queue.push_back((toast, None));
    }

    /// Enqueue a notification with pre-built in-memory assets (used by demo mode).
    pub fn push_with_assets(&mut self, toast: ToastNotification, assets: PreparedAssets) {
        self.queue.push_back((toast, Some(assets)));
    }

    /// Run the Win32 message + animation loop.
    ///
    /// When `exit_when_idle` is `true`, returns cleanly once all queued and active
    /// toasts have finished fading out (used for `--demo` and single-toast previews).
    ///
    /// # Errors
    /// Returns [`WindowError`] if window creation or blitting fails.
    pub fn run(
        &mut self,
        incoming: Option<&Receiver<ToastNotification>>,
        exit_when_idle: bool,
    ) -> Result<(), WindowError> {
        let frame_interval =
            Duration::from_secs_f64(1.0 / f64::from(self.config.animation.fps.max(15)));

        loop {
            // 1. Drain newly arrived notifications from background listeners / IPC.
            if let Some(rx) = incoming {
                loop {
                    match rx.try_recv() {
                        Ok(toast) => self.push(toast),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            if exit_when_idle && self.active.is_empty() && self.queue.is_empty() {
                                return Ok(());
                            }
                            break;
                        }
                    }
                }
            }

            // 2. Spawn queued toasts up to `max_visible`.
            let now = Instant::now();
            self.drain_queue(now)?;

            // 3. Pump all pending Win32 messages without blocking.
            pump_win32_messages();
            self.process_ui_events(now)?;

            // 4. Advance animations and remove finished windows.
            let mut any_animating = false;
            let mut removed_any = false;
            let mut idx = 0;
            while idx < self.active.len() {
                let pause = (self.config.behavior.pause_on_hover && self.active[idx].ui.hovered)
                    || self.active[idx].ui.focused_input.is_some()
                    || self.active[idx].ui.expanded_selection.is_some();

                if self.active[idx].tick_controls_animation(now, self.config.layout.show_controls) {
                    any_animating = true;
                }

                if self.active[idx].dirty
                    && self.active[idx].rerender(&self.config, &mut self.font)?
                {
                    self.reflow_stack(now);
                }

                let frame = self.active[idx].animator.tick(now, pause);
                self.active[idx].apply_frame(frame);

                if frame.phase == AnimPhase::Finished {
                    self.active.remove(idx);
                    removed_any = true;
                } else {
                    if self.active[idx].animator.is_animating() {
                        any_animating = true;
                    }
                    idx += 1;
                }
            }

            if removed_any {
                self.reflow_stack(now);
                self.drain_queue(now)?;
            }

            if exit_when_idle && self.active.is_empty() && self.queue.is_empty() {
                return Ok(());
            }

            // 5. Sleep cleanly so idle CPU stays near 0%.
            let sleep_dur = if any_animating {
                frame_interval
            } else if self.active.is_empty() {
                Duration::from_millis(60)
            } else {
                Duration::from_millis(32)
            };
            std::thread::sleep(sleep_dur);
        }
    }

    fn drain_queue(&mut self, now: Instant) -> Result<(), WindowError> {
        while self.active.len() < self.config.position.max_visible {
            let Some((toast, prebuilt)) = self.queue.pop_front() else {
                break;
            };
            let assets =
                prebuilt.unwrap_or_else(|| PreparedAssets::from_toast(&toast, &self.config));
            let ui = ToastUiState::from_toast(&toast);
            let preview_layout =
                ToastLayout::compute(&toast, &assets, &ui, &self.config, &self.font);

            let mut heights: Vec<u32> = self.active.iter().map(|w| w.layout.height).collect();
            heights.push(preview_layout.height);

            let mon_rect = get_target_monitor_rect(&self.config.position.monitor);
            let positions = compute_stack_positions(
                mon_rect,
                self.config.position.width,
                &heights,
                self.config.position.anchor,
                self.config.position.stack_direction,
                self.config.position.margin_x,
                self.config.position.margin_y,
                self.config.position.stack_gap,
            );
            let (rest_x, rest_y) = positions.last().copied().unwrap_or((100, 36));

            let win = ToastWindow::create(
                toast,
                assets,
                &self.config,
                &mut self.font,
                rest_x,
                rest_y,
                now,
            )?;
            self.active.push(win);
            self.reflow_stack(now);
        }
        Ok(())
    }

    fn reflow_stack(&mut self, now: Instant) {
        if self.active.is_empty() {
            return;
        }
        let heights: Vec<u32> = self.active.iter().map(|w| w.layout.height).collect();
        let mon_rect = get_target_monitor_rect(&self.config.position.monitor);
        let positions = compute_stack_positions(
            mon_rect,
            self.config.position.width,
            &heights,
            self.config.position.anchor,
            self.config.position.stack_direction,
            self.config.position.margin_x,
            self.config.position.margin_y,
            self.config.position.stack_gap,
        );
        for (win, (tx, ty)) in self.active.iter_mut().zip(positions) {
            win.rest_x = tx;
            win.animator.set_target_y(ty as f32, now);
        }
    }

    fn process_ui_events(&mut self, now: Instant) -> Result<(), WindowError> {
        let events: Vec<UiEvent> = PENDING_EVENTS.with(|q| q.borrow_mut().drain(..).collect());
        let allowed_protocols = self.config.behavior.allowed_protocols.clone();
        let mut need_reflow = false;

        for event in events {
            match event {
                UiEvent::MouseMove { hwnd, x, y } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        if !win.tracking_mouse {
                            request_mouse_leave_tracking(win.hwnd);
                            win.tracking_mouse = true;
                        }
                        let target = win.layout.hit_test(x, y);
                        if !win.ui.hovered || win.ui.hovered_target != Some(target) {
                            win.ui.hovered = true;
                            win.ui.hovered_target = Some(target);
                            win.dirty = true;
                        }
                    }
                }
                UiEvent::MouseLeave { hwnd } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        win.tracking_mouse = false;
                        if win.ui.hovered || win.ui.hovered_target.is_some() {
                            win.ui.hovered = false;
                            win.ui.hovered_target = None;
                            win.dirty = true;
                        }
                    }
                }
                UiEvent::LeftDown { hwnd, x, y } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        let target = win.layout.hit_test(x, y);
                        match target {
                            HitTarget::CloseButton => {
                                win.animator.start_dismiss(now);
                            }
                            HitTarget::MenuButton => {
                                win.ui.menu_open = !win.ui.menu_open;
                                info!(
                                    app = %win.toast.app_name,
                                    "toast menu toggled (right-click to dismiss)"
                                );
                                win.dirty = true;
                            }
                            HitTarget::TextInput(idx) => {
                                win.ui.focused_input = Some(idx);
                                win.ui.expanded_selection = None;
                                win.allow_keyboard_focus();
                                win.dirty = true;
                                need_reflow = true;
                            }
                            HitTarget::SelectionHeader(idx) => {
                                win.ui.focused_input = None;
                                win.ui.expanded_selection =
                                    if win.ui.expanded_selection == Some(idx) {
                                        None
                                    } else {
                                        Some(idx)
                                    };
                                win.dirty = true;
                                need_reflow = true;
                            }
                            HitTarget::SelectionOption(idx, opt_idx) => {
                                if let Some(crate::toast::ToastInput::Selection { items, .. }) =
                                    win.toast.inputs.get(idx)
                                {
                                    if let Some(opt) = items.get(opt_idx) {
                                        if let Some(slot) = win.ui.selected_ids.get_mut(idx) {
                                            slot.clone_from(&opt.id);
                                        }
                                    }
                                }
                                win.ui.expanded_selection = None;
                                win.dirty = true;
                                need_reflow = true;
                            }
                            HitTarget::ActionButton(idx) => {
                                if let Some(action) = win.toast.actions.get(idx).cloned() {
                                    handle_action_activation(
                                        &win.toast,
                                        &action,
                                        &win.ui,
                                        &allowed_protocols,
                                    );
                                    win.animator.start_dismiss(now);
                                }
                            }
                            HitTarget::Body => {
                                if let Some(safe_uri) =
                                    win.toast.resolve_click_uri(&allowed_protocols)
                                {
                                    launch_safe_uri(&safe_uri);
                                }
                                win.animator.start_dismiss(now);
                            }
                        }
                    }
                }
                UiEvent::QuickDismiss { hwnd } | UiEvent::KeyEscape { hwnd } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        win.animator.start_dismiss(now);
                    }
                }
                UiEvent::KeyChar { hwnd, ch } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        if let Some(idx) = win.ui.focused_input {
                            if !ch.is_control() {
                                if let Some(buf) = win.ui.input_values.get_mut(idx) {
                                    if buf.chars().count() < 256 {
                                        buf.push(ch);
                                        win.dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
                UiEvent::KeyBackspace { hwnd } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        if let Some(idx) = win.ui.focused_input {
                            if let Some(buf) = win.ui.input_values.get_mut(idx) {
                                if buf.pop().is_some() {
                                    win.dirty = true;
                                }
                            }
                        }
                    }
                }
                UiEvent::KeyEnter { hwnd } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        if let Some(action) = win.toast.actions.first().cloned() {
                            handle_action_activation(
                                &win.toast,
                                &action,
                                &win.ui,
                                &allowed_protocols,
                            );
                        }
                        win.animator.start_dismiss(now);
                    }
                }
                UiEvent::NeedsRepaint { hwnd } => {
                    if let Some(win) = self.find_by_hwnd_mut(hwnd) {
                        win.dirty = true;
                    }
                }
            }
        }

        if need_reflow {
            for win in &mut self.active {
                if win.dirty {
                    let _ = win.rerender(&self.config, &mut self.font)?;
                }
            }
            self.reflow_stack(now);
        }

        Ok(())
    }

    fn find_by_hwnd_mut(&mut self, raw_hwnd: isize) -> Option<&mut ToastWindow> {
        self.active
            .iter_mut()
            .find(|w| w.hwnd.0 as isize == raw_hwnd)
    }
}

fn handle_action_activation(
    toast: &ToastNotification,
    action: &crate::toast::ToastAction,
    ui: &ToastUiState,
    allowed_protocols: &[String],
) {
    info!(
        app = %toast.app_name,
        action = %action.content,
        args = %action.arguments,
        activation = ?action.activation_type,
        inputs = ?ui.input_values,
        selections = ?ui.selected_ids,
        "toast action activated"
    );

    if action.activation_type == ActivationType::Protocol {
        match validate_protocol_uri(&action.arguments, allowed_protocols) {
            Ok(safe_uri) => launch_safe_uri(&safe_uri),
            Err(err) => warn!(error = %err, "blocked unsafe toast protocol activation"),
        }
    }
}

fn launch_safe_uri(uri: &str) {
    let target = HSTRING::from(uri);
    // SAFETY: `uri` has already passed `validate_protocol_uri` scheme allowlist checks.
    unsafe {
        let _ = ShellExecuteW(
            HWND::default(),
            w!("open"),
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}

fn enable_dpi_awareness() {
    // SAFETY: Process-wide DPI awareness setup; safe to call once on startup.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn register_window_class() -> Result<(), WindowError> {
    // SAFETY: Standard Win32 window class registration.
    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: WINDOW_CLASS_NAME,
            ..WNDCLASSEXW::default()
        };
        // Ignore already-registered error if `ToastManager` is created multiple times.
        let _ = RegisterClassExW(&wc);
    }
    Ok(())
}

fn pump_win32_messages() {
    let mut msg = MSG::default();
    // SAFETY: Standard Win32 non-blocking message pump for the current thread.
    unsafe {
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn request_mouse_leave_tracking(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: Valid HWND and initialized `TRACKMOUSEEVENT`.
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

/// Query the target monitor's bounding rectangle `(left, top, right, bottom)`.
#[must_use]
pub fn get_target_monitor_rect(target: &MonitorTarget) -> (i32, i32, i32, i32) {
    match target {
        MonitorTarget::Primary => {
            // SAFETY: Valid Win32 monitor query.
            unsafe {
                let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
                monitor_rect_from_handle(hmon).unwrap_or((0, 0, 1920, 1080))
            }
        }
        MonitorTarget::Cursor => {
            // SAFETY: Valid Win32 cursor + monitor query.
            unsafe {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
                monitor_rect_from_handle(hmon).unwrap_or((0, 0, 1920, 1080))
            }
        }
        MonitorTarget::Index(index) => {
            let mut rects: Vec<(i32, i32, i32, i32)> = Vec::new();
            let ptr = std::ptr::addr_of_mut!(rects) as isize;
            // SAFETY: `ptr` points to `rects` which stays alive for the synchronous call.
            unsafe {
                let _ =
                    EnumDisplayMonitors(HDC::default(), None, Some(enum_monitors_cb), LPARAM(ptr));
            }
            rects
                .get(*index)
                .copied()
                .or_else(|| rects.first().copied())
                .unwrap_or((0, 0, 1920, 1080))
        }
    }
}

unsafe fn monitor_rect_from_handle(hmon: HMONITOR) -> Option<(i32, i32, i32, i32)> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    // SAFETY: Caller supplies a valid `HMONITOR`.
    if unsafe { GetMonitorInfoW(hmon, &mut info).as_bool() } {
        let r = info.rcMonitor;
        Some((r.left, r.top, r.right, r.bottom))
    } else {
        None
    }
}

unsafe extern "system" fn enum_monitors_cb(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    if let Some(bounds) = unsafe { monitor_rect_from_handle(hmon) } {
        let list = unsafe { &mut *(data.0 as *mut Vec<(i32, i32, i32, i32)>) };
        list.push(bounds);
    }
    BOOL(1)
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let raw_hwnd = hwnd.0 as isize;
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let (x, y) = unpack_lparam_xy(lparam);
            push_ui_event(UiEvent::MouseMove {
                hwnd: raw_hwnd,
                x,
                y,
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            push_ui_event(UiEvent::MouseLeave { hwnd: raw_hwnd });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = unpack_lparam_xy(lparam);
            push_ui_event(UiEvent::LeftDown {
                hwnd: raw_hwnd,
                x,
                y,
            });
            return LRESULT(0);
        }
        WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            push_ui_event(UiEvent::QuickDismiss { hwnd: raw_hwnd });
            return LRESULT(0);
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                push_ui_event(UiEvent::KeyChar { hwnd: raw_hwnd, ch });
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_BACK.0 {
                push_ui_event(UiEvent::KeyBackspace { hwnd: raw_hwnd });
            } else if vk == VK_RETURN.0 {
                push_ui_event(UiEvent::KeyEnter { hwnd: raw_hwnd });
            } else if vk == VK_ESCAPE.0 {
                push_ui_event(UiEvent::KeyEscape { hwnd: raw_hwnd });
            }
            return LRESULT(0);
        }
        WM_PAINT => {
            push_ui_event(UiEvent::NeedsRepaint { hwnd: raw_hwnd });
        }
        _ => {}
    }
    // SAFETY: Standard Win32 default window procedure forwarding.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn push_ui_event(event: UiEvent) {
    PENDING_EVENTS.with(|q| q.borrow_mut().push_back(event));
}

const fn unpack_lparam_xy(lparam: LPARAM) -> (f32, f32) {
    let raw = lparam.0 as u32;
    let x = (raw & 0xFFFF) as i16;
    let y = ((raw >> 16) & 0xFFFF) as i16;
    (x as f32, y as f32)
}
