//! `tiny-skia` toast layout, hit-testing, and 2D vector/image renderer.
//!
//! Renders every Windows 10/11 toast variant:
//! - Compact 2-line and 3-line toasts
//! - Iconless toasts (white accent, `Text1`/`Text2`/`Text3` expand into icon space)
//! - Top hero image and bottom inline image toasts
//! - Interactive toasts with `input[type="text"]`, expandable `selection` dropdowns,
//!   and corner-bracket (`┌ ┐ └ ┘`) action buttons
//! - Dominant-color left border, fading top/bottom borders, and ambient glow

use std::path::Path;

use image::imageops::FilterType;
use image::RgbaImage;
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LinearGradient, Mask, Paint, PathBuilder, Pixmap,
    PixmapPaint, Point, RadialGradient, Rect, Shader, SpreadMode, Stroke, Transform,
};

use crate::color::extract_dominant_color;
use crate::config::{Config, ControlsVisibility, RgbaColor};
use crate::font::FontEngine;
use crate::security::check_image_file_limits;
use crate::toast::{ToastInput, ToastNotification};

/// Axis-aligned rectangle in logical toast pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    /// Left coordinate.
    pub x: f32,
    /// Top coordinate.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl RectF {
    /// Construct a new rectangle.
    #[must_use]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// Returns `true` if `(px, py)` lies within this rectangle.
    #[must_use]
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    /// Convert to `tiny_skia::Rect`.
    #[must_use]
    pub fn to_skia(self) -> Option<Rect> {
        Rect::from_xywh(self.x, self.y, self.w.max(0.5), self.h.max(0.5))
    }
}

/// Interactive hit-testable targets within a rendered toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    /// Close (`×`) button in top-right header.
    CloseButton,
    /// Menu (`≡`) button in top-right header.
    MenuButton,
    /// Text input box at `inputs[idx]`.
    TextInput(usize),
    /// Selection dropdown header at `inputs[idx]`.
    SelectionHeader(usize),
    /// Expanded dropdown option `(input_idx, option_idx)`.
    SelectionOption(usize, usize),
    /// Corner-bracket action button at `actions[idx]`.
    ActionButton(usize),
    /// Toast body surface.
    Body,
}

/// A hit-testable region bound to a [`HitTarget`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitRegion {
    /// Target identifier.
    pub target: HitTarget,
    /// Bounding rectangle in toast-local pixels.
    pub rect: RectF,
}

/// Pre-decoded, resized images and extracted accent color owned by a live toast.
///
/// Images are downscaled immediately to their exact rendered pixel size so
/// megapixel source images are never retained in memory.
#[derive(Debug, Clone)]
pub struct PreparedAssets {
    /// Circularly rendered profile/app icon (`icon_size x icon_size`).
    pub icon: Option<RgbaImage>,
    /// Top banner hero image (`width x hero_height`).
    pub hero: Option<RgbaImage>,
    /// Bottom inline image (`width x inline_image_height`).
    pub inline_img: Option<RgbaImage>,
    /// Accent color derived from `icon` (or `config.colors.no_icon_accent` when absent).
    pub accent: RgbaColor,
}

impl PreparedAssets {
    /// Safely load, validate, downscale, and analyze images for `toast`.
    #[must_use]
    pub fn from_toast(toast: &ToastNotification, config: &Config) -> Self {
        let max_bytes = config.behavior.max_image_bytes;
        let max_dim = config.behavior.max_image_dimension;
        let icon_px = config.layout.icon_size;
        let width = config.position.width;

        let icon = toast
            .effective_icon_path()
            .and_then(|p| load_cover_image(p, icon_px, icon_px, max_bytes, max_dim));

        let hero = toast.hero_image.as_ref().and_then(|img| {
            load_cover_image(
                &img.path,
                width,
                config.layout.hero_height,
                max_bytes,
                max_dim,
            )
        });

        let inline_img = toast.inline_image.as_ref().and_then(|img| {
            load_cover_image(
                &img.path,
                width,
                config.layout.inline_image_height,
                max_bytes,
                max_dim,
            )
        });

        let accent = config.colors.override_accent.unwrap_or_else(|| {
            icon.as_ref().map_or(config.colors.no_icon_accent, |rgba| {
                extract_dominant_color(rgba, config.colors.no_icon_accent)
            })
        });

        Self {
            icon,
            hero,
            inline_img,
            accent,
        }
    }

    /// Construct assets directly from in-memory RGBA images (useful for demos and tests).
    #[must_use]
    pub fn from_in_memory(
        icon: Option<RgbaImage>,
        hero: Option<RgbaImage>,
        inline_img: Option<RgbaImage>,
        config: &Config,
    ) -> Self {
        let icon =
            icon.map(|img| resize_cover(&img, config.layout.icon_size, config.layout.icon_size));
        let hero =
            hero.map(|img| resize_cover(&img, config.position.width, config.layout.hero_height));
        let inline_img = inline_img.map(|img| {
            resize_cover(
                &img,
                config.position.width,
                config.layout.inline_image_height,
            )
        });

        let accent = config.colors.override_accent.unwrap_or_else(|| {
            icon.as_ref().map_or(config.colors.no_icon_accent, |rgba| {
                extract_dominant_color(rgba, config.colors.no_icon_accent)
            })
        });

        Self {
            icon,
            hero,
            inline_img,
            accent,
        }
    }
}

