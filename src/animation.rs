//! Toast lifecycle, spawn/fade animations, easing curves, stack reflow math,
//! and zero-allocation per-pixel compositors for the wipe-in and organic-grid fade-out.

use std::f32::consts::PI;
use std::time::{Duration, Instant};

use crate::config::{Anchor, AnimationConfig, EasingKind, FadeStyle, SpawnStyle, StackDirection};

/// Lifecycle phase of an animated notification toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimPhase {
    /// Entering the screen (wipe / slide / fade).
    Spawning,
    /// Fully visible and resting; counting down display lifetime.
    Visible,
    /// Exiting the screen (organic grid / fade / slide out).
    FadingOut,
    /// Animation complete; safe to destroy window and free memory.
    Finished,
}

/// Per-frame pixel compositing mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AnimEffect {
    /// Standard uniform opacity (`alpha_u8` across the whole toast).
    Uniform,
    /// Right-to-left wipe with a bright white leading trail (`scaleX: 0..=1`, `origin-right`).
    Wipe {
        /// Leading white bar horizontal scale (`0.0..=1.0`).
        white_scale: f32,
        /// Trailing toast content horizontal scale (`0.0..=1.0`).
        content_scale: f32,
    },
    /// Organic left-to-right square grid decay (flash white → dissolve transparent).
    OrganicGrid {
        /// Normalized elapsed time scaled to the reference grid timeline (seconds).
        elapsed_secs: f32,
    },
}

/// Snapshot of animated transform properties for a single frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnimFrame {
    /// Horizontal offset from resting X coordinate in pixels.
    pub offset_x: f32,
    /// Vertical offset from resting Y coordinate in pixels.
    pub offset_y: f32,
    /// Window opacity in `0.0..=1.0`.
    pub opacity: f32,
    /// Window opacity quantized to `0..=255`.
    pub alpha_u8: u8,
    /// Current animated Y position on screen.
    pub screen_y: f32,
    /// Current lifecycle phase.
    pub phase: AnimPhase,
    /// Pixel compositing mode for this frame.
    pub effect: AnimEffect,
}

/// Precomputed timing for a single square cell in [`OrganicGridDecay`].
#[derive(Debug, Clone, Copy)]
struct GridCell {
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    start_delay: f32,
    stage1_dur: f32,
    stage2_start: f32,
    stage2_dur: f32,
}

/// Precomputed ~30-square organic left-to-right decay grid (zero allocations per frame).
#[derive(Debug, Clone)]
pub struct OrganicGridDecay {
    width: usize,
    height: usize,
    cols: usize,
    rows: usize,
    cells: Vec<GridCell>,
    total_duration_secs: f32,
}

impl OrganicGridDecay {
    /// Reference timeline constants matching the GSAP organic square decay animation.
    const TARGET_SQUARE_COUNT: f32 = 30.0;
    const TOTAL_SPREAD: f32 = 0.25;
    const STAGE1_DURATION: f32 = 0.12;
    const STAGE2_DURATION: f32 = 0.18;
    const OVERLAP: f32 = 0.06;
    const RANDOMNESS: f32 = 0.115;

    /// Build a precomputed optimal-mode square grid for a `(width, height)` toast.
    #[must_use]
    pub fn new(width: usize, height: usize, seed: u64) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        let ideal_size = ((w * h) as f32 / Self::TARGET_SQUARE_COUNT).sqrt().max(1.0);
        let rows = ((h as f32 / ideal_size).round() as usize).max(1);
        // Derive `cols` from the actual row height so every grid cell stays ~1:1 square
        // regardless of toast height (preventing stretched rectangular cells).
        let cell_size = (h as f32 / rows as f32).max(1.0);
        let cols = ((w as f32 / cell_size).round() as usize).max(1);

        let mut rng = seed ^ 0x9E37_79B9_7F4A_7C15;
        if rng == 0 {
            rng = 0xD1B5_4A32_D192_ED03;
        }

        let mut cells = Vec::with_capacity(cols * rows);
        let mut max_end = 0.01_f32;

