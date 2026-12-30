//! `tiny-skia` toast layout, hit-testing, and 2D vector/image renderer.
//!
//! Renders every Windows 10/11 toast variant:
//! - Compact 2-line and 3-line toasts
//! - Iconless toasts (white accent, `Text1`/`Text2`/`Text3` expand into icon space)
//! - Top hero image and bottom inline image toasts
//! - Interactive toasts with `input[type="text"]`, expandable `selection` dropdowns,
//!   and corner-bracket (`┌ ┐ └ ┘`) action buttons
//! - Dominant-color solid border and ambient glow

use std::path::Path;

use image::imageops::FilterType;
use image::RgbaImage;
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Point,
    RadialGradient, Rect, Shader, SpreadMode, Stroke, Transform,
};

use crate::color::extract_dominant_color;
use crate::config::{Config, ControlsVisibility, RgbaColor};
use crate::font::FontEngine;
use crate::security::{check_image_bytes_limits, check_image_file_limits};
use crate::toast::{ToastImage, ToastInput, ToastNotification};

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
    /// Small app/website icon rendered beside `app_name` in the top-right header.
    pub app_badge: Option<RgbaImage>,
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
            .app_logo_override
            .as_ref()
            .and_then(|img| load_toast_image(img, icon_px, icon_px, max_bytes, max_dim))
            .or_else(|| {
                toast.app_icon_bytes.as_deref().and_then(|bytes| {
                    load_cover_image_from_bytes(bytes, icon_px, icon_px, max_bytes, max_dim)
                })
            })
            .or_else(|| {
                toast.app_icon_path.as_deref().and_then(|p| {
                    if p.is_file() {
                        load_cover_image(p, icon_px, icon_px, max_bytes, max_dim)
                    } else {
                        None
                    }
                })
            })
            .or_else(|| {
                #[cfg(windows)]
                {
                    if !toast.app_id.is_empty() {
                        return load_aumid_icon(&toast.app_id, icon_px);
                    }
                }
                None
            });

        let badge_px = (config.font.size_app_name.round() as u32).clamp(12, 18);
        let app_badge = toast
            .app_icon_bytes
            .as_deref()
            .and_then(|bytes| {
                load_cover_image_from_bytes(bytes, badge_px, badge_px, max_bytes, max_dim)
            })
            .or_else(|| {
                toast.app_icon_path.as_deref().and_then(|p| {
                    if p.is_file() {
                        load_cover_image(p, badge_px, badge_px, max_bytes, max_dim)
                    } else {
                        None
                    }
                })
            })
            .or_else(|| {
                #[cfg(windows)]
                {
                    if !toast.app_id.is_empty() {
                        return load_aumid_icon(&toast.app_id, badge_px);
                    }
                }
                None
            });

        let hero = toast.hero_image.as_ref().and_then(|img| {
            load_toast_image(img, width, config.layout.hero_height, max_bytes, max_dim)
        });

        let inline_img = toast.inline_image.as_ref().and_then(|img| {
            load_toast_image(
                img,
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
            app_badge,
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
            app_badge: None,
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
    /// Smoothly animated visibility (`0.0..=1.0`) for hover-revealed `≡` and `×` icons.
    pub controls_alpha: f32,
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
            controls_alpha: if toast.is_interactive() { 1.0 } else { 0.0 },
        }
    }
}

/// Placement of the optional `#attribution` label relative to the title block.
#[derive(Debug, Clone, PartialEq)]
pub enum AttributionLayout {
    /// Drawn inline after the final wrapped title line.
    Inline {
        /// Left X coordinate for the attribution text.
        x: f32,
        /// Attribution text to draw.
        text: String,
    },
    /// Drawn on its own line immediately below the wrapped title lines.
    OwnLine(String),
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
    /// Wrapped lines for `Text1` (title).
    pub title_lines: Vec<String>,
    /// Resolved placement for `#attribution`, if present.
    pub attribution: Option<AttributionLayout>,
    /// Wrapped lines for `Text2` (primary body).
    pub body1_lines: Vec<String>,
    /// Wrapped lines for `Text3` (secondary body).
    pub body2_lines: Vec<String>,
    /// Whether top-right menu / close controls are shown (`controls_alpha > 0`).
    pub show_controls: bool,
    /// Animated opacity/slide progress (`0.0..=1.0`) for menu (`≡`) and close (`×`) icons.
    pub controls_alpha: f32,
    /// Right edge X coordinate for the always-visible `app_name` title.
    pub app_name_right_x: f32,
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