/// Interactive UI state for a live toast window.
#[derive(Debug, Clone, Default)]
pub struct ToastUiState {
    /// Whether the mouse pointer is currently over the toast.
    pub hovered: bool,
    /// Specific control currently hovered.
    pub hovered_target: Option<HitTarget>,
    /// Index of the focused `ToastInput::Text`, if any.
    pub focused_input: Option<usize>,
    /// Live typed strings keyed by index in `toast.inputs`.
    pub input_values: Vec<String>,
    /// Index of the currently expanded `ToastInput::Selection`, if any.
    pub expanded_selection: Option<usize>,
    /// Currently selected option IDs keyed by index in `toast.inputs`.
    pub selected_ids: Vec<String>,
    /// Whether the inline quick-menu is open.
    pub menu_open: bool,
}

impl ToastUiState {
    /// Initialize interactive UI state from a [`ToastNotification`].
    #[must_use]
    pub fn from_toast(toast: &ToastNotification) -> Self {
        let mut input_values = Vec::with_capacity(toast.inputs.len());
        let mut selected_ids = Vec::with_capacity(toast.inputs.len());

        for input in &toast.inputs {
            match input {
                ToastInput::Text { value, .. } => {
                    input_values.push(value.clone());
                    selected_ids.push(String::new());
                }
                ToastInput::Selection {
                    selected_id, items, ..
                } => {
                    input_values.push(String::new());
                    if selected_id.is_empty() {
                        selected_ids.push(
                            items
                                .first()
                                .map_or_else(String::new, |item| item.id.clone()),
                        );
                    } else {
                        selected_ids.push(selected_id.clone());
                    }
                }
            }
        }

        Self {
            hovered: false,
            hovered_target: None,
            focused_input: None,
            input_values,
            expanded_selection: None,
            selected_ids,
            menu_open: false,
        }
    }
}

/// Computed layout metrics and hit targets for a single toast frame.
#[derive(Debug, Clone)]
pub struct ToastLayout {
    /// Total toast width in pixels.
    pub width: u32,
    /// Total toast height in pixels.
    pub height: u32,
    /// Top hero image rectangle (when present).
    pub hero_rect: Option<RectF>,
    /// Header band rectangle (icon + texts + header controls).
    pub header_rect: RectF,
    /// Circular icon rectangle (`None` when no icon — text expands into this space).
    pub icon_rect: Option<RectF>,
    /// Left X origin of `Text1`, `Text2`, and `Text3`.
    pub text_x: f32,
    /// Maximum width available for body text lines.
    pub text_max_w: f32,
    /// Top Y origin of the text block.
    pub text_y: f32,
    /// Whether top-right `app_name` / menu / close controls are shown.
    pub show_controls: bool,
    /// Close icon rect (when controls visible).
    pub close_rect: Option<RectF>,
    /// Menu icon rect (when controls visible).
    pub menu_rect: Option<RectF>,
    /// Bottom inline image rectangle (when present).
    pub inline_image_rect: Option<RectF>,
    /// All hit-testable regions ordered top-most first.
    pub hit_regions: Vec<HitRegion>,
}