        for row in 0..rows {
            let y0 = (row * h) / rows;
            let y1 = ((row + 1) * h) / rows;
            let y_center_offset = if rows > 1 {
                ((row as f32 / (rows - 1) as f32) - 0.5).abs() * 0.15
            } else {
                0.0
            };

            for col in 0..cols {
                let x0 = (col * w) / cols;
                let x1 = ((col + 1) * w) / cols;
                let x_progress = if cols > 1 {
                    col as f32 / (cols - 1) as f32
                } else {
                    0.0
                };

                let base_delay =
                    (x_progress + y_center_offset) * (Self::TOTAL_SPREAD - Self::RANDOMNESS);
                let jitter = next_unit_f32(&mut rng) * Self::RANDOMNESS;
                let start_delay = (base_delay + jitter).max(0.0);

                let stage1_dur = Self::STAGE1_DURATION * (0.85 + next_unit_f32(&mut rng) * 0.30);
                let stage2_dur = Self::STAGE2_DURATION * (0.85 + next_unit_f32(&mut rng) * 0.30);
                let stage2_start = start_delay + (stage1_dur - Self::OVERLAP).max(0.0);
                let cell_end = stage2_start + stage2_dur;
                if cell_end > max_end {
                    max_end = cell_end;
                }

                cells.push(GridCell {
                    x0,
                    x1,
                    y0,
                    y1,
                    start_delay,
                    stage1_dur,
                    stage2_start,
                    stage2_dur,
                });
            }
        }

        Self {
            width: w,
            height: h,
            cols,
            rows,
            cells,
            total_duration_secs: max_end,
        }
    }

    /// Grid column and row counts.
    #[must_use]
    pub const fn dimensions(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    /// Dimensions in pixels this grid was built for.
    #[must_use]
    pub const fn pixel_size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Total timeline duration in seconds until every square reaches full transparency.
    #[must_use]
    pub const fn total_duration_secs(&self) -> f32 {
        self.total_duration_secs
    }

    /// Composite a single fade-out frame directly into `dst_bgra` (premultiplied `0xAARRGGBB`)
    /// with zero heap allocations and integer fixed-point pixel blending.
    pub fn composite_frame(
        &self,
        base_bgra: &[u32],
        dst_bgra: &mut [u32],
        width: usize,
        height: usize,
        progress: f32,
    ) {
        if base_bgra.len() < width * height || dst_bgra.len() < width * height {
            return;
        }
        let elapsed = progress.clamp(0.0, 1.0) * self.total_duration_secs;

        for cell in &self.cells {
            let white_t = ((elapsed - cell.start_delay) / cell.stage1_dur).clamp(0.0, 1.0);
            let fade_t = ((elapsed - cell.stage2_start) / cell.stage2_dur).clamp(0.0, 1.0);

            let white_mix = sine_in_out(white_t);
            let alpha = 1.0 - sine_in_out(fade_t);

            let wm = (white_mix * 256.0).round() as u32;
            let am = (alpha * 256.0).round() as u32;

            let y_end = cell.y1.min(height);
            let x_end = cell.x1.min(width);
            if cell.x0 >= x_end {
                continue;
            }

            // Fast path 1: completely dissolved cell -> fill with transparent zeros.
            if am == 0 {
                for y in cell.y0..y_end {
                    let row_start = y * width;
                    dst_bgra[row_start + cell.x0..row_start + x_end].fill(0);
                }
                continue;
            }

            // Fast path 2: untouched cell -> memcpy directly from cached base toast.
            if wm == 0 && am >= 256 {
                for y in cell.y0..y_end {
                    let row_start = y * width;
                    dst_bgra[row_start + cell.x0..row_start + x_end]
                        .copy_from_slice(&base_bgra[row_start + cell.x0..row_start + x_end]);
                }
                continue;
            }

            // Fast path 3: pure white flash fading out (wm >= 256).
            if wm >= 256 {
                let a8 = am.min(255);
                let packed = (a8 << 24) | (a8 << 16) | (a8 << 8) | a8;
                for y in cell.y0..y_end {
                    let row_start = y * width;
                    dst_bgra[row_start + cell.x0..row_start + x_end].fill(packed);
                }
                continue;
            }

            // Active blend: smooth lerp toward white + premultiplied alpha attenuation.
            let am_clamped = am.min(256);
            for y in cell.y0..y_end {
                let row_start = y * width;
                let src_row = &base_bgra[row_start + cell.x0..row_start + x_end];
                let dst_row = &mut dst_bgra[row_start + cell.x0..row_start + x_end];
                for (&px, out) in src_row.iter().zip(dst_row.iter_mut()) {
                    let a = (px >> 24) & 0xFF;
                    let r = (px >> 16) & 0xFF;
                    let g = (px >> 8) & 0xFF;
                    let b = px & 0xFF;

                    let rw = r + (((255 - r) * wm) >> 8);
                    let gw = g + (((255 - g) * wm) >> 8);
                    let bw = b + (((255 - b) * wm) >> 8);

                    let ao = ((a * am_clamped) >> 8).min(255);
                    let ro = ((rw * am_clamped) >> 8).min(ao);
                    let go = ((gw * am_clamped) >> 8).min(ao);
                    let bo = ((bw * am_clamped) >> 8).min(ao);

                    *out = (ao << 24) | (ro << 16) | (go << 8) | bo;
                }
            }
        }
    }
}

