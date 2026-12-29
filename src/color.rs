//! Dominant color extraction from notification icons.
//!
//! Computes a vibrant, luminous accent color from an icon image to drive the
//! toast border gradient and ambient glow. Falls back cleanly to the configured
//! `no_icon_accent` (default `#FFFFFF` white) when no icon is present.

use std::path::Path;

use image::RgbaImage;

use crate::config::RgbaColor;
use crate::security::check_image_file_limits;

/// Quantization bits per channel (`2^4 = 16` bins per channel -> `4096` total bins).
const BINS_PER_CHANNEL: usize = 16;
const TOTAL_BINS: usize = BINS_PER_CHANNEL * BINS_PER_CHANNEL * BINS_PER_CHANNEL;

#[derive(Debug, Clone, Copy, Default)]
struct BinAccum {
    weight: f64,
    sum_r: f64,
    sum_g: f64,
    sum_b: f64,
}

/// Extract the dominant accent color from an [`RgbaImage`].
///
/// Prefers chromatic pixels over dark shadows or grays so icons with dark
/// backgrounds and colored highlights (e.g., red accents on black) produce a
/// crisp, recognizable accent hue. Falls back to `fallback` when the image has
/// no visible pixels or is purely dark/neutral.
#[must_use]
pub fn extract_dominant_color(img: &RgbaImage, fallback: RgbaColor) -> RgbaColor {
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return fallback;
    }

    // Stride sampling keeps CPU & memory minimal even on large icons.
    let total_pixels = (width as usize).saturating_mul(height as usize);
    let step = (total_pixels / 4096).max(1);

    let mut vibrant_bins = vec![BinAccum::default(); TOTAL_BINS];
    let mut neutral_bins = vec![BinAccum::default(); TOTAL_BINS];
    let mut has_vibrant = false;
    let mut has_neutral = false;

    for (idx, px) in img.pixels().enumerate() {
        if idx % step != 0 {
            continue;
        }
        let [red, green, blue, alpha] = px.0;
        if alpha < 64 {
            continue;
        }

        let (_, sat, val) = rgb_to_hsv(red, green, blue);
        if val < 0.12 {
            continue;
        }

        let alpha_weight = f64::from(alpha) / 255.0;
        let bin_idx = quantize_bin(red, green, blue);

        if sat >= 0.22 && val >= 0.18 {
            // Favor saturated and well-lit hues so accent glows look rich against black.
            let weight =
                alpha_weight * (0.35 + f64::from(sat) * f64::from(sat) * 2.5) * f64::from(val);
            let slot = &mut vibrant_bins[bin_idx];
            slot.weight += weight;
            slot.sum_r += f64::from(red) * weight;
            slot.sum_g += f64::from(green) * weight;
            slot.sum_b += f64::from(blue) * weight;
            has_vibrant = true;
        } else if val >= 0.35 {
            let weight = alpha_weight * f64::from(val);
            let slot = &mut neutral_bins[bin_idx];
            slot.weight += weight;
            slot.sum_r += f64::from(red) * weight;
            slot.sum_g += f64::from(green) * weight;
            slot.sum_b += f64::from(blue) * weight;
            has_neutral = true;
        }
    }

    let winner = if has_vibrant {
        best_bin(&vibrant_bins)
    } else if has_neutral {
        best_bin(&neutral_bins)
    } else {
        None
    };

    let Some(acc) = winner else {
        return fallback;
    };

    if acc.weight <= f64::EPSILON {
        return fallback;
    }

    let avg_r = (acc.sum_r / acc.weight).round().clamp(0.0, 255.0) as u8;
    let avg_g = (acc.sum_g / acc.weight).round().clamp(0.0, 255.0) as u8;
    let avg_b = (acc.sum_b / acc.weight).round().clamp(0.0, 255.0) as u8;

    ensure_visible_accent(RgbaColor::rgb(avg_r, avg_g, avg_b))
}

/// Safely load an image file within configured byte & dimension limits and
/// extract its dominant color, returning `fallback` if loading fails.
#[must_use]
pub fn extract_dominant_color_from_path(
    path: Option<&Path>,
    fallback: RgbaColor,
    max_bytes: usize,
    max_dimension: u32,
) -> RgbaColor {
    let Some(file_path) = path else {
        return fallback;
    };
    if check_image_file_limits(file_path, max_bytes, max_dimension).is_err() {
        return fallback;
    }
    let Ok(dyn_img) = image::open(file_path) else {
        return fallback;
    };
    extract_dominant_color(&dyn_img.to_rgba8(), fallback)
}