impl ToastLayout {
    /// Compute layout geometry for `toast`, `assets`, `ui`, and `config`.
    #[must_use]
    pub fn compute(
        toast: &ToastNotification,
        assets: &PreparedAssets,
        ui: &ToastUiState,
        config: &Config,
        font: &FontEngine,
    ) -> Self {
        let width = config.position.width;
        let width_f = width as f32;
        let pad_x = config.layout.padding_x as f32;
        let pad_y = config.layout.padding_y as f32;
        let icon_size = config.layout.icon_size as f32;
        let icon_gap = config.layout.icon_gap as f32;
        let line_gap = config.layout.line_gap as f32;

        let mut cursor_y = 0.0_f32;
        let mut hit_regions = Vec::new();

        // 1. Optional top hero image.
        let hero_rect = assets.hero.as_ref().map(|_| {
            let rect = RectF::new(0.0, cursor_y, width_f, config.layout.hero_height as f32);
            cursor_y += rect.h;
            rect
        });

        // 2. Header band (icon + Text1/2/3 + attribution + optional app_name/menu/close).
        let header_top = cursor_y;
        let has_icon = assets.icon.is_some();

        let title_h = font.line_height(config.font.size_title);
        let body_h = font.line_height(config.font.size_body);
        let line_count = toast.texts.len().clamp(1, 3);

        let text_block_h = match line_count {
            1 => title_h,
            2 => title_h + line_gap + body_h,
            _ => title_h + line_gap + body_h + line_gap + body_h,
        };

        let content_h = if has_icon {
            text_block_h.max(icon_size)
        } else {
            text_block_h
        };
        let header_h = (pad_y * 2.0 + content_h).ceil();
        let header_rect = RectF::new(0.0, header_top, width_f, header_h);

        let icon_rect = if has_icon {
            let iy = header_top + (header_h - icon_size) * 0.5;
            Some(RectF::new(pad_x, iy, icon_size, icon_size))
        } else {
            None
        };

        // When no icon exists, Text1/2/3 take the icon space directly!
        let text_x = if has_icon {
            pad_x + icon_size + icon_gap
        } else {
            pad_x
        };
        let text_y = header_top + (header_h - text_block_h) * 0.5;
        let text_max_w = (width_f - text_x - pad_x).max(40.0);

        let show_controls = match config.layout.show_controls {
            ControlsVisibility::Always => true,
            ControlsVisibility::Hover => ui.hovered,
            ControlsVisibility::Interactive => toast.is_interactive() || ui.hovered,
        };

        let (close_rect, menu_rect) = if show_controls {
            let btn_sz = 22.0_f32;
            let ctrl_y = header_top + pad_y - 2.0;
            let close_r = RectF::new(width_f - pad_x - btn_sz, ctrl_y, btn_sz, btn_sz);
            let menu_r = RectF::new(close_r.x - btn_sz - 4.0, ctrl_y, btn_sz, btn_sz);
            hit_regions.push(HitRegion {
                target: HitTarget::CloseButton,
                rect: close_r,
            });
            hit_regions.push(HitRegion {
                target: HitTarget::MenuButton,
                rect: menu_r,
            });
            (Some(close_r), Some(menu_r))
        } else {
            (None, None)
        };

        cursor_y = header_top + header_h;

        // 3. Optional bottom inline image.
        let inline_image_rect = assets.inline_img.as_ref().map(|_| {
            let rect = RectF::new(
                0.0,
                cursor_y,
                width_f,
                config.layout.inline_image_height as f32,
            );
            cursor_y += rect.h;
            rect
        });

        // 4. Interactive inputs (`input[type="text"]` and `input[type="selection"]`).
        let control_gap = config.layout.control_gap as f32;
        let input_h = config.layout.input_height as f32;
        let inner_w = (width_f - pad_x * 2.0).max(60.0);

        if !toast.inputs.is_empty() {
            cursor_y += 2.0;
            for (idx, input) in toast.inputs.iter().enumerate() {
                match input {
                    ToastInput::Text { .. } => {
                        let rect = RectF::new(pad_x, cursor_y, inner_w, input_h);
                        hit_regions.push(HitRegion {
                            target: HitTarget::TextInput(idx),
                            rect,
                        });
                        cursor_y += input_h + control_gap;
                    }
                    ToastInput::Selection { items, .. } => {
                        let header_r = RectF::new(pad_x, cursor_y, inner_w, input_h);
                        hit_regions.push(HitRegion {
                            target: HitTarget::SelectionHeader(idx),
                            rect: header_r,
                        });
                        cursor_y += input_h;

                        if ui.expanded_selection == Some(idx) {
                            let selected_id = ui.selected_ids.get(idx).map_or("", String::as_str);
                            for (opt_idx, opt) in items.iter().enumerate() {
                                if opt.id == selected_id {
                                    continue;
                                }
                                let opt_r = RectF::new(pad_x, cursor_y, inner_w, input_h);
                                hit_regions.push(HitRegion {
                                    target: HitTarget::SelectionOption(idx, opt_idx),
                                    rect: opt_r,
                                });
                                cursor_y += input_h;
                            }
                        }
                        cursor_y += control_gap;
                    }
                }
            }
        }

        // 5. Interactive corner-bracket action buttons.
        if !toast.actions.is_empty() {
            if toast.inputs.is_empty() {
                cursor_y += 4.0;
            } else {
                cursor_y += 2.0;
            }
            let btn_count = toast.actions.len();
            let btn_h = config.layout.button_height as f32;
            let btn_gap = if btn_count == 2 { 28.0_f32 } else { 12.0_f32 };
            let total_gaps = btn_gap * (btn_count.saturating_sub(1) as f32);
            let btn_w = ((inner_w - total_gaps) / (btn_count as f32)).max(48.0);

            for idx in 0..btn_count {
                let bx = pad_x + (idx as f32) * (btn_w + btn_gap);
                let rect = RectF::new(bx, cursor_y, btn_w, btn_h);
                hit_regions.push(HitRegion {
                    target: HitTarget::ActionButton(idx),
                    rect,
                });
            }
            cursor_y += btn_h + pad_y;
        }

        let total_height = (cursor_y.ceil() as u32).max(48);
        hit_regions.push(HitRegion {
            target: HitTarget::Body,
            rect: RectF::new(0.0, 0.0, width_f, total_height as f32),
        });

        Self {
            width,
            height: total_height,
            hero_rect,
            header_rect,
            icon_rect,
            text_x,
            text_max_w,
            text_y,
            show_controls,
            close_rect,
            menu_rect,
            inline_image_rect,
            hit_regions,
        }
    }

    /// Resolve which interactive element (if any) lies under `(px, py)`.
    #[must_use]
    pub fn hit_test(&self, px: f32, py: f32) -> HitTarget {
        for region in &self.hit_regions {
            if region.rect.contains(px, py) {
                return region.target;
            }
        }
        HitTarget::Body
    }
}