/// Lazily initialize (or resize) `grid_slot` and composite an organic square decay frame
/// into `dst_bgra` without allocating on subsequent frames.
pub fn composite_organic_grid_or_init(
    grid_slot: &mut Option<OrganicGridDecay>,
    seed: u64,
    base_bgra: &[u32],
    dst_bgra: &mut [u32],
    width: usize,
    height: usize,
    progress: f32,
) {
    let needs_init = grid_slot
        .as_ref()
        .map_or(true, |g| g.pixel_size() != (width, height));
    if needs_init {
        *grid_slot = Some(OrganicGridDecay::new(width, height, seed));
    }
    if let Some(grid) = grid_slot.as_ref() {
        grid.composite_frame(base_bgra, dst_bgra, width, height, progress);
    }
}

/// Composite a right-to-left wipe spawn frame with a crisp white leading trail directly into
/// `dst_bgra` (premultiplied `0xAARRGGBB`) using row-wise `fill` + `copy_from_slice`.
pub fn composite_wipe_frame(
    base_bgra: &[u32],
    dst_bgra: &mut [u32],
    width: usize,
    height: usize,
    white_scale: f32,
    content_scale: f32,
) {
    if width == 0
        || height == 0
        || base_bgra.len() < width * height
        || dst_bgra.len() < width * height
    {
        return;
    }

    let white_left =
        (((1.0 - white_scale.clamp(0.0, 1.0)) * width as f32).round() as usize).min(width);
    let content_left = (((1.0 - content_scale.clamp(0.0, 1.0)) * width as f32).round() as usize)
        .clamp(white_left, width);

    for y in 0..height {
        let row = y * width;
        if white_left > 0 {
            dst_bgra[row..row + white_left].fill(0);
        }
        if content_left > white_left {
            dst_bgra[row + white_left..row + content_left].fill(0xFFFF_FFFF);
        }
        if content_left < width {
            dst_bgra[row + content_left..row + width]
                .copy_from_slice(&base_bgra[row + content_left..row + width]);
        }
    }
}

/// Composite a uniform-opacity frame (`0..=255`) into `dst_bgra` (premultiplied `0xAARRGGBB`).
pub fn composite_uniform_alpha_frame(base_bgra: &[u32], dst_bgra: &mut [u32], alpha_u8: u8) {
    let len = base_bgra.len().min(dst_bgra.len());
    if alpha_u8 == 255 {
        dst_bgra[..len].copy_from_slice(&base_bgra[..len]);
        return;
    }
    if alpha_u8 == 0 {
        dst_bgra[..len].fill(0);
        return;
    }
    let am = u32::from(alpha_u8) + 1; // 1..=255 -> shift by 8
    for (&px, out) in base_bgra[..len].iter().zip(dst_bgra[..len].iter_mut()) {
        let a = ((px >> 24) * am) >> 8;
        let r = (((px >> 16) & 0xFF) * am) >> 8;
        let g = (((px >> 8) & 0xFF) * am) >> 8;
        let b = ((px & 0xFF) * am) >> 8;
        *out = (a << 24) | (r << 16) | (g << 8) | b;
    }
}

