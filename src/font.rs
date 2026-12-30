//! Low-overhead font discovery, glyph rasterization, and text rendering via `fontdue`.
//!
//! Discovers installed `JetBrains` Nerd Font (or user-configured TTF/OTF) on Windows
//! so UI icons render crisply from Nerd Font glyphs with zero hand-authored SVGs.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use fontdue::{Font, FontSettings, Metrics};
use thiserror::Error;
use tiny_skia::Pixmap;

use crate::config::{FontConfig, RgbaColor};

/// Maximum number of cached rasterized glyphs to keep memory overhead bounded.
const MAX_GLYPH_CACHE_ENTRIES: usize = 512;

/// Errors returned while locating or loading fonts.
#[derive(Debug, Error)]
pub enum FontError {
    /// No usable font file was found on the system.
    #[error("could not locate any readable TTF/OTF font file")]
    NotFound,
    /// Failed to read font file bytes.
    #[error("failed to read font file: {0}")]
    Io(#[from] std::io::Error),
    /// `fontdue` failed to parse the font file.
    #[error("failed to parse font bytes: {0}")]
    Parse(String),
}

#[derive(Debug, Clone)]
struct CachedGlyph {
    metrics: Metrics,
    bitmap: Vec<u8>,
}

/// Font rasterizer with a small bounded glyph cache.
pub struct FontEngine {
    font: Font,
    source_path: Option<PathBuf>,
    cache: HashMap<(char, u16), CachedGlyph>,
}

impl std::fmt::Debug for FontEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontEngine")
            .field("source_path", &self.source_path)
            .field("cached_glyphs", &self.cache.len())
            .finish_non_exhaustive()
    }
}

impl FontEngine {
    /// Load a font based on [`FontConfig`], searching configured path first,
    /// then Windows user/system font directories for `JetBrainsMono` Nerd Font,
    /// and finally system monospace fallbacks.
    ///
    /// # Errors
    /// Returns [`FontError`] if no font file can be read or parsed.
    pub fn load(config: &FontConfig) -> Result<Self, FontError> {
        let path = discover_font_path(config).ok_or(FontError::NotFound)?;
        Self::from_file(&path)
    }

    /// Load a font directly from a file path.
    ///
    /// # Errors
    /// Returns [`FontError`] on I/O or font parse failure.
    pub fn from_file(path: &Path) -> Result<Self, FontError> {
        let bytes = fs::read(path)?;
        let font = Font::from_bytes(bytes, FontSettings::default())
            .map_err(|msg| FontError::Parse(msg.to_owned()))?;
        Ok(Self {
            font,
            source_path: Some(path.to_path_buf()),
            cache: HashMap::with_capacity(128),
        })
    }

    /// Path of the loaded font file, if loaded from disk.
    #[must_use]
    pub fn source_path(&self) -> Option<&Path> {
        self.source_path.as_deref()
    }

    /// Returns `true` if this font contains a glyph for `ch`.
    #[must_use]
    pub fn has_glyph(&self, ch: char) -> bool {
        self.font.lookup_glyph_index(ch) != 0
    }

    /// Pick `preferred` (e.g. a Nerd Font glyph) if all characters exist in the
    /// loaded font, otherwise return `fallback`.
    #[must_use]
    pub fn resolve_icon<'a>(&self, preferred: &'a str, fallback: &'a str) -> &'a str {
        if !preferred.is_empty() && preferred.chars().all(|ch| self.has_glyph(ch)) {
            preferred
        } else {
            fallback
        }
    }

    /// Measure the horizontal advance width of `text` at `px_size`.
    #[must_use]
    pub fn measure_width(&self, text: &str, px_size: f32) -> f32 {
        let mut width = 0.0_f32;
        for ch in text.chars() {
            width += self.font.metrics(ch, px_size).advance_width;
        }
        width
    }

    /// Approximate line height in pixels for a given font size.
    #[must_use]
    pub fn line_height(&self, px_size: f32) -> f32 {
        self.font
            .horizontal_line_metrics(px_size)
            .map_or(px_size * 1.12, |m| {
                m.new_line_size.min(px_size * 1.14).max(px_size * 1.05)
            })
    }

    /// Baseline ascent in pixels for a given font size.
    #[must_use]
    pub fn ascent(&self, px_size: f32) -> f32 {
        self.font
            .horizontal_line_metrics(px_size)
            .map_or(px_size * 0.82, |m| m.ascent)
    }

    /// Truncate `text` with `...` so its rendered width fits inside `max_width`.
    #[must_use]
    pub fn truncate_to_width(&self, text: &str, px_size: f32, max_width: f32) -> String {
        if max_width <= 0.0 {
            return String::new();
        }
        if self.measure_width(text, px_size) <= max_width {
            return text.to_owned();
        }
        let ellipsis = "...";
        let ellipsis_w = self.measure_width(ellipsis, px_size);
        if ellipsis_w >= max_width {
            return String::new();
        }

        let budget = max_width - ellipsis_w;
        let mut acc = 0.0_f32;
        let mut out = String::new();
        for ch in text.chars() {
            let adv = self.font.metrics(ch, px_size).advance_width;
            if acc + adv > budget {
                break;
            }
            acc += adv;
            out.push(ch);
        }
        out.push_str(ellipsis);
        out
    }