/// Render a toast notification into a fresh `tiny_skia::Pixmap` and return both
/// the pixmap and computed [`ToastLayout`].
#[must_use]
pub fn render_toast(
    toast: &ToastNotification,
    assets: &PreparedAssets,
    ui: &ToastUiState,
    config: &Config,
    font: &mut FontEngine,
) -> Option<(Pixmap, ToastLayout)> {
    let layout = ToastLayout::compute(toast, assets, ui, config, font);
    let mut pixmap = Pixmap::new(layout.width, layout.height)?;
    let width_f = layout.width as f32;
    let height_f = layout.height as f32;

    // 1. Solid dark base background.
    pixmap.fill(config.colors.background.to_skia());

    // 2. Ambient dominant-color glow in header band (behind icon or left edge).
    draw_ambient_glow(
        &mut pixmap,
        layout.header_rect,
        layout.icon_rect,
        assets.accent,
        config,
    );

    // 3. Optional hero image at top & inline image below header.
    if let (Some(hero_rect), Some(hero_img)) = (layout.hero_rect, assets.hero.as_ref()) {
        draw_rgba_image(&mut pixmap, hero_img, hero_rect.x, hero_rect.y, false);
    }
    if let (Some(inline_rect), Some(inline_img)) =
        (layout.inline_image_rect, assets.inline_img.as_ref())
    {
        draw_rgba_image(&mut pixmap, inline_img, inline_rect.x, inline_rect.y, false);
    }

    // 4. Circular profile/app icon (when present).
    if let (Some(icon_rect), Some(icon_img)) = (layout.icon_rect, assets.icon.as_ref()) {
        draw_rgba_image(&mut pixmap, icon_img, icon_rect.x, icon_rect.y, true);
    }

    // 5. Header text lines (Text1 + #attribution, Text2, Text3) and top-right controls.
    draw_header_text_and_controls(&mut pixmap, toast, &layout, ui, config, font);

    // 6. Interactive inputs & selection dropdowns.
    draw_inputs(&mut pixmap, toast, &layout, ui, config, font);

    // 7. Interactive corner-bracket action buttons.
    draw_action_buttons(&mut pixmap, toast, &layout, assets.accent, ui, config, font);

    // 8. Signature dominant-color border gradient (left solid + top/bottom left-to-right fade).
    let border_band = if layout.hero_rect.is_some() && !toast.is_interactive() {
        // Matches hero-image mockup: bright border wraps the header/text section + subtle top edge.
        draw_top_accent_line(
            &mut pixmap,
            0.0,
            width_f,
            assets.accent.with_alpha_f32(0.55),
            1.0,
            config.colors.border_fade_stop,
        );
        layout.header_rect
    } else {
        RectF::new(0.0, 0.0, width_f, height_f)
    };
    draw_accent_border(&mut pixmap, border_band, assets.accent, config);

    Some((pixmap, layout))
}

/// Pack a premultiplied `tiny_skia::Pixmap` into `softbuffer`'s `0x00RRGGBB` pixel slice.
pub fn copy_pixmap_to_softbuffer(pixmap: &Pixmap, dst: &mut [u32]) {
    for (src, out) in pixmap.pixels().iter().zip(dst.iter_mut()) {
        let r = u32::from(src.red());
        let g = u32::from(src.green());
        let b = u32::from(src.blue());
        *out = (r << 16) | (g << 8) | b;
    }
}