/// Per-toast animation state controller.
#[derive(Debug, Clone)]
pub struct ToastAnimator {
    phase: AnimPhase,
    phase_started_at: Instant,
    last_tick: Instant,
    visible_elapsed: Duration,
    lifetime: Duration,
    anchor: Anchor,
    config: AnimationConfig,
    /// Smoothly interpolated vertical position for stack reflows.
    current_y: f32,
    start_y: f32,
    target_y: f32,
    reflow_started_at: Option<Instant>,
}

impl ToastAnimator {
    /// Create a new animator starting in the [`AnimPhase::Spawning`] phase.
    #[must_use]
    pub fn new(
        initial_y: f32,
        lifetime: Duration,
        anchor: Anchor,
        config: AnimationConfig,
        now: Instant,
    ) -> Self {
        let initial_phase =
            if config.spawn_style == SpawnStyle::None || config.spawn_duration_ms == 0 {
                AnimPhase::Visible
            } else {
                AnimPhase::Spawning
            };

        Self {
            phase: initial_phase,
            phase_started_at: now,
            last_tick: now,
            visible_elapsed: Duration::ZERO,
            lifetime,
            anchor,
            config,
            current_y: initial_y,
            start_y: initial_y,
            target_y: initial_y,
            reflow_started_at: None,
        }
    }

    /// Current lifecycle phase.
    #[must_use]
    pub const fn phase(&self) -> AnimPhase {
        self.phase
    }

    /// Returns `true` when frames must continue ticking at animation FPS.
    #[must_use]
    pub const fn is_animating(&self) -> bool {
        matches!(self.phase, AnimPhase::Spawning | AnimPhase::FadingOut)
            || self.reflow_started_at.is_some()
    }

    /// Begin smoothly gliding this toast's resting Y position to `new_target_y`.
    pub fn set_target_y(&mut self, new_target_y: f32, now: Instant) {
        if (self.target_y - new_target_y).abs() < 0.5 {
            return;
        }
        if self.config.reflow_duration_ms == 0 {
            self.current_y = new_target_y;
            self.start_y = new_target_y;
            self.target_y = new_target_y;
            self.reflow_started_at = None;
        } else {
            self.start_y = self.current_y;
            self.target_y = new_target_y;
            self.reflow_started_at = Some(now);
        }
    }

    /// Trigger the exit fade-out animation (idempotent if already fading/finished).
    pub fn start_dismiss(&mut self, now: Instant) {
        if matches!(self.phase, AnimPhase::FadingOut | AnimPhase::Finished) {
            return;
        }
        if self.config.fade_style == FadeStyle::None || self.config.fade_duration_ms == 0 {
            self.phase = AnimPhase::Finished;
        } else {
            self.phase = AnimPhase::FadingOut;
        }
        self.phase_started_at = now;
    }

    /// Advance animation clocks to `now`, respecting `pause_timer` (e.g., on pointer hover
    /// or while typing in a text input), and compute the current [`AnimFrame`].
    pub fn tick(&mut self, now: Instant, pause_timer: bool) -> AnimFrame {
        let dt = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;

        // 1. Update stack reflow Y glide.
        if let Some(reflow_start) = self.reflow_started_at {
            let dur = Duration::from_millis(u64::from(self.config.reflow_duration_ms));
            let progress = duration_progress(now.saturating_duration_since(reflow_start), dur);
            let eased = apply_easing(progress, self.config.easing);
            self.current_y = self.start_y + (self.target_y - self.start_y) * eased;
            if progress >= 1.0 {
                self.current_y = self.target_y;
                self.reflow_started_at = None;
            }
        }

        // 2. Advance lifecycle state transitions.
        match self.phase {
            AnimPhase::Spawning => {
                let dur = Duration::from_millis(u64::from(self.config.spawn_duration_ms));
                let p =
                    duration_progress(now.saturating_duration_since(self.phase_started_at), dur);
                if p >= 1.0 {
                    self.phase = AnimPhase::Visible;
                    self.phase_started_at = now;
                }
            }
            AnimPhase::Visible => {
                if !pause_timer {
                    self.visible_elapsed = self.visible_elapsed.saturating_add(dt);
                    if self.visible_elapsed >= self.lifetime {
                        self.start_dismiss(now);
                    }
                }
            }
            AnimPhase::FadingOut => {
                let dur = Duration::from_millis(u64::from(self.config.fade_duration_ms));
                let p =
                    duration_progress(now.saturating_duration_since(self.phase_started_at), dur);
                if p >= 1.0 {
                    self.phase = AnimPhase::Finished;
                }
            }
            AnimPhase::Finished => {}
        }

        self.sample(now)
    }

