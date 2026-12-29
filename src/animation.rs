//! Toast lifecycle, spawn/fade animations, easing curves, and stack reflow math.

use std::time::{Duration, Instant};

use crate::config::{Anchor, AnimationConfig, EasingKind, FadeStyle, SpawnStyle, StackDirection};

/// Lifecycle phase of an animated notification toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimPhase {
    /// Entering the screen (spawn slide/fade).
    Spawning,
    /// Fully visible and resting; counting down display lifetime.
    Visible,
    /// Exiting the screen (fade/slide out).
    FadingOut,
    /// Animation complete; safe to destroy window and free memory.
    Finished,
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
    /// Window opacity quantized to `0..=255` for Win32 `SetLayeredWindowAttributes`.
    pub alpha_u8: u8,
    /// Current animated Y position on screen.
    pub screen_y: f32,
    /// Current lifecycle phase.
    pub phase: AnimPhase,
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

    /// Sample visual offsets and opacity at `now` without mutating timers.
    #[must_use]
    pub fn sample(&self, now: Instant) -> AnimFrame {
        let dist = self.config.slide_distance_px;

        let (offset_x, offset_y, opacity) = match self.phase {
            AnimPhase::Spawning => {
                let dur = Duration::from_millis(u64::from(self.config.spawn_duration_ms));
                let raw_t =
                    duration_progress(now.saturating_duration_since(self.phase_started_at), dur);
                let eased = apply_easing(raw_t, self.config.easing);
                let remaining = 1.0 - eased;
                let (ox, oy) = spawn_offset(self.config.spawn_style, self.anchor, dist * remaining);
                let alpha = if self.config.spawn_style == SpawnStyle::None {
                    1.0
                } else {
                    eased
                };
                (ox, oy, alpha)
            }
            AnimPhase::Visible => (0.0, 0.0, 1.0),
            AnimPhase::FadingOut => {
                let dur = Duration::from_millis(u64::from(self.config.fade_duration_ms));
                let raw_t =
                    duration_progress(now.saturating_duration_since(self.phase_started_at), dur);
                // Ease-in feel for fade-out (`1 - ease_out(1 - t)`).
                let eased_out = 1.0 - apply_easing(1.0 - raw_t, self.config.easing);
                let (ox, oy) =
                    fade_offset(self.config.fade_style, self.anchor, dist * 0.65 * eased_out);
                let alpha = (1.0 - eased_out).clamp(0.0, 1.0);
                (ox, oy, alpha)
            }
            AnimPhase::Finished => (0.0, 0.0, 0.0),
        };

        let clamped_opacity = opacity.clamp(0.0, 1.0);
        AnimFrame {
            offset_x,
            offset_y,
            opacity: clamped_opacity,
            alpha_u8: (clamped_opacity * 255.0).round() as u8,
            screen_y: self.current_y,
            phase: self.phase,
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
        SpawnStyle::None | SpawnStyle::Fade => (0.0, 0.0),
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
        FadeStyle::None | FadeStyle::Fade => (0.0, 0.0),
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