        // When no icon exists, Text1/2/3 take the icon space directly!
        let text_x = if has_icon {
            pad_x + icon_size + icon_gap
        } else {
            pad_x
        };
        let text_max_w = (width_f - text_x - pad_x).max(40.0);

        let controls_alpha = match config.layout.show_controls {
            ControlsVisibility::Always => 1.0_f32,
            ControlsVisibility::Hover => ui.controls_alpha.clamp(0.0, 1.0),
            ControlsVisibility::Interactive => {
                if toast.is_interactive() {
                    1.0_f32
                } else {
                    ui.controls_alpha.clamp(0.0, 1.0)
                }
            }
        };
        let show_controls = controls_alpha > 0.01;

        let btn_sz = 22.0_f32;
        let ctrl_y = header_top + pad_y - 2.0;
        let close_final_x = width_f - pad_x - btn_sz;
        let menu_final_x = close_final_x - btn_sz - 4.0;
        let controls_span = (width_f - pad_x) - (menu_final_x - 10.0);

        // Smoothly glide `app_name` left as `≡` and `×` fade/slide in, while keeping
        // `app_name` always visible even when un-hovered.
        let app_name_right_x = (width_f - pad_x) - controls_span * controls_alpha;

        let (close_rect, menu_rect) = if show_controls {
            let slide_x = (1.0 - controls_alpha) * 6.0;
            let close_r = RectF::new(close_final_x + slide_x, ctrl_y, btn_sz, btn_sz);
            let menu_r = RectF::new(menu_final_x + slide_x, ctrl_y, btn_sz, btn_sz);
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

        // Reserve space on line 1 for `app_name` (+ optional small app/website badge) + controls
        // so `Text1` never jumps on hover.
        let mut right_limit_line1 = menu_final_x - 10.0;
        if !toast.app_name.is_empty() {
            let app_label =
                font.truncate_to_width(&toast.app_name, config.font.size_app_name, 110.0);
            let app_w = font.measure_width(&app_label, config.font.size_app_name);
            right_limit_line1 -= app_w + 10.0;
            if let Some(ref badge) = assets.app_badge {
                right_limit_line1 -= badge.width() as f32 + 5.0;
            }
        }

        let title_h = font.line_height(config.font.size_title);
        let body_h = font.line_height(config.font.size_body);
        let attr_h = font.line_height(config.font.size_attribution);

        let line1_budget = (right_limit_line1 - text_x).max(40.0);
        let title_lines = toast.text1().map_or_else(Vec::new, |text1| {
            font.wrap_text(text1, config.font.size_title, line1_budget, text_max_w)
        });

        let attribution = toast.attribution.as_deref().and_then(|attr_str| {
            let trimmed = attr_str.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(last_title) = title_lines.last() {
                let last_right = if title_lines.len() == 1 {
                    right_limit_line1
                } else {
                    width_f - pad_x
                };
                let last_w = font.measure_width(last_title, config.font.size_title);
                let inline_x = text_x + last_w + 16.0;
                let inline_budget = (last_right - inline_x).max(0.0);
                let attr_w = font.measure_width(trimmed, config.font.size_attribution);
                if attr_w <= inline_budget {
                    return Some(AttributionLayout::Inline {
                        x: inline_x,
                        text: trimmed.to_owned(),
                    });
                }
            }
            Some(AttributionLayout::OwnLine(font.truncate_to_width(
                trimmed,
                config.font.size_attribution,
                text_max_w,
            )))
        });

        let body1_lines = toast.text2().map_or_else(Vec::new, |text2| {
            font.wrap_text(text2, config.font.size_body, text_max_w, text_max_w)
        });
        let body2_lines = toast.text3().map_or_else(Vec::new, |text3| {
            font.wrap_text(text3, config.font.size_body, text_max_w, text_max_w)
        });

        let mut text_block_h = 0.0_f32;
        let mut total_blocks = 0_usize;
        let mut push_block = |count: usize, lh: f32| {
            if count == 0 {
                return;
            }
            if total_blocks > 0 {
                text_block_h += line_gap;
            }
            text_block_h += lh * count as f32;
            total_blocks += 1;
        };
        push_block(title_lines.len(), title_h);
        if matches!(attribution, Some(AttributionLayout::OwnLine(_))) {
            push_block(1, attr_h);
        }
        push_block(body1_lines.len(), body_h);
        push_block(body2_lines.len(), body_h);
        if total_blocks == 0 {
            text_block_h = title_h;
        }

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

        let text_y = header_top + (header_h - text_block_h) * 0.5;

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
            let btn_gap = if btn_count == 2 { 16.0_f32 } else { 8.0_f32 };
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
            title_lines,
            attribution,
            body1_lines,
            body2_lines,
            show_controls,
            controls_alpha,
            app_name_right_x,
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
    draw_header_text_and_controls(&mut pixmap, toast, assets, &layout, ui, config, font);

    // 6. Interactive inputs & selection dropdowns.
    draw_inputs(&mut pixmap, toast, &layout, ui, config, font);

    // 7. Interactive corner-bracket action buttons.
    draw_action_buttons(&mut pixmap, toast, &layout, assets.accent, ui, config, font);

    // 8. Solid dominant-color accent border.
    let border_band = if layout.hero_rect.is_some() && !toast.is_interactive() {
        draw_solid_horizontal_line(
            &mut pixmap,
            0.0,
            width_f,
            assets.accent.with_alpha_f32(0.55),
            1.0,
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

/// Pack a premultiplied `tiny_skia::Pixmap` into Win32 `UpdateLayeredWindow` `0xAARRGGBB`
/// (premultiplied BGRA in little-endian memory order).
pub fn copy_pixmap_to_premul_bgra(pixmap: &Pixmap, dst: &mut [u32]) {
    for (src, out) in pixmap.pixels().iter().zip(dst.iter_mut()) {
        let a = u32::from(src.alpha());
        let r = u32::from(src.red());
        let g = u32::from(src.green());
        let b = u32::from(src.blue());
        *out = (a << 24) | (r << 16) | (g << 8) | b;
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

    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(accent.to_skia());

    // Top horizontal edge.
    draw_solid_horizontal_line(pixmap, band.y, band.w, accent, bw);

    // Bottom horizontal edge.
    let bottom_y = (band.y + band.h - bw).max(band.y);
    draw_solid_horizontal_line(pixmap, bottom_y, band.w, accent, bw);

    // Left and right vertical edges (inset by `bw` so corners do not double-blend).
    let side_y = band.y + bw;
    let side_h = (band.h - bw * 2.0).max(0.0);
    if side_h > 0.0 {
        if let Some(left_rect) = Rect::from_xywh(band.x, side_y, bw, side_h) {
            pixmap.fill_rect(left_rect, &paint, Transform::identity(), None);
        }
        let right_x = (band.x + band.w - bw).max(band.x);
        if let Some(right_rect) = Rect::from_xywh(right_x, side_y, bw, side_h) {
            pixmap.fill_rect(right_rect, &paint, Transform::identity(), None);
        }
    }
}

fn draw_solid_horizontal_line(
    pixmap: &mut Pixmap,
    y: f32,
    width: f32,
    accent: RgbaColor,
    thickness: f32,
) {
    let Some(rect) = Rect::from_xywh(0.0, y, width, thickness) else {
        return;
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(accent.to_skia());
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

fn draw_header_text_and_controls(
    pixmap: &mut Pixmap,
    toast: &ToastNotification,
    assets: &PreparedAssets,
    layout: &ToastLayout,
    ui: &ToastUiState,
    config: &Config,
    font: &mut FontEngine,
) {
    // Draw animated top-right menu (`≡`) and close (`×`) icons when visible.
    if layout.show_controls {
        let alpha = layout.controls_alpha;
        if let Some(close_r) = layout.close_rect {
            let close_glyph = font.resolve_icon(&config.font.glyph_close, "x").to_owned();
            let base_col = if ui.hovered_target == Some(HitTarget::CloseButton) {
                config.colors.control_icon_hover
            } else {
                config.colors.control_icon
            };
            let col = base_col.with_alpha_f32(alpha);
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
        }

        if let Some(menu_r) = layout.menu_rect {
            let menu_glyph = font.resolve_icon(&config.font.glyph_menu, "=").to_owned();
            let base_col = if ui.hovered_target == Some(HitTarget::MenuButton) || ui.menu_open {
                config.colors.control_icon_hover
            } else {
                config.colors.control_icon
            };
            let col = base_col.with_alpha_f32(alpha);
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
        }
    }

    // Always render `app_name` (and its small app/website icon) in the top-right header,
    // gliding smoothly left on hover.
    if !toast.app_name.is_empty() {
        let app_label = font.truncate_to_width(&toast.app_name, config.font.size_app_name, 110.0);
        let app_w = font.measure_width(&app_label, config.font.size_app_name);
        let app_h = font.line_height(config.font.size_app_name);
        let app_x = layout.app_name_right_x - app_w;
        let app_y = layout.header_rect.y + config.layout.padding_y as f32;
        if let Some(ref badge_img) = assets.app_badge {
            let bw = badge_img.width() as f32;
            let bh = badge_img.height() as f32;
            let badge_x = app_x - bw - 5.0;
            let badge_y = app_y + (app_h - bh) * 0.5;
            draw_rgba_image(pixmap, badge_img, badge_x, badge_y, false);
        }
        font.draw_text(
            pixmap,
            &app_label,
            app_x,
            app_y,
            config.font.size_app_name,
            config.colors.app_name,
        );
    }

    let title_h = font.line_height(config.font.size_title);
    let body_h = font.line_height(config.font.size_body);
    let attr_h = font.line_height(config.font.size_attribution);
    let line_gap = config.layout.line_gap as f32;

    // Text1 (wrapped) + inline or own-line #attribution
    let mut line_y = layout.text_y;
    let mut has_prev_block = !layout.title_lines.is_empty();
    if has_prev_block {
        let last_title_idx = layout.title_lines.len().saturating_sub(1);
        for (idx, line) in layout.title_lines.iter().enumerate() {
            font.draw_text(
                pixmap,
                line,
                layout.text_x,
                line_y,
                config.font.size_title,
                config.colors.text1,
            );
            if idx == last_title_idx {
                if let Some(AttributionLayout::Inline { x, ref text }) = layout.attribution {
                    let attr_y = line_y + (title_h - attr_h) * 0.5;
                    font.draw_text(
                        pixmap,
                        text,
                        x,
                        attr_y,
                        config.font.size_attribution,
                        config.colors.attribution,
                    );
                }
            }
            line_y += title_h;
        }
    }

    if let Some(AttributionLayout::OwnLine(ref attr_text)) = layout.attribution {
        if has_prev_block {
            line_y += line_gap;
        }
        font.draw_text(
            pixmap,
            attr_text,
            layout.text_x,
            line_y,
            config.font.size_attribution,
            config.colors.attribution,
        );
        line_y += attr_h;
        has_prev_block = true;
    }

    // Text2 (wrapped)
    if !layout.body1_lines.is_empty() {
        if has_prev_block {
            line_y += line_gap;
        }
        for line in &layout.body1_lines {
            font.draw_text(
                pixmap,
                line,
                layout.text_x,
                line_y,
                config.font.size_body,
                config.colors.text2,
            );
            line_y += body_h;
        }
        has_prev_block = true;
    }

    // Text3 (wrapped)
    if !layout.body2_lines.is_empty() {
        if has_prev_block {
            line_y += line_gap;
        }
        for line in &layout.body2_lines {
            font.draw_text(
                pixmap,
                line,
                layout.text_x,
                line_y,
                config.font.size_body,
                config.colors.text3,
            );
            line_y += body_h;
        }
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
    let icon_size = ctrl_size.min(config.font.size_icon);
    let ctrl_h = font.line_height(ctrl_size);
    let icon_h = font.line_height(icon_size);
    let pad_l = 8.0_f32;
    let text_offset = pad_l + icon_size + 4.0;
    let text_pad_total = text_offset + pad_l;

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
                let icon_x = region.rect.x + pad_l;
                let icon_y = region.rect.y + (region.rect.h - icon_h) * 0.5;
                font.draw_text(
                    pixmap,
                    &chevron,
                    icon_x,
                    icon_y,
                    icon_size,
                    config.colors.input_text,
                );

                let text_x = region.rect.x + text_offset;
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
                let clipped = font.truncate_to_width(
                    display,
                    ctrl_size,
                    (region.rect.w - text_pad_total).max(20.0),
                );
                let drawn_w = font.draw_text(pixmap, &clipped, text_x, text_y, ctrl_size, col);

                if focused {
                    let caret_x = if value.is_empty() {
                        text_x
                    } else {
                        text_x + drawn_w + 1.0
                    };
                    let caret_pad = (region.rect.h * 0.2).clamp(2.0, 7.0);
                    let caret_h = (region.rect.h - caret_pad * 2.0).max(4.0);
                    if let Some(caret) =
                        Rect::from_xywh(caret_x, region.rect.y + caret_pad, 1.0, caret_h)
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
                    region.rect.x + pad_l,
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
                let clipped = font.truncate_to_width(
                    label,
                    ctrl_size,
                    (region.rect.w - text_pad_total).max(20.0),
                );
                font.draw_text(
                    pixmap,
                    &clipped,
                    region.rect.x + text_offset,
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
                    (region.rect.w - text_pad_total).max(20.0),
                );
                let text_col = if hovered {
                    config.colors.input_text
                } else {
                    config.colors.input_placeholder
                };
                font.draw_text(
                    pixmap,
                    &clipped,
                    region.rect.x + text_offset,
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

fn load_toast_image(
    img: &ToastImage,
    target_w: u32,
    target_h: u32,
    max_bytes: usize,
    max_dim: u32,
) -> Option<RgbaImage> {
    if let Some(ref bytes) = img.bytes {
        if let Some(loaded) =
            load_cover_image_from_bytes(bytes, target_w, target_h, max_bytes, max_dim)
        {
            return Some(loaded);
        }
    }
    if img.path.is_file() {
        let loaded = load_cover_image(&img.path, target_w, target_h, max_bytes, max_dim);
        if loaded.is_none() {
            tracing::warn!(path = %img.path.display(), "failed to decode toast image");
        }
        return loaded;
    }
    None
}

fn load_cover_image_from_bytes(
    bytes: &[u8],
    target_w: u32,
    target_h: u32,
    max_bytes: usize,
    max_dim: u32,
) -> Option<RgbaImage> {
    check_image_bytes_limits(bytes, max_bytes, max_dim).ok()?;
    let dyn_img = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    Some(resize_cover(&dyn_img.to_rgba8(), target_w, target_h))
}

fn load_cover_image(
    path: &Path,
    target_w: u32,
    target_h: u32,
    max_bytes: usize,
    max_dim: u32,
) -> Option<RgbaImage> {
    check_image_file_limits(path, max_bytes, max_dim).ok()?;
    let dyn_img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    Some(resize_cover(&dyn_img.to_rgba8(), target_w, target_h))
}

/// Fallback: extract the native Windows application icon for an AUMID via
/// `SHCreateItemFromParsingName("shell:AppsFolder\\<aumid>")` + `IShellItemImageFactory`.
#[cfg(windows)]
fn load_aumid_icon(aumid: &str, size: u32) -> Option<RgbaImage> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };

    let target = size.clamp(16, 256) as i32;
    let mut candidates: Vec<String> = Vec::with_capacity(3);
    if Path::new(aumid).is_file() {
        candidates.push(aumid.to_owned());
    }
    candidates.push(format!(r"shell:AppsFolder\{aumid}"));
    // Firefox registers `FirefoxToast-<hash>` in WPN, while `shell:AppsFolder` uses `<hash>`.
    if let Some(stripped) = aumid
        .strip_prefix("FirefoxToast-")
        .or_else(|| aumid.strip_prefix("firefoxtoast-"))
    {
        if !stripped.is_empty() {
            candidates.push(format!(r"shell:AppsFolder\{stripped}"));
        }
    }

    // SAFETY: Standard Shell COM query + GDI bitmap readback with deterministic cleanup.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hbitmap = candidates.iter().find_map(|candidate| {
            let parsing_name = HSTRING::from(candidate.as_str());
            let factory: IShellItemImageFactory =
                SHCreateItemFromParsingName(&parsing_name, None).ok()?;
            factory
                .GetImage(
                    SIZE {
                        cx: target,
                        cy: target,
                    },
                    SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
                )
                .or_else(|_| {
                    factory.GetImage(
                        SIZE {
                            cx: target,
                            cy: target,
                        },
                        SIIGBF_BIGGERSIZEOK,
                    )
                })
                .ok()
        })?;

        let mut bmp = BITMAP::default();
        let got_obj = GetObjectW(
            hbitmap,
            std::mem::size_of::<BITMAP>() as i32,
            Some(std::ptr::addr_of_mut!(bmp).cast()),
        );
        if got_obj == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
            let _ = DeleteObject(hbitmap);
            return None;
        }

        let w = bmp.bmWidth as u32;
        let h = bmp.bmHeight as u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bmp.bmWidth,
                biHeight: -bmp.bmHeight, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };

        let hdc = GetDC(windows::Win32::Foundation::HWND::default());
        let scanlines = GetDIBits(
            hdc,
            hbitmap,
            0,
            h,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if !hdc.is_invalid() {
            let _ = ReleaseDC(windows::Win32::Foundation::HWND::default(), hdc);
        }
        let _ = DeleteObject(hbitmap);

        if scanlines == 0 {
            return None;
        }

        // Convert BGRA -> RGBA in place.
        let mut any_alpha = false;
        for chunk in bgra.chunks_exact_mut(4) {
            chunk.swap(0, 2);
            if chunk[3] != 0 {
                any_alpha = true;
            }
        }
        if !any_alpha {
            // Some legacy 32-bit HBITMAP icons leave alpha channel 0; treat non-black pixels as opaque.
            for chunk in bgra.chunks_exact_mut(4) {
                if chunk[0] != 0 || chunk[1] != 0 || chunk[2] != 0 {
                    chunk[3] = 255;
                }
            }
        }

        let rgba = RgbaImage::from_raw(w, h, bgra)?;
        Some(resize_cover(&rgba, size, size))
    }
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
        assert!(pixmap.height() > 140);

        // Verify left-border pixel carries the extracted red accent.
        let left_px = pixmap.pixel(0, 20).unwrap();
        assert!(left_px.red() > left_px.blue() + 20 && left_px.red() > 40);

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

    #[test]
    fn draws_solid_border_without_fade_and_wraps_long_title_and_body() {
        let config = Config::default();
        let mut font = FontEngine::load(&config.font).unwrap();
        let short_toast = ToastNotification {
            texts: vec!["Short title".to_owned(), "Short body".to_owned()],
            ..ToastNotification::default()
        };
        let long_toast = ToastNotification {
            texts: vec![
                "This notification title is much longer than the expected toast width so it wraps"
                    .to_owned(),
                "This notification body is also deliberately long so that it wraps across multiple lines instead of truncating with an ellipsis."
                    .to_owned(),
            ],
            ..ToastNotification::default()
        };

        let assets = PreparedAssets::from_in_memory(None, None, None, &config);
        let short_ui = ToastUiState::from_toast(&short_toast);
        let long_ui = ToastUiState::from_toast(&long_toast);

        let (_, short_layout) =
            render_toast(&short_toast, &assets, &short_ui, &config, &mut font).unwrap();
        let (long_pm, long_layout) =
            render_toast(&long_toast, &assets, &long_ui, &config, &mut font).unwrap();

        assert!(long_layout.title_lines.len() >= 2);
        assert!(long_layout.body1_lines.len() >= 2);
        assert!(long_layout.height > short_layout.height + 20);

        // Border must be a uniform solid hairline across top, bottom, left, and right (no fade).
        let w = long_pm.width();
        let h = long_pm.height();
        let expected_edge = long_pm.pixel(w / 2, 0).unwrap();
        assert!(
            expected_edge.red() > 0
                && expected_edge.red() == expected_edge.green()
                && expected_edge.green() == expected_edge.blue(),
            "expected visible white hairline border pixel"
        );
        for (px_x, px_y) in [
            (w / 2, 0),
            (w - 2, 0),
            (w - 1, h / 2),
            (w - 2, h - 1),
            (w / 2, h - 1),
        ] {
            let px = long_pm.pixel(px_x, px_y).unwrap();
            assert_eq!(
                (px.red(), px.green(), px.blue()),
                (
                    expected_edge.red(),
                    expected_edge.green(),
                    expected_edge.blue()
                ),
                "expected uniform hairline border pixel at ({px_x}, {px_y})"
            );
        }
    }
}