    /// Sample visual offsets, opacity, and pixel effect at `now` without mutating timers.
    #[must_use]
    pub fn sample(&self, now: Instant) -> AnimFrame {
        let dist = self.config.slide_distance_px;

        let (offset_x, offset_y, opacity, effect) = match self.phase {
            AnimPhase::Spawning => {
                let dur = Duration::from_millis(u64::from(self.config.spawn_duration_ms));
                let raw_t =
                    duration_progress(now.saturating_duration_since(self.phase_started_at), dur);

                if self.config.spawn_style == SpawnStyle::Wipe {
                    // Matches GSAP timeline: 0.45s white sweep + 0.12s delayed 0.45s content sweep (0.57s total).
                    let timeline_t = raw_t * 0.57;
                    let white_t = (timeline_t / 0.45).clamp(0.0, 1.0);
                    let content_t = ((timeline_t - 0.12) / 0.45).clamp(0.0, 1.0);
                    let white_scale = apply_easing(white_t, self.config.easing);
                    let content_scale = apply_easing(content_t, self.config.easing);
                    (
                        0.0,
                        0.0,
                        white_scale,
                        AnimEffect::Wipe {
                            white_scale,
                            content_scale,
                        },
                    )
                } else {
                    let eased = apply_easing(raw_t, self.config.easing);
                    let remaining = 1.0 - eased;
                    let (ox, oy) =
                        spawn_offset(self.config.spawn_style, self.anchor, dist * remaining);
                    let alpha = if self.config.spawn_style == SpawnStyle::None {
                        1.0
                    } else {
                        eased
                    };
                    (ox, oy, alpha, AnimEffect::Uniform)
                }
            }
            AnimPhase::Visible => (0.0, 0.0, 1.0, AnimEffect::Uniform),
            AnimPhase::FadingOut => {
                let dur = Duration::from_millis(u64::from(self.config.fade_duration_ms));
                let raw_t =
                    duration_progress(now.saturating_duration_since(self.phase_started_at), dur);

                if self.config.fade_style == FadeStyle::OrganicGrid {
                    let alpha = (1.0 - raw_t).clamp(0.0, 1.0);
                    (
                        0.0,
                        0.0,
                        alpha,
                        AnimEffect::OrganicGrid {
                            elapsed_secs: raw_t,
                        },
                    )
                } else {
                    // Ease-in feel for classic fade-out (`1 - ease_out(1 - t)`).
                    let eased_out = 1.0 - apply_easing(1.0 - raw_t, self.config.easing);
                    let (ox, oy) =
                        fade_offset(self.config.fade_style, self.anchor, dist * 0.65 * eased_out);
                    let alpha = (1.0 - eased_out).clamp(0.0, 1.0);
                    (ox, oy, alpha, AnimEffect::Uniform)
                }
            }
            AnimPhase::Finished => (0.0, 0.0, 0.0, AnimEffect::Uniform),
        };

        let clamped_opacity = opacity.clamp(0.0, 1.0);
        AnimFrame {
            offset_x,
            offset_y,
            opacity: clamped_opacity,
            alpha_u8: (clamped_opacity * 255.0).round() as u8,
            screen_y: self.current_y,
            phase: self.phase,
            effect,
        }
    }

    /// Remaining duration until auto-dismiss (if in `Visible` phase).
    #[must_use]
    pub const fn remaining_visible_time(&self) -> Duration {
        self.lifetime.saturating_sub(self.visible_elapsed)
    }
}