    /// Wrap `text` into multiple lines so each line fits within the given width budgets.
    ///
    /// `first_line_width` applies to line 0 (for example, when top-right header controls
    /// reduce the available width on the first line), while `continuation_width` applies
    /// to all subsequent lines. Prefers breaking at whitespace boundaries and falls back
    /// to character-level breaks for single words wider than the available line width.
    #[must_use]
    pub fn wrap_text(
        &self,
        text: &str,
        px_size: f32,
        first_line_width: f32,
        continuation_width: f32,
    ) -> Vec<String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let first_w = first_line_width.max(1.0);
        let cont_w = continuation_width.max(1.0);

        if self.measure_width(trimmed, px_size) <= first_w {
            return vec![trimmed.to_owned()];
        }

        let space_w = self.font.metrics(' ', px_size).advance_width;
        let mut lines: Vec<String> = Vec::new();
        let mut current = String::new();
        let mut current_w = 0.0_f32;

        let budget_for = |line_idx: usize| if line_idx == 0 { first_w } else { cont_w };

        for word in trimmed.split_whitespace() {
            let word_w = self.measure_width(word, px_size);
            let budget = budget_for(lines.len());

            if !current.is_empty() && current_w + space_w + word_w <= budget {
                current.push(' ');
                current.push_str(word);
                current_w += space_w + word_w;
                continue;
            }

            if current.is_empty() && word_w <= budget {
                current.push_str(word);
                current_w = word_w;
                continue;
            }

            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current_w = 0.0;
                let next_budget = budget_for(lines.len());
                if word_w <= next_budget {
                    current.push_str(word);
                    current_w = word_w;
                    continue;
                }
            }

            // Single word exceeds the line budget: break cleanly on character boundaries.
            for ch in word.chars() {
                let ch_w = self.font.metrics(ch, px_size).advance_width;
                let char_budget = budget_for(lines.len());
                if !current.is_empty() && current_w + ch_w > char_budget {
                    lines.push(std::mem::take(&mut current));
                    current_w = 0.0;
                }
                current.push(ch);
                current_w += ch_w;
            }
        }

        if !current.is_empty() {
            lines.push(current);
        }

        lines
    }

    /// Draw a single line of text into `pixmap` starting at `(origin_x, top_y)`.
    ///
    /// Returns the total horizontal advance width drawn.
    pub fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        origin_x: f32,
        top_y: f32,
        px_size: f32,
        color: RgbaColor,
    ) -> f32 {
        if text.is_empty() || color.a == 0 {
            return 0.0;
        }
        let ascent = self.ascent(px_size);
        let baseline_y = top_y + ascent;
        let mut pen_x = origin_x;

        for ch in text.chars() {
            let glyph = self.rasterize_cached(ch, px_size);
            let gx = (pen_x + glyph.metrics.xmin as f32).round() as i32;
            let gy = (baseline_y - glyph.metrics.height as f32 - glyph.metrics.ymin as f32).round()
                as i32;

            blend_glyph(
                pixmap,
                &glyph.bitmap,
                glyph.metrics.width,
                glyph.metrics.height,
                gx,
                gy,
                color,
            );
            pen_x += glyph.metrics.advance_width;
        }

        pen_x - origin_x
    }

    fn rasterize_cached(&mut self, ch: char, px_size: f32) -> CachedGlyph {
        let size_key = (px_size * 4.0).round().clamp(1.0, f32::from(u16::MAX)) as u16;
        let key = (ch, size_key);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if self.cache.len() >= MAX_GLYPH_CACHE_ENTRIES {
            self.cache.clear();
        }
        let (metrics, bitmap) = self.font.rasterize(ch, px_size);
        let entry = CachedGlyph { metrics, bitmap };
        self.cache.insert(key, entry.clone());
        entry
    }
}