/// Ensure the chosen accent color is bright enough to read clearly as a border
/// glow against a dark toast background while preserving its original hue.
#[must_use]
pub fn ensure_visible_accent(color: RgbaColor) -> RgbaColor {
    let (hue, sat, val) = rgb_to_hsv(color.r, color.g, color.b);
    let lifted_v = val.max(0.76);
    let lifted_s = if sat > 0.18 {
        (sat * 1.12).min(1.0)
    } else {
        sat
    };
    let (red, green, blue) = hsv_to_rgb(hue, lifted_s, lifted_v);
    RgbaColor::rgb(red, green, blue)
}

fn best_bin(bins: &[BinAccum]) -> Option<BinAccum> {
    bins.iter()
        .copied()
        .filter(|b| b.weight > 0.0)
        .max_by(|a, b| a.weight.total_cmp(&b.weight))
}

const fn quantize_bin(r: u8, g: u8, b: u8) -> usize {
    let rq = (r >> 4) as usize;
    let gq = (g >> 4) as usize;
    let bq = (b >> 4) as usize;
    (rq << 8) | (gq << 4) | bq
}

fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = f32::from(r) / 255.0;
    let gf = f32::from(g) / 255.0;
    let bf = f32::from(b) / 255.0;

    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;

    let hue = if delta <= f32::EPSILON {
        0.0
    } else if (max - rf).abs() <= f32::EPSILON {
        60.0 * (((gf - bf) / delta) % 6.0)
    } else if (max - gf).abs() <= f32::EPSILON {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    let sat = if max <= f32::EPSILON {
        0.0
    } else {
        delta / max
    };
    (hue, sat, max)
}

fn hsv_to_rgb(hue: f32, sat: f32, val: f32) -> (u8, u8, u8) {
    let chroma = val * sat;
    let second = chroma * (1.0 - (((hue / 60.0) % 2.0) - 1.0).abs());
    let match_val = val - chroma;

    let (r1, g1, b1) = match hue {
        h if h < 60.0 => (chroma, second, 0.0),
        h if h < 120.0 => (second, chroma, 0.0),
        h if h < 180.0 => (0.0, chroma, second),
        h if h < 240.0 => (0.0, second, chroma),
        h if h < 300.0 => (second, 0.0, chroma),
        _ => (chroma, 0.0, second),
    };

    (
        ((r1 + match_val) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + match_val) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + match_val) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    #[test]
    fn no_icon_falls_back_to_white() {
        let color = extract_dominant_color_from_path(None, RgbaColor::WHITE, 1024 * 1024, 512);
        assert_eq!(color, RgbaColor::WHITE);
    }

    #[test]
    fn extracts_red_accent_from_dark_image_with_red_highlights() {
        let mut img = RgbaImage::from_pixel(32, 32, Rgba([12, 10, 10, 255]));
        for y in 8..24 {
            for x in 8..24 {
                img.put_pixel(x, y, Rgba([220, 24, 30, 255]));
            }
        }
        let accent = extract_dominant_color(&img, RgbaColor::WHITE);
        assert!(
            accent.r > 200,
            "expected strong red channel, got {accent:?}"
        );
        assert!(accent.g < 60, "expected low green channel, got {accent:?}");
        assert!(accent.b < 60, "expected low blue channel, got {accent:?}");
    }

    #[test]
    fn extracts_blue_from_solid_blue_icon() {
        let img = RgbaImage::from_pixel(16, 16, Rgba([20, 110, 240, 255]));
        let accent = extract_dominant_color(&img, RgbaColor::WHITE);
        assert!(accent.b > 200);
        assert!(accent.b > accent.r);
    }

    #[test]
    fn transparent_image_returns_fallback() {
        let img = RgbaImage::from_pixel(16, 16, Rgba([255, 0, 0, 0]));
        let accent = extract_dominant_color(&img, RgbaColor::WHITE);
        assert_eq!(accent, RgbaColor::WHITE);
    }
}