/// Evaluate easing curve for normalized progress `t` in `0.0..=1.0`.
#[must_use]
pub fn apply_easing(t: f32, kind: EasingKind) -> f32 {
    let clamped = t.clamp(0.0, 1.0);
    match kind {
        EasingKind::Linear => clamped,
        EasingKind::QuadOut => 1.0 - (1.0 - clamped) * (1.0 - clamped),
        EasingKind::CubicOut => {
            let inv = 1.0 - clamped;
            1.0 - inv * inv * inv
        }
        EasingKind::ExpoOut => {
            if clamped >= 1.0 {
                1.0
            } else {
                1.0 - 2.0_f32.powf(-10.0 * clamped)
            }
        }
    }
}

/// Smooth `sine.inOut` curve matching GSAP's `sine.inOut`.
#[inline]
fn sine_in_out(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    0.5 * (1.0 - (PI * c).cos())
}

/// Fast xorshift64 PRNG returning a float in `0.0..1.0`.
#[inline]
fn next_unit_f32(state: &mut u64) -> f32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    ((x >> 40) as u32) as f32 / ((1u32 << 24) as f32)
}

/// Compute anchored `(x, y)` coordinates for a stack of toast heights on a monitor rect.
#[must_use]
pub fn compute_stack_positions(
    monitor_rect: (i32, i32, i32, i32),
    toast_width: u32,
    toast_heights: &[u32],
    anchor: Anchor,
    stack_direction: StackDirection,
    margin_x: i32,
    margin_y: i32,
    stack_gap: i32,
) -> Vec<(i32, i32)> {
    let (mon_left, mon_top, mon_right, mon_bottom) = monitor_rect;
    let mon_w = mon_right - mon_left;
    let w = toast_width as i32;

    let base_x = if anchor.is_center() {
        mon_left + (mon_w - w) / 2 + margin_x
    } else if anchor.is_right() {
        mon_right - w - margin_x
    } else {
        mon_left + margin_x
    };

    let stack_down = match stack_direction {
        StackDirection::Down => true,
        StackDirection::Up => false,
        StackDirection::Auto => anchor.is_top(),
    };

    let mut positions = Vec::with_capacity(toast_heights.len());
    if stack_down {
        let mut cursor_y = if anchor.is_top() {
            mon_top + margin_y
        } else {
            mon_bottom - margin_y
        };
        for &h in toast_heights {
            positions.push((base_x, cursor_y));
            cursor_y += h as i32 + stack_gap;
        }
    } else {
        let mut cursor_bottom = if anchor.is_top() {
            mon_top + margin_y
        } else {
            mon_bottom - margin_y
        };
        for &h in toast_heights {
            let y = cursor_bottom - h as i32;
            positions.push((base_x, y));
            cursor_bottom = y - stack_gap;
        }
    }

    positions
}

fn spawn_offset(style: SpawnStyle, anchor: Anchor, mag: f32) -> (f32, f32) {
    match style {
        SpawnStyle::None | SpawnStyle::Fade | SpawnStyle::Wipe => (0.0, 0.0),
        SpawnStyle::SlideDown => {
            if anchor.is_top() {
                (0.0, -mag)
            } else {
                (0.0, mag)
            }
        }
        SpawnStyle::SlideHorizontal => {
            if anchor.is_right() {
                (mag, 0.0)
            } else if anchor.is_center() {
                (0.0, if anchor.is_top() { -mag } else { mag })
            } else {
                (-mag, 0.0)
            }
        }
        SpawnStyle::SlideAndFade => {
            let dy = if anchor.is_top() {
                -mag * 0.55
            } else {
                mag * 0.55
            };
            let dx = if anchor.is_center() {
                0.0
            } else if anchor.is_right() {
                mag * 0.65
            } else {
                -mag * 0.65
            };
            (dx, dy)
        }
    }
}

fn fade_offset(style: FadeStyle, anchor: Anchor, mag: f32) -> (f32, f32) {
    match style {
        FadeStyle::None | FadeStyle::Fade | FadeStyle::OrganicGrid => (0.0, 0.0),
        FadeStyle::SlideAndFade => {
            if anchor.is_center() {
                (0.0, if anchor.is_top() { -mag } else { mag })
            } else if anchor.is_right() {
                (mag, 0.0)
            } else {
                (-mag, 0.0)
            }
        }
    }
}