/// Alpha-blend a coverage bitmap onto a premultiplied `tiny_skia::Pixmap`.
fn blend_glyph(
    pixmap: &mut Pixmap,
    bitmap: &[u8],
    glyph_w: usize,
    glyph_h: usize,
    dst_x: i32,
    dst_y: i32,
    color: RgbaColor,
) {
    if glyph_w == 0 || glyph_h == 0 {
        return;
    }
    let pm_w = pixmap.width() as i32;
    let pm_h = pixmap.height() as i32;
    let pixels = pixmap.pixels_mut();

    let src_r = f32::from(color.r);
    let src_g = f32::from(color.g);
    let src_b = f32::from(color.b);
    let color_a = f32::from(color.a) / 255.0;

    for row in 0..glyph_h {
        let py = dst_y + row as i32;
        if py < 0 || py >= pm_h {
            continue;
        }
        let row_offset = row * glyph_w;
        let pm_row_offset = (py as usize) * (pm_w as usize);

        for col in 0..glyph_w {
            let px = dst_x + col as i32;
            if px < 0 || px >= pm_w {
                continue;
            }
            let cov = bitmap[row_offset + col];
            if cov == 0 {
                continue;
            }
            let alpha = (f32::from(cov) / 255.0) * color_a;
            let inv_alpha = 1.0 - alpha;

            let dst = pixels[pm_row_offset + px as usize];
            let out_a = (alpha + (f32::from(dst.alpha()) / 255.0) * inv_alpha).clamp(0.0, 1.0);
            let out_r = (src_r * alpha + f32::from(dst.red()) * inv_alpha).clamp(0.0, 255.0);
            let out_g = (src_g * alpha + f32::from(dst.green()) * inv_alpha).clamp(0.0, 255.0);
            let out_b = (src_b * alpha + f32::from(dst.blue()) * inv_alpha).clamp(0.0, 255.0);

            if let Some(premul) = tiny_skia::PremultipliedColorU8::from_rgba(
                out_r.round() as u8,
                out_g.round() as u8,
                out_b.round() as u8,
                (out_a * 255.0).round() as u8,
            ) {
                pixels[pm_row_offset + px as usize] = premul;
            }
        }
    }
}

/// Locate the best available font file on disk according to [`FontConfig`].
#[must_use]
pub fn discover_font_path(config: &FontConfig) -> Option<PathBuf> {
    if let Some(ref explicit) = config.path {
        if explicit.is_file() {
            return Some(explicit.clone());
        }
    }

    let mut search_dirs = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        search_dirs.push(
            PathBuf::from(local_app_data)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts"),
        );
    }
    search_dirs.push(PathBuf::from(r"C:\Windows\Fonts"));

    // 1. Try configured family prefix (preferring Regular weight).
    let family_norm = normalize_name(&config.family);
    if !family_norm.is_empty() {
        if let Some(found) = find_matching_font(&search_dirs, &family_norm) {
            return Some(found);
        }
    }

    // 2. Try JetBrains Nerd Font variants, then clean monospace Windows fallbacks.
    let preferred_families = [
        "jetbrainsmononerdfont-regular",
        "jetbrainsmononlnerdfont-regular",
        "jetbrainsmononerdfontmono-regular",
        "jetbrainsmono-regular",
        "caskaydiacovenerdfont-regular",
        "cascadiamono",
        "consola",
        "segoeui",
    ];

    for pattern in preferred_families {
        if let Some(found) = find_matching_font(&search_dirs, pattern) {
            return Some(found);
        }
    }

    None
}

fn find_matching_font(dirs: &[PathBuf], needle: &str) -> Option<PathBuf> {
    let mut fallback_match: Option<PathBuf> = None;

    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !ext.eq_ignore_ascii_case("ttf") && !ext.eq_ignore_ascii_case("otf") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let norm = normalize_name(stem);
            if norm.contains(needle) {
                if norm.contains("regular") && !norm.contains("italic") {
                    return Some(path);
                }
                if (!norm.contains("italic") && !norm.contains("bold")) || fallback_match.is_none()
                {
                    fallback_match = Some(path);
                }
            }
        }
    }

    fallback_match
}

fn normalize_name(input: &str) -> String {
    input
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_system_font_and_measures_text() {
        let cfg = FontConfig::default();
        let engine = FontEngine::load(&cfg).expect("expected a Windows system or Nerd Font");
        assert!(engine.measure_width("Text1", 15.0) > 10.0);
        assert!(engine.line_height(15.0) >= 15.0);
    }

    #[test]
    fn truncates_long_strings_within_width() {
        let cfg = FontConfig::default();
        let engine = FontEngine::load(&cfg).unwrap();
        let truncated = engine.truncate_to_width("Very long notification body text", 14.0, 90.0);
        assert!(truncated.ends_with("..."));
        assert!(engine.measure_width(&truncated, 14.0) <= 92.0);
    }

    #[test]
    fn wraps_long_strings_and_unbreakable_words_within_width() {
        let cfg = FontConfig::default();
        let engine = FontEngine::load(&cfg).unwrap();

        let lines = engine.wrap_text(
            "This is a long notification body that should wrap neatly across multiple lines",
            14.0,
            120.0,
            180.0,
        );
        assert!(lines.len() >= 3);
        assert!(engine.measure_width(&lines[0], 14.0) <= 120.5);
        for line in &lines[1..] {
            assert!(engine.measure_width(line, 14.0) <= 180.5);
        }

        let url_lines = engine.wrap_text(
            "https://example.com/very/long/path/without/any/spaces/at/all",
            14.0,
            110.0,
            110.0,
        );
        assert!(url_lines.len() >= 3);
        for line in &url_lines {
            assert!(engine.measure_width(line, 14.0) <= 110.5);
        }
    }
}