fn draw_ambient_glow(
    pixmap: &mut Pixmap,
    header_rect: RectF,
    icon_rect: Option<RectF>,
    accent: RgbaColor,
    config: &Config,
) {
    if config.colors.glow_opacity <= 0.001 {
        return;
    }
    let Some(rect) = header_rect.to_skia() else {
        return;
    };

    let (cx, cy) = icon_rect.map_or_else(
        || (0.0, header_rect.y + header_rect.h * 0.5),
        |ir| (ir.x + ir.w * 0.35, ir.y + ir.h * 0.5),
    );
    let radius = (header_rect.w * config.colors.glow_spread).max(header_rect.h * 0.95);

    let inner = accent.with_alpha_f32(config.colors.glow_opacity).to_skia();
    let mid = accent
        .with_alpha_f32(config.colors.glow_opacity * 0.35)
        .to_skia();
    let outer = Color::from_rgba8(accent.r, accent.g, accent.b, 0);

    if let Some(shader) = RadialGradient::new(
        Point::from_xy(cx, cy),
        Point::from_xy(cx, cy),
        radius,
        vec![
            GradientStop::new(0.0, inner),
            GradientStop::new(0.55, mid),
            GradientStop::new(1.0, outer),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let paint = Paint {
            shader,
            anti_alias: true,
            ..Paint::default()
        };
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

fn draw_accent_border(pixmap: &mut Pixmap, band: RectF, accent: RgbaColor, config: &Config) {
    let bw = config.colors.border_width;
    if bw <= 0.01 {
        return;
    }
    let fade_stop = config.colors.border_fade_stop;

    // Left vertical solid edge in full accent color.
    if let Some(left_rect) = Rect::from_xywh(band.x, band.y, bw, band.h) {
        let mut paint = Paint::default();
        paint.set_color(accent.to_skia());
        pixmap.fill_rect(left_rect, &paint, Transform::identity(), None);
    }

    // Top horizontal gradient edge fading from accent (left) to transparent.
    draw_top_accent_line(pixmap, band.y, band.w, accent, bw, fade_stop);

    // Bottom horizontal gradient edge fading from accent (left) to transparent.
    let bottom_y = (band.y + band.h - bw).max(band.y);
    draw_top_accent_line(pixmap, bottom_y, band.w, accent, bw, fade_stop);
}

fn draw_top_accent_line(
    pixmap: &mut Pixmap,
    y: f32,
    width: f32,
    accent: RgbaColor,
    thickness: f32,
    fade_stop: f32,
) {
    let fade_end_x = (width * fade_stop).max(12.0);
    let Some(rect) = Rect::from_xywh(0.0, y, fade_end_x.min(width), thickness) else {
        return;
    };
    let start_col = accent.to_skia();
    let mid_col = accent.with_alpha_f32(0.45).to_skia();
    let end_col = Color::from_rgba8(accent.r, accent.g, accent.b, 0);

    if let Some(shader) = LinearGradient::new(
        Point::from_xy(0.0, y),
        Point::from_xy(fade_end_x, y),
        vec![
            GradientStop::new(0.0, start_col),
            GradientStop::new(0.45, mid_col),
            GradientStop::new(1.0, end_col),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let paint = Paint {
            shader,
            anti_alias: false,
            ..Paint::default()
        };
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

fn draw_header_text_and_controls(
    pixmap: &mut Pixmap,
    toast: &ToastNotification,
    layout: &ToastLayout,
    ui: &ToastUiState,
    config: &Config,
    font: &mut FontEngine,
) {
    let mut right_limit_line1 = layout.width as f32 - config.layout.padding_x as f32;

    // Draw top-right controls (`app_name`, menu `≡`, close `×`) first so line 1 respects their space.
    if layout.show_controls {
        if let Some(close_r) = layout.close_rect {
            let close_glyph = font.resolve_icon(&config.font.glyph_close, "x").to_owned();
            let col = if ui.hovered_target == Some(HitTarget::CloseButton) {
                config.colors.control_icon_hover
            } else {
                config.colors.control_icon
            };
            let gw = font.measure_width(&close_glyph, config.font.size_icon);
            let gh = font.line_height(config.font.size_icon);
            font.draw_text(
                pixmap,
                &close_glyph,
                close_r.x + (close_r.w - gw) * 0.5,
                close_r.y + (close_r.h - gh) * 0.5,
                config.font.size_icon,
                col,
            );
            right_limit_line1 = close_r.x - 6.0;
        }

        if let Some(menu_r) = layout.menu_rect {
            let menu_glyph = font.resolve_icon(&config.font.glyph_menu, "=").to_owned();
            let col = if ui.hovered_target == Some(HitTarget::MenuButton) || ui.menu_open {
                config.colors.control_icon_hover
            } else {
                config.colors.control_icon
            };
            let gw = font.measure_width(&menu_glyph, config.font.size_icon);
            let gh = font.line_height(config.font.size_icon);
            font.draw_text(
                pixmap,
                &menu_glyph,
                menu_r.x + (menu_r.w - gw) * 0.5,
                menu_r.y + (menu_r.h - gh) * 0.5,
                config.font.size_icon,
                col,
            );
            right_limit_line1 = menu_r.x - 10.0;
        }

        if !toast.app_name.is_empty() {
            let app_label =
                font.truncate_to_width(&toast.app_name, config.font.size_app_name, 110.0);
            let app_w = font.measure_width(&app_label, config.font.size_app_name);
            let app_x = right_limit_line1 - app_w;
            let app_y = layout.header_rect.y + config.layout.padding_y as f32;
            font.draw_text(
                pixmap,
                &app_label,
                app_x,
                app_y,
                config.font.size_app_name,
                config.colors.app_name,
            );
            right_limit_line1 = app_x - 10.0;
        }
    }

    let title_h = font.line_height(config.font.size_title);
    let body_h = font.line_height(config.font.size_body);
    let line_gap = config.layout.line_gap as f32;

    // Text1 + inline #attribution
    let mut line_y = layout.text_y;
    let line1_budget = (right_limit_line1 - layout.text_x).max(40.0);
    if let Some(text1) = toast.text1() {
        let attr_str = toast.attribution.as_deref().unwrap_or("");
        let (t1_budget, has_attr) = if attr_str.is_empty() {
            (line1_budget, false)
        } else {
            ((line1_budget * 0.62).max(50.0), true)
        };
        let t1 = font.truncate_to_width(text1, config.font.size_title, t1_budget);
        let t1_w = font.draw_text(
            pixmap,
            &t1,
            layout.text_x,
            line_y,
            config.font.size_title,
            config.colors.text1,
        );

        if has_attr {
            let attr_x = layout.text_x + t1_w + 16.0;
            let attr_budget = (right_limit_line1 - attr_x).max(0.0);
            if attr_budget > 20.0 {
                let attr_text =
                    font.truncate_to_width(attr_str, config.font.size_attribution, attr_budget);
                let attr_y =
                    line_y + (title_h - font.line_height(config.font.size_attribution)) * 0.5;
                font.draw_text(
                    pixmap,
                    &attr_text,
                    attr_x,
                    attr_y,
                    config.font.size_attribution,
                    config.colors.attribution,
                );
            }
        }
    }
    line_y += title_h + line_gap;

    // Text2
    if let Some(text2) = toast.text2() {
        let t2 = font.truncate_to_width(text2, config.font.size_body, layout.text_max_w);
        font.draw_text(
            pixmap,
            &t2,
            layout.text_x,
            line_y,
            config.font.size_body,
            config.colors.text2,
        );
        line_y += body_h + line_gap;
    }

    // Text3
    if let Some(text3) = toast.text3() {
        let t3 = font.truncate_to_width(text3, config.font.size_body, layout.text_max_w);
        font.draw_text(
            pixmap,
            &t3,
            layout.text_x,
            line_y,
            config.font.size_body,
            config.colors.text3,
        );
    }
}

fn draw_inputs(
    pixmap: &mut Pixmap,
    toast: &ToastNotification,
    layout: &ToastLayout,
    ui: &ToastUiState,
    config: &Config,
    font: &mut FontEngine,
) {
    let ctrl_size = config.font.size_control;
    let icon_size = config.font.size_icon;
    let ctrl_h = font.line_height(ctrl_size);
    let icon_h = font.line_height(icon_size);

    for region in &layout.hit_regions {
        match region.target {
            HitTarget::TextInput(idx) => {
                let Some(ToastInput::Text { placeholder, .. }) = toast.inputs.get(idx) else {
                    continue;
                };
                let focused = ui.focused_input == Some(idx);
                let border_col = if focused {
                    config.colors.input_border_focus
                } else {
                    config.colors.input_border
                };
                draw_bordered_box(pixmap, region.rect, config.colors.input_bg, border_col, 1.0);

                let chevron = font
                    .resolve_icon(&config.font.glyph_input_chevron, ">")
                    .to_owned();
                let icon_x = region.rect.x + 10.0;
                let icon_y = region.rect.y + (region.rect.h - icon_h) * 0.5;
                font.draw_text(
                    pixmap,
                    &chevron,
                    icon_x,
                    icon_y,
                    icon_size,
                    config.colors.input_text,
                );

                let text_x = region.rect.x + 30.0;
                let text_y = region.rect.y + (region.rect.h - ctrl_h) * 0.5;
                let value = ui.input_values.get(idx).map_or("", String::as_str);
                let (display, col) = if value.is_empty() {
                    let fallback = if placeholder.is_empty() {
                        "Type a reply..."
                    } else {
                        placeholder.as_str()
                    };
                    (fallback, config.colors.input_placeholder)
                } else {
                    (value, config.colors.input_text)
                };
                let clipped =
                    font.truncate_to_width(display, ctrl_size, (region.rect.w - 42.0).max(20.0));
                let drawn_w = font.draw_text(pixmap, &clipped, text_x, text_y, ctrl_size, col);

                if focused {
                    let caret_x = if value.is_empty() {
                        text_x
                    } else {
                        text_x + drawn_w + 1.0
                    };
                    if let Some(caret) =
                        Rect::from_xywh(caret_x, region.rect.y + 7.0, 1.5, region.rect.h - 14.0)
                    {
                        let mut p = Paint::default();
                        p.set_color(config.colors.input_text.to_skia());
                        pixmap.fill_rect(caret, &p, Transform::identity(), None);
                    }
                }
            }
            HitTarget::SelectionHeader(idx) => {
                let Some(ToastInput::Selection { items, .. }) = toast.inputs.get(idx) else {
                    continue;
                };
                let expanded = ui.expanded_selection == Some(idx);
                let border_col = if expanded || ui.hovered_target == Some(region.target) {
                    config.colors.input_border_focus
                } else {
                    config.colors.input_border
                };
                draw_bordered_box(pixmap, region.rect, config.colors.input_bg, border_col, 1.0);

                let chevron = if expanded {
                    font.resolve_icon(&config.font.glyph_select_chevron_up, "^")
                        .to_owned()
                } else {
                    font.resolve_icon(&config.font.glyph_select_chevron, "v")
                        .to_owned()
                };
                font.draw_text(
                    pixmap,
                    &chevron,
                    region.rect.x + 10.0,
                    region.rect.y + (region.rect.h - icon_h) * 0.5,
                    icon_size,
                    config.colors.input_text,
                );

                let selected_id = ui.selected_ids.get(idx).map_or("", String::as_str);
                let label = items
                    .iter()
                    .find(|it| it.id == selected_id)
                    .or_else(|| items.first())
                    .map_or("", |it| it.content.as_str());
                let clipped =
                    font.truncate_to_width(label, ctrl_size, (region.rect.w - 42.0).max(20.0));
                font.draw_text(
                    pixmap,
                    &clipped,
                    region.rect.x + 30.0,
                    region.rect.y + (region.rect.h - ctrl_h) * 0.5,
                    ctrl_size,
                    config.colors.input_text,
                );
            }
            HitTarget::SelectionOption(idx, opt_idx) => {
                let Some(ToastInput::Selection { items, .. }) = toast.inputs.get(idx) else {
                    continue;
                };
                let Some(opt) = items.get(opt_idx) else {
                    continue;
                };
                let hovered = ui.hovered_target == Some(region.target);
                let fill = if hovered {
                    config.colors.selection_hover_bg
                } else {
                    config.colors.input_bg
                };
                let border = config.colors.input_border.with_alpha_f32(0.55);
                draw_bordered_box(pixmap, region.rect, fill, border, 1.0);

                let clipped = font.truncate_to_width(
                    &opt.content,
                    ctrl_size,
                    (region.rect.w - 42.0).max(20.0),
                );
                let text_col = if hovered {
                    config.colors.input_text
                } else {
                    config.colors.input_placeholder
                };
                font.draw_text(
                    pixmap,
                    &clipped,
                    region.rect.x + 30.0,
                    region.rect.y + (region.rect.h - ctrl_h) * 0.5,
                    ctrl_size,
                    text_col,
                );
            }
            _ => {}
        }
    }
}

fn draw_action_buttons(
    pixmap: &mut Pixmap,
    toast: &ToastNotification,
    layout: &ToastLayout,
    accent: RgbaColor,
    ui: &ToastUiState,
    config: &Config,
    font: &mut FontEngine,
) {
    let ctrl_size = config.font.size_control;
    let ctrl_h = font.line_height(ctrl_size);

    for region in &layout.hit_regions {
        let HitTarget::ActionButton(idx) = region.target else {
            continue;
        };
        let Some(action) = toast.actions.get(idx) else {
            continue;
        };
        let hovered = ui.hovered_target == Some(region.target);

        if hovered {
            if let Some(sk_rect) = region.rect.to_skia() {
                let mut fill_paint = Paint::default();
                fill_paint.set_color(config.colors.button_hover_bg.to_skia());
                pixmap.fill_rect(sk_rect, &fill_paint, Transform::identity(), None);
            }
        }

        let bracket_col = if hovered {
            accent
        } else {
            config.colors.button_bracket
        };
        draw_corner_brackets(
            pixmap,
            region.rect,
            config.layout.bracket_length,
            config.layout.bracket_thickness,
            bracket_col,
        );

        let label =
            font.truncate_to_width(&action.content, ctrl_size, (region.rect.w - 16.0).max(16.0));
        let lw = font.measure_width(&label, ctrl_size);
        font.draw_text(
            pixmap,
            &label,
            region.rect.x + (region.rect.w - lw) * 0.5,
            region.rect.y + (region.rect.h - ctrl_h) * 0.5,
            ctrl_size,
            config.colors.button_text,
        );
    }
}

fn draw_bordered_box(
    pixmap: &mut Pixmap,
    rect: RectF,
    fill: RgbaColor,
    border: RgbaColor,
    thickness: f32,
) {
    if let Some(sk_rect) = rect.to_skia() {
        let mut fill_paint = Paint::default();
        fill_paint.set_color(fill.to_skia());
        pixmap.fill_rect(sk_rect, &fill_paint, Transform::identity(), None);

        let mut pb = PathBuilder::new();
        pb.push_rect(sk_rect);
        if let Some(path) = pb.finish() {
            let mut stroke_paint = Paint::default();
            stroke_paint.set_color(border.to_skia());
            let stroke = Stroke {
                width: thickness,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &stroke_paint, &stroke, Transform::identity(), None);
        }
    }
}

/// Draw four L-shaped corner brackets framing an action button (`┌ ┐ └ ┘`).
fn draw_corner_brackets(
    pixmap: &mut Pixmap,
    rect: RectF,
    arm: f32,
    thickness: f32,
    color: RgbaColor,
) {
    let x0 = rect.x + 0.5;
    let y0 = rect.y + 0.5;
    let x1 = rect.x + rect.w - 0.5;
    let y1 = rect.y + rect.h - 0.5;
    let h_arm = arm.min(rect.w * 0.35);
    let v_arm = (arm * 0.65).min(rect.h * 0.35);

    let mut pb = PathBuilder::new();
    // Top-left
    pb.move_to(x0, y0 + v_arm);
    pb.line_to(x0, y0);
    pb.line_to(x0 + h_arm, y0);
    // Top-right
    pb.move_to(x1 - h_arm, y0);
    pb.line_to(x1, y0);
    pb.line_to(x1, y0 + v_arm);
    // Bottom-left
    pb.move_to(x0, y1 - v_arm);
    pb.line_to(x0, y1);
    pb.line_to(x0 + h_arm, y1);
    // Bottom-right
    pb.move_to(x1 - h_arm, y1);
    pb.line_to(x1, y1);
    pb.line_to(x1, y1 - v_arm);

    if let Some(path) = pb.finish() {
        let mut paint = Paint {
            anti_alias: false,
            ..Paint::default()
        };
        paint.set_color(color.to_skia());
        let stroke = Stroke {
            width: thickness,
            line_cap: LineCap::Square,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_rgba_image(pixmap: &mut Pixmap, img: &RgbaImage, dst_x: f32, dst_y: f32, circular: bool) {
    let (img_w, img_h) = img.dimensions();
    if img_w == 0 || img_h == 0 {
        return;
    }
    let Some(mut src_pm) = Pixmap::new(img_w, img_h) else {
        return;
    };
    for (src_px, dst_px) in img.pixels().zip(src_pm.pixels_mut().iter_mut()) {
        let [red, green, blue, alpha] = src_px.0;
        let af = f32::from(alpha) / 255.0;
        let pr = (f32::from(red) * af).round() as u8;
        let pg = (f32::from(green) * af).round() as u8;
        let pb = (f32::from(blue) * af).round() as u8;
        if let Some(premul) = tiny_skia::PremultipliedColorU8::from_rgba(pr, pg, pb, alpha) {
            *dst_px = premul;
        }
    }

    let clip_mask = if circular {
        let mut mask = Mask::new(pixmap.width(), pixmap.height());
        if let Some(ref mut m) = mask {
            let radius = (img_w.min(img_h) as f32) * 0.5;
            if let Some(circle) = PathBuilder::from_circle(dst_x + radius, dst_y + radius, radius) {
                m.fill_path(&circle, FillRule::Winding, true, Transform::identity());
            }
        }
        mask
    } else {
        None
    };

    let paint = PixmapPaint {
        opacity: 1.0,
        blend_mode: tiny_skia::BlendMode::SourceOver,
        quality: tiny_skia::FilterQuality::Bilinear,
    };
    pixmap.draw_pixmap(
        dst_x.round() as i32,
        dst_y.round() as i32,
        src_pm.as_ref(),
        &paint,
        Transform::identity(),
        clip_mask.as_ref(),
    );
}

fn load_cover_image(
    path: &Path,
    target_w: u32,
    target_h: u32,
    max_bytes: usize,
    max_dim: u32,
) -> Option<RgbaImage> {
    check_image_file_limits(path, max_bytes, max_dim).ok()?;
    let dyn_img = image::open(path).ok()?;
    Some(resize_cover(&dyn_img.to_rgba8(), target_w, target_h))
}

/// Center-crop and scale an image to cover `(target_w, target_h)` cleanly.
#[must_use]
pub fn resize_cover(src: &RgbaImage, target_w: u32, target_h: u32) -> RgbaImage {
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 || target_w == 0 || target_h == 0 {
        return RgbaImage::new(target_w.max(1), target_h.max(1));
    }
    let scale = (target_w as f32 / sw as f32).max(target_h as f32 / sh as f32);
    let scaled_w = ((sw as f32) * scale).round().max(target_w as f32) as u32;
    let scaled_h = ((sh as f32) * scale).round().max(target_h as f32) as u32;
    let resized = image::imageops::resize(src, scaled_w, scaled_h, FilterType::Triangle);
    let crop_x = (scaled_w.saturating_sub(target_w)) / 2;
    let crop_y = (scaled_h.saturating_sub(target_h)) / 2;
    image::imageops::crop_imm(&resized, crop_x, crop_y, target_w, target_h).to_image()
}

/// Helper to keep unused `Shader` import out if not referenced directly.
#[allow(dead_code)]
const fn _assert_shader_type(_: &Shader<'_>) {}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;
    use crate::toast::{SelectionOption, ToastAction};

    #[test]
    fn iconless_toast_uses_white_accent_and_shifts_text_left() {
        let config = Config::default();
        let font = FontEngine::load(&config.font).unwrap();
        let toast = ToastNotification {
            texts: vec!["Text1".to_owned(), "Text2".to_owned()],
            ..ToastNotification::default()
        };

        let no_icon_assets = PreparedAssets::from_in_memory(None, None, None, &config);
        assert_eq!(no_icon_assets.accent, RgbaColor::WHITE);

        let ui = ToastUiState::from_toast(&toast);
        let no_icon_layout = ToastLayout::compute(&toast, &no_icon_assets, &ui, &config, &font);
        assert!(no_icon_layout.icon_rect.is_none());
        assert!(
            (no_icon_layout.text_x - config.layout.padding_x as f32).abs() < f32::EPSILON,
            "Text1/2/3 must occupy the icon space when no icon is present"
        );

        let red_icon = RgbaImage::from_pixel(32, 32, Rgba([220, 20, 30, 255]));
        let with_icon_assets = PreparedAssets::from_in_memory(Some(red_icon), None, None, &config);
        let with_icon_layout = ToastLayout::compute(&toast, &with_icon_assets, &ui, &config, &font);
        assert!(with_icon_layout.icon_rect.is_some());
        assert!(with_icon_layout.text_x > no_icon_layout.text_x + 40.0);
    }

    #[test]
    fn renders_interactive_toast_and_hits_controls() {
        let config = Config::default();
        let mut font = FontEngine::load(&config.font).unwrap();
        let toast = ToastNotification {
            app_name: "app_name".to_owned(),
            texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
            attribution: Some("#attribution".to_owned()),
            inputs: vec![
                ToastInput::Text {
                    id: "reply".to_owned(),
                    title: String::new(),
                    placeholder: "input[type=\"text\"]".to_owned(),
                    value: String::new(),
                },
                ToastInput::Selection {
                    id: "sel".to_owned(),
                    title: String::new(),
                    selected_id: "1".to_owned(),
                    items: vec![
                        SelectionOption {
                            id: "1".to_owned(),
                            content: "selection[1]".to_owned(),
                        },
                        SelectionOption {
                            id: "2".to_owned(),
                            content: "selection[2]".to_owned(),
                        },
                    ],
                },
            ],
            actions: vec![
                ToastAction {
                    content: "button[1]".to_owned(),
                    arguments: "a".to_owned(),
                    ..ToastAction::default()
                },
                ToastAction {
                    content: "button[2]".to_owned(),
                    arguments: "b".to_owned(),
                    ..ToastAction::default()
                },
            ],
            ..ToastNotification::default()
        };

        let icon = RgbaImage::from_pixel(48, 48, Rgba([225, 25, 35, 255]));
        let assets = PreparedAssets::from_in_memory(Some(icon), None, None, &config);
        let mut ui = ToastUiState::from_toast(&toast);
        ui.expanded_selection = Some(1);

        let (pixmap, layout) = render_toast(&toast, &assets, &ui, &config, &mut font).unwrap();
        assert_eq!(pixmap.width(), config.position.width);
        assert!(pixmap.height() > 200);

        // Verify left-border pixel carries the extracted red accent.
        let left_px = pixmap.pixel(0, 20).unwrap();
        assert!(left_px.red() > 180 && left_px.blue() < 80);

        // Verify interactive hit-testing locates buttons and close button.
        let close_r = layout.close_rect.unwrap();
        assert_eq!(
            layout.hit_test(close_r.x + 5.0, close_r.y + 5.0),
            HitTarget::CloseButton
        );
        let btn_region = layout
            .hit_regions
            .iter()
            .find(|r| r.target == HitTarget::ActionButton(0))
            .unwrap();
        assert_eq!(
            layout.hit_test(btn_region.rect.x + 10.0, btn_region.rect.y + 10.0),
            HitTarget::ActionButton(0)
        );
    }
}