fn duration_progress(elapsed: Duration, total: Duration) -> f32 {
    if total.is_zero() {
        return 1.0;
    }
    (elapsed.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_curves_are_bounded_and_monotonic() {
        for kind in [
            EasingKind::Linear,
            EasingKind::QuadOut,
            EasingKind::CubicOut,
            EasingKind::ExpoOut,
        ] {
            assert!((apply_easing(0.0, kind) - 0.0).abs() < 1e-4);
            assert!((apply_easing(1.0, kind) - 1.0).abs() < 1e-4);
            let mut prev = 0.0;
            for step in 1..=20 {
                let t = step as f32 / 20.0;
                let v = apply_easing(t, kind);
                assert!(v >= prev - 1e-5, "{kind:?} decreased at {t}");
                assert!(v <= 1.0 + 1e-5);
                prev = v;
            }
        }
    }

    #[test]
    fn spawn_hover_pause_and_fade_lifecycle() {
        let t0 = Instant::now();
        let cfg = AnimationConfig {
            spawn_duration_ms: 200,
            fade_duration_ms: 200,
            ..AnimationConfig::default()
        };
        let mut anim = ToastAnimator::new(36.0, Duration::from_secs(1), Anchor::TopRight, cfg, t0);

        let f0 = anim.sample(t0);
        assert_eq!(f0.phase, AnimPhase::Spawning);
        assert_eq!(f0.alpha_u8, 0);

        // Mid-spawn
        let f_mid = anim.tick(t0 + Duration::from_millis(100), false);
        assert_eq!(f_mid.phase, AnimPhase::Spawning);
        assert!(f_mid.opacity > 0.4 && f_mid.opacity < 1.0);

        // End spawn -> Visible
        let f_vis = anim.tick(t0 + Duration::from_millis(210), false);
        assert_eq!(f_vis.phase, AnimPhase::Visible);
        assert_eq!(f_vis.alpha_u8, 255);

        // Hover pauses timer even past lifetime
        let f_hover = anim.tick(t0 + Duration::from_millis(2500), true);
        assert_eq!(f_hover.phase, AnimPhase::Visible);

        // Unhover -> expires after lifetime -> FadingOut -> Finished
        let f_fade = anim.tick(t0 + Duration::from_millis(3600), false);
        assert_eq!(f_fade.phase, AnimPhase::FadingOut);

        let f_done = anim.tick(t0 + Duration::from_millis(3900), false);
        assert_eq!(f_done.phase, AnimPhase::Finished);
        assert_eq!(f_done.alpha_u8, 0);
    }

    #[test]
    fn wipe_compositor_draws_transparent_white_trail_and_content() {
        let base = vec![0xFF10_2030_u32; 100 * 4];
        let mut dst = vec![0u32; 100 * 4];
        composite_wipe_frame(&base, &mut dst, 100, 4, 0.7, 0.4);
        // Left 30px transparent, middle 30px pure white, right 40px base toast
        assert_eq!(dst[0], 0);
        assert_eq!(dst[29], 0);
        assert_eq!(dst[30], 0xFFFF_FFFF);
        assert_eq!(dst[59], 0xFFFF_FFFF);
        assert_eq!(dst[60], 0xFF10_2030);
        assert_eq!(dst[99], 0xFF10_2030);
    }

    #[test]
    fn organic_grid_starts_opaque_and_ends_fully_transparent() {
        let base = vec![0xFF00_0000_u32; 420 * 120];
        let mut dst = vec![0u32; 420 * 120];
        let grid = OrganicGridDecay::new(420, 120, 42);
        let (cols, rows) = grid.dimensions();
        assert!(cols * rows >= 20 && cols * rows <= 45);

        grid.composite_frame(&base, &mut dst, 420, 120, 0.0);
        assert_eq!(dst[420 * 60 + 419], 0xFF00_0000);

        grid.composite_frame(&base, &mut dst, 420, 120, 1.0);
        assert!(dst.iter().all(|&px| px == 0));
    }

    #[test]
    fn computes_top_right_stack_positions() {
        let pos = compute_stack_positions(
            (0, 0, 1920, 1080),
            380,
            &[80, 120],
            Anchor::TopRight,
            StackDirection::Auto,
            12,
            36,
            10,
        );
        assert_eq!(pos, vec![(1528, 36), (1528, 126)]);
    }
}
