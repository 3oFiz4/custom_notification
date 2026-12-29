//! TOML configuration loading, validation, and color definitions.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Errors returned while loading, parsing, or saving configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to read or write a config file.
    #[error("config I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Failed to parse TOML syntax or types.
    #[error("config TOML parse error: {0}")]
    Parse(#[from] toml::de::Error),
    /// Failed to serialize config back to TOML.
    #[error("config TOML serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
    /// Invalid hex color string.
    #[error("invalid hex color '{0}': expected #RRGGBB or #RRGGBBAA")]
    InvalidColor(String),
}

/// RGBA color represented in 8-bit sRGB channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbaColor {
    /// Red channel (0..=255).
    pub r: u8,
    /// Green channel (0..=255).
    pub g: u8,
    /// Blue channel (0..=255).
    pub b: u8,
    /// Alpha channel (0..=255).
    pub a: u8,
}

impl RgbaColor {
    /// Pure black (`#000000`).
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    /// Pure white (`#FFFFFF`).
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    /// Construct an opaque RGB color.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Construct an RGBA color.
    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Return a copy of this color with a scaled alpha channel.
    #[must_use]
    pub fn with_alpha_f32(self, alpha: f32) -> Self {
        let clamped = alpha.clamp(0.0, 1.0);
        Self {
            a: (f32::from(self.a) * clamped).round() as u8,
            ..self
        }
    }

    /// Parse `#RRGGBB` or `#RRGGBBAA` hex string.
    ///
    /// # Errors
    /// Returns [`ConfigError::InvalidColor`] when the input is malformed.
    pub fn parse_hex(input: &str) -> Result<Self, ConfigError> {
        let trimmed = input.trim();
        let hex = trimmed
            .strip_prefix('#')
            .ok_or_else(|| ConfigError::InvalidColor(trimmed.to_owned()))?;
        match hex.len() {
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                let g = u8::from_str_radix(&hex[2..4], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                let b = u8::from_str_radix(&hex[4..6], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                Ok(Self::rgb(r, g, b))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                let g = u8::from_str_radix(&hex[2..4], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                let b = u8::from_str_radix(&hex[4..6], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                let a = u8::from_str_radix(&hex[6..8], 16)
                    .map_err(|_| ConfigError::InvalidColor(trimmed.to_owned()))?;
                Ok(Self::rgba(r, g, b, a))
            }
            _ => Err(ConfigError::InvalidColor(trimmed.to_owned())),
        }
    }

    /// Format as `#RRGGBB` (when opaque) or `#RRGGBBAA`.
    #[must_use]
    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            format!("#{:02X}{:02X}{:02X}{:02X}", self.r, self.g, self.b, self.a)
        }
    }

    /// Convert to a `tiny_skia::Color`.
    #[must_use]
    pub fn to_skia(self) -> tiny_skia::Color {
        tiny_skia::Color::from_rgba8(self.r, self.g, self.b, self.a)
    }
}

impl Serialize for RgbaColor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for RgbaColor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ColorVisitor;

        impl Visitor<'_> for ColorVisitor {
            type Value = RgbaColor;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a hex color string like #RRGGBB or #RRGGBBAA")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                RgbaColor::parse_hex(value).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(ColorVisitor)
    }
}

/// Screen anchor point for floating notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Anchor {
    /// Top-right corner (default, floats cleanly below a top status bar).
    #[default]
    TopRight,
    /// Top-left corner.
    TopLeft,
    /// Centered along the top edge.
    TopCenter,
    /// Bottom-right corner (classic Win10 position).
    BottomRight,
    /// Bottom-left corner.
    BottomLeft,
    /// Centered along the bottom edge.
    BottomCenter,
}

impl Anchor {
    /// Returns `true` if anchored to the top edge of the monitor.
    #[must_use]
    pub const fn is_top(self) -> bool {
        matches!(self, Self::TopLeft | Self::TopCenter | Self::TopRight)
    }

    /// Returns `true` if anchored to the right edge of the monitor.
    #[must_use]
    pub const fn is_right(self) -> bool {
        matches!(self, Self::TopRight | Self::BottomRight)
    }

    /// Returns `true` if horizontally centered on the monitor.
    #[must_use]
    pub const fn is_center(self) -> bool {
        matches!(self, Self::TopCenter | Self::BottomCenter)
    }
}

/// Vertical stacking direction for multiple simultaneous notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum StackDirection {
    /// Automatically stack down for top anchors, and up for bottom anchors.
    #[default]
    Auto,
    /// Always stack downward.
    Down,
    /// Always stack upward.
    Up,
}

/// Target monitor selection policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorTarget {
    /// Primary display monitor.
    #[default]
    Primary,
    /// Monitor currently containing the mouse cursor.
    Cursor,
    /// Explicit zero-based monitor index.
    Index(usize),
}

/// Controls visibility policy for the top-right `app_name` + menu/close buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ControlsVisibility {
    /// Always display `app_name`, menu, and close icons.
    Always,
    /// Display only when hovering over the toast.
    Hover,
    /// Display when the toast has interactive actions/inputs, or when hovered.
    #[default]
    Interactive,
}

/// Entrance animation style for spawning toasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SpawnStyle {
    /// Slide subtly from the anchor edge while fading in.
    #[default]
    SlideAndFade,
    /// Slide downward from above while fading in.
    SlideDown,
    /// Slide inward horizontally while fading in.
    SlideHorizontal,
    /// Pure opacity fade-in.
    Fade,
    /// Instantaneous appearance with no animation.
    None,
}

/// Exit animation style for dismissing toasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum FadeStyle {
    /// Slide subtly outward while fading out.
    #[default]
    SlideAndFade,
    /// Pure opacity fade-out.
    Fade,
    /// Instantaneous removal with no animation.
    None,
}

/// Easing curve function used for spawn, fade, and reflow animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EasingKind {
    /// Smooth cubic ease-out (`1 - (1 - t)^3`).
    #[default]
    CubicOut,
    /// Snappy exponential ease-out.
    ExpoOut,
    /// Gentle quadratic ease-out.
    QuadOut,
    /// Linear interpolation.
    Linear,
}

/// Notification ingestion backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ListenerSource {
    /// Try `WinRT` `UserNotificationListener` if packaged, otherwise watch `wpndatabase.db` + IPC.
    #[default]
    Auto,
    /// Watch `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db` + IPC.
    WpnDb,
    /// Use `WinRT` `UserNotificationListener` + IPC.
    WinRt,
    /// Only listen on the local Named Pipe IPC channel.
    IpcOnly,
}

/// Root configuration structure loaded from `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    /// Screen placement and sizing options.
    pub position: PositionConfig,
    /// Palette, border gradient, and glow options.
    pub colors: ColorsConfig,
    /// Typography and Nerd Font icon glyph options.
    pub font: FontConfig,
    /// Spacing, image heights, and control dimensions.
    pub layout: LayoutConfig,
    /// Spawn, fade, and reflow animation parameters.
    pub animation: AnimationConfig,
    /// Windows integration, timeouts, and security rules.
    pub behavior: BehaviorConfig,
}

/// Screen placement and sizing configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PositionConfig {
    /// Anchor edge/corner on the monitor.
    pub anchor: Anchor,
    /// Horizontal offset from monitor edge in logical pixels.
    pub margin_x: i32,
    /// Vertical offset from monitor edge in logical pixels.
    pub margin_y: i32,
    /// Vertical spacing between stacked toasts in pixels.
    pub stack_gap: i32,
    /// Stacking direction.
    pub stack_direction: StackDirection,
    /// Maximum number of simultaneously visible toasts.
    pub max_visible: usize,
    /// Which monitor to display notifications on.
    pub monitor: MonitorTarget,
    /// Toast window width in pixels.
    pub width: u32,
}

impl Default for PositionConfig {
    fn default() -> Self {
        Self {
            anchor: Anchor::TopRight,
            margin_x: 12,
            margin_y: 36,
            stack_gap: 10,
            stack_direction: StackDirection::Auto,
            max_visible: 4,
            monitor: MonitorTarget::Primary,
            width: 380,
        }
    }
}

/// Color, gradient, and glow appearance configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorsConfig {
    /// Base background color of the toast surface.
    pub background: RgbaColor,
    /// Accent color used when a notification has no icon (default: pure white).
    pub no_icon_accent: RgbaColor,
    /// Optional fixed accent color override; when `None`, extracted from the icon.
    pub override_accent: Option<RgbaColor>,
    /// Primary title text (`Text1`).
    pub text1: RgbaColor,
    /// Secondary body text (`Text2`).
    pub text2: RgbaColor,
    /// Tertiary body text (`Text3`).
    pub text3: RgbaColor,
    /// Attribution label (`#attribution`).
    pub attribution: RgbaColor,
    /// App display name in the top-right header.
    pub app_name: RgbaColor,
    /// Menu and close icon tint.
    pub control_icon: RgbaColor,
    /// Menu and close icon tint when hovered.
    pub control_icon_hover: RgbaColor,
    /// Input and dropdown background fill.
    pub input_bg: RgbaColor,
    /// Input and dropdown border color.
    pub input_border: RgbaColor,
    /// Input border color when focused.
    pub input_border_focus: RgbaColor,
    /// Input text color.
    pub input_text: RgbaColor,
    /// Input placeholder and unselected dropdown text color.
    pub input_placeholder: RgbaColor,
    /// Dropdown option hover highlight.
    pub selection_hover_bg: RgbaColor,
    /// Corner bracket frame color on action buttons.
    pub button_bracket: RgbaColor,
    /// Action button label text color.
    pub button_text: RgbaColor,
    /// Action button hover background fill.
    pub button_hover_bg: RgbaColor,
    /// Opacity of the ambient radial/linear glow behind the icon (`0.0..=1.0`).
    pub glow_opacity: f32,
    /// Horizontal fraction of width over which the ambient glow fades out (`0.05..=1.0`).
    pub glow_spread: f32,
    /// Border stroke thickness in pixels (`0.0..=8.0`).
    pub border_width: f32,
    /// Horizontal fraction of width where top/bottom border fades to transparent (`0.05..=1.0`).
    pub border_fade_stop: f32,
}

impl Default for ColorsConfig {
    fn default() -> Self {
        Self {
            background: RgbaColor::BLACK,
            no_icon_accent: RgbaColor::WHITE,
            override_accent: None,
            text1: RgbaColor::rgb(245, 245, 245),
            text2: RgbaColor::rgb(138, 138, 138),
            text3: RgbaColor::rgb(96, 96, 96),
            attribution: RgbaColor::rgb(78, 78, 78),
            app_name: RgbaColor::rgb(228, 228, 228),
            control_icon: RgbaColor::rgb(122, 122, 122),
            control_icon_hover: RgbaColor::WHITE,
            input_bg: RgbaColor::rgb(6, 6, 6),
            input_border: RgbaColor::rgb(92, 92, 92),
            input_border_focus: RgbaColor::rgb(215, 215, 215),
            input_text: RgbaColor::rgb(235, 235, 235),
            input_placeholder: RgbaColor::rgb(112, 112, 112),
            selection_hover_bg: RgbaColor::rgb(24, 24, 24),
            button_bracket: RgbaColor::rgb(215, 215, 215),
            button_text: RgbaColor::rgb(238, 238, 238),
            button_hover_bg: RgbaColor::rgb(22, 22, 22),
            glow_opacity: 0.34,
            glow_spread: 0.44,
            border_width: 2.0,
            border_fade_stop: 0.45,
        }
    }
}

/// Font and `JetBrains` Nerd Font glyph configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FontConfig {
    /// Preferred font family prefix to search in Windows font directories.
    pub family: String,
    /// Optional explicit path to a `.ttf` or `.otf` font file.
    pub path: Option<PathBuf>,
    /// Font size for `Text1` (title).
    pub size_title: f32,
    /// Font size for `Text2` and `Text3` (body lines).
    pub size_body: f32,
    /// Font size for `#attribution`.
    pub size_attribution: f32,
    /// Font size for `app_name`.
    pub size_app_name: f32,
    /// Font size for inputs, selections, and buttons.
    pub size_control: f32,
    /// Font size for Nerd Font UI icons (close, menu, chevrons).
    pub size_icon: f32,
    /// Nerd Font glyph for the close (`×`) button.
    pub glyph_close: String,
    /// Nerd Font glyph for the menu (`≡`) button.
    pub glyph_menu: String,
    /// Nerd Font glyph for the text input chevron (`>`).
    pub glyph_input_chevron: String,
    /// Nerd Font glyph for the collapsed dropdown chevron (`v`).
    pub glyph_select_chevron: String,
    /// Nerd Font glyph for the expanded dropdown chevron (`^`).
    pub glyph_select_chevron_up: String,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: "JetBrainsMonoNerdFont".to_owned(),
            path: None,
            size_title: 15.0,
            size_body: 13.5,
            size_attribution: 13.0,
            size_app_name: 13.0,
            size_control: 13.5,
            size_icon: 14.0,
            glyph_close: "\u{f0156}".to_owned(),
            glyph_menu: "\u{f035c}".to_owned(),
            glyph_input_chevron: "\u{f0142}".to_owned(),
            glyph_select_chevron: "\u{f0140}".to_owned(),
            glyph_select_chevron_up: "\u{f0143}".to_owned(),
        }
    }
}

/// Geometry and layout padding configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutConfig {
    /// Left/right inner padding in pixels.
    pub padding_x: u32,
    /// Top/bottom inner padding in pixels.
    pub padding_y: u32,
    /// Diameter of the circular profile/app icon in pixels.
    pub icon_size: u32,
    /// Horizontal gap between the icon and text block in pixels.
    pub icon_gap: u32,
    /// Vertical gap between text lines in pixels.
    pub line_gap: u32,
    /// Height of a top hero image in pixels.
    pub hero_height: u32,
    /// Height of a bottom inline image in pixels.
    pub inline_image_height: u32,
    /// Height of text input and dropdown rows in pixels.
    pub input_height: u32,
    /// Height of corner-bracket action buttons in pixels.
    pub button_height: u32,
    /// Vertical spacing between interactive control rows in pixels.
    pub control_gap: u32,
    /// Length of each corner bracket arm in pixels.
    pub bracket_length: f32,
    /// Thickness of corner bracket strokes in pixels.
    pub bracket_thickness: f32,
    /// When to show the top-right `app_name`, menu, and close controls.
    pub show_controls: ControlsVisibility,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            padding_x: 16,
            padding_y: 14,
            icon_size: 52,
            icon_gap: 16,
            line_gap: 3,
            hero_height: 156,
            inline_image_height: 144,
            input_height: 34,
            button_height: 36,
            control_gap: 10,
            bracket_length: 12.0,
            bracket_thickness: 1.5,
            show_controls: ControlsVisibility::Interactive,
        }
    }
}

/// Animation timing and style configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimationConfig {
    /// Entrance animation style.
    pub spawn_style: SpawnStyle,
    /// Exit animation style.
    pub fade_style: FadeStyle,
    /// Spawn animation duration in milliseconds.
    pub spawn_duration_ms: u32,
    /// Fade-out animation duration in milliseconds.
    pub fade_duration_ms: u32,
    /// Stack reflow glide duration in milliseconds.
    pub reflow_duration_ms: u32,
    /// Slide offset distance in pixels for slide animations.
    pub slide_distance_px: f32,
    /// Target animation frame rate while animating (0% CPU when static).
    pub fps: u32,
    /// Easing curve.
    pub easing: EasingKind,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            spawn_style: SpawnStyle::SlideAndFade,
            fade_style: FadeStyle::SlideAndFade,
            spawn_duration_ms: 240,
            fade_duration_ms: 200,
            reflow_duration_ms: 180,
            slide_distance_px: 22.0,
            fps: 60,
            easing: EasingKind::CubicOut,
        }
    }
}

/// Runtime behavior, backend selection, and security guardrails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    /// Default timeout for `duration="short"` toasts in milliseconds.
    pub default_duration_ms: u64,
    /// Timeout for `duration="long"` toasts in milliseconds.
    pub long_duration_ms: u64,
    /// Pause expiration timer while the pointer hovers over a toast.
    pub pause_on_hover: bool,
    /// Notification source backend.
    pub source: ListenerSource,
    /// Suppress native Windows 10/11 toast popup windows while running.
    pub suppress_native_toast: bool,
    /// Polling cadence for `wpndatabase.db` WAL updates in milliseconds.
    pub wpn_poll_interval_ms: u64,
    /// URI schemes allowed for protocol activation when clicking toast actions.
    pub allowed_protocols: Vec<String>,
    /// Maximum allowed image file size in bytes (prevents memory exhaustion).
    pub max_image_bytes: usize,
    /// Maximum allowed decoded image width or height in pixels.
    pub max_image_dimension: u32,
    /// Maximum allowed Toast XML payload size in bytes.
    pub max_xml_bytes: usize,
    /// App names or AUMIDs silenced from showing popups.
    pub muted_apps: Vec<String>,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            default_duration_ms: 5_000,
            long_duration_ms: 25_000,
            pause_on_hover: true,
            source: ListenerSource::Auto,
            suppress_native_toast: true,
            wpn_poll_interval_ms: 350,
            allowed_protocols: vec![
                "https".to_owned(),
                "http".to_owned(),
                "mailto".to_owned(),
                "ms-settings".to_owned(),
            ],
            max_image_bytes: 4 * 1024 * 1024,
            max_image_dimension: 2048,
            max_xml_bytes: 64 * 1024,
            muted_apps: Vec::new(),
        }
    }
}

impl Config {
    /// Clamp and normalize all numeric parameters into safe bounds to prevent
    /// invalid geometry, excessive allocations, or division by zero.
    pub fn sanitize(&mut self) {
        self.position.width = self.position.width.clamp(220, 1200);
        self.position.max_visible = self.position.max_visible.clamp(1, 16);
        self.position.stack_gap = self.position.stack_gap.clamp(0, 120);
        self.position.margin_x = self.position.margin_x.clamp(-4000, 4000);
        self.position.margin_y = self.position.margin_y.clamp(-4000, 4000);

        self.colors.glow_opacity = self.colors.glow_opacity.clamp(0.0, 1.0);
        self.colors.glow_spread = self.colors.glow_spread.clamp(0.05, 1.0);
        self.colors.border_width = self.colors.border_width.clamp(0.0, 8.0);
        self.colors.border_fade_stop = self.colors.border_fade_stop.clamp(0.05, 1.0);

        self.font.size_title = self.font.size_title.clamp(8.0, 48.0);
        self.font.size_body = self.font.size_body.clamp(8.0, 40.0);
        self.font.size_attribution = self.font.size_attribution.clamp(8.0, 36.0);
        self.font.size_app_name = self.font.size_app_name.clamp(8.0, 36.0);
        self.font.size_control = self.font.size_control.clamp(8.0, 36.0);
        self.font.size_icon = self.font.size_icon.clamp(8.0, 36.0);

        self.layout.padding_x = self.layout.padding_x.clamp(4, 64);
        self.layout.padding_y = self.layout.padding_y.clamp(4, 64);
        self.layout.icon_size = self.layout.icon_size.clamp(24, 128);
        self.layout.icon_gap = self.layout.icon_gap.clamp(4, 48);
        self.layout.line_gap = self.layout.line_gap.clamp(0, 24);
        self.layout.hero_height = self.layout.hero_height.clamp(48, 480);
        self.layout.inline_image_height = self.layout.inline_image_height.clamp(48, 480);
        self.layout.input_height = self.layout.input_height.clamp(22, 64);
        self.layout.button_height = self.layout.button_height.clamp(24, 64);
        self.layout.control_gap = self.layout.control_gap.clamp(2, 32);
        self.layout.bracket_length = self.layout.bracket_length.clamp(4.0, 32.0);
        self.layout.bracket_thickness = self.layout.bracket_thickness.clamp(0.5, 4.0);

        self.animation.spawn_duration_ms = self.animation.spawn_duration_ms.clamp(0, 3_000);
        self.animation.fade_duration_ms = self.animation.fade_duration_ms.clamp(0, 3_000);
        self.animation.reflow_duration_ms = self.animation.reflow_duration_ms.clamp(0, 3_000);
        self.animation.slide_distance_px = self.animation.slide_distance_px.clamp(0.0, 240.0);
        self.animation.fps = self.animation.fps.clamp(15, 240);

        self.behavior.default_duration_ms = self.behavior.default_duration_ms.clamp(500, 300_000);
        self.behavior.long_duration_ms = self.behavior.long_duration_ms.clamp(1_000, 600_000);
        self.behavior.wpn_poll_interval_ms = self.behavior.wpn_poll_interval_ms.clamp(100, 10_000);
        self.behavior.max_image_bytes = self
            .behavior
            .max_image_bytes
            .clamp(16 * 1024, 32 * 1024 * 1024);
        self.behavior.max_image_dimension = self.behavior.max_image_dimension.clamp(64, 4096);
        self.behavior.max_xml_bytes = self.behavior.max_xml_bytes.clamp(1024, 512 * 1024);

        // Normalize allowed protocol schemes to lowercase alphanumeric + '+.-' only.
        self.behavior.allowed_protocols = self
            .behavior
            .allowed_protocols
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            })
            .collect();
    }

    /// Parse configuration from a TOML string and sanitize all bounds.
    ///
    /// # Errors
    /// Returns [`ConfigError::Parse`] if TOML syntax or field types are invalid.
    pub fn from_toml_str(source: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = toml::from_str(source)?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// Serialize configuration to a pretty-printed TOML string.
    ///
    /// # Errors
    /// Returns [`ConfigError::Serialize`] if serialization fails.
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Default path for the user's configuration file (`%APPDATA%\custom-notification\config.toml`).
    #[must_use]
    pub fn default_path() -> PathBuf {
        if let Some(app_data) = std::env::var_os("APPDATA") {
            return PathBuf::from(app_data)
                .join("custom-notification")
                .join("config.toml");
        }
        PathBuf::from("config.toml")
    }

    /// Load configuration from `path`, creating a default config file if missing.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if reading, creating, or parsing the file fails.
    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            let mut default_cfg = Self::default();
            default_cfg.sanitize();
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let rendered = default_cfg.to_toml_string()?;
            fs::write(path, rendered)?;
            return Ok(default_cfg);
        }
        let raw = fs::read_to_string(path)?;
        Self::from_toml_str(&raw)
    }

    /// Returns `true` if the given app name or AUMID is muted in configuration.
    #[must_use]
    pub fn is_app_muted(&self, app_id: &str, app_name: &str) -> bool {
        self.behavior.muted_apps.iter().any(|muted| {
            let m = muted.trim();
            !m.is_empty() && (m.eq_ignore_ascii_case(app_id) || m.eq_ignore_ascii_case(app_name))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors_and_rejects_invalid() {
        assert_eq!(
            RgbaColor::parse_hex("#FF1122").unwrap(),
            RgbaColor::rgb(255, 17, 34)
        );
        assert_eq!(
            RgbaColor::parse_hex("#11223380").unwrap(),
            RgbaColor::rgba(17, 34, 51, 128)
        );
        assert!(RgbaColor::parse_hex("FF1122").is_err());
        assert!(RgbaColor::parse_hex("#FFF").is_err());
        assert!(RgbaColor::parse_hex("#GGGGGG").is_err());
    }

    #[test]
    fn sanitizes_out_of_range_values() {
        let raw = r#"
[position]
width = 999999
max_visible = 0

[colors]
glow_opacity = 5.0
border_width = -3.0

[animation]
fps = 99999

[behavior]
allowed_protocols = ["HTTPS", "bad://scheme", "mailto", ""]
max_image_bytes = 999999999999
"#;
        let cfg = Config::from_toml_str(raw).unwrap();
        assert_eq!(cfg.position.width, 1200);
        assert_eq!(cfg.position.max_visible, 1);
        assert!((cfg.colors.glow_opacity - 1.0).abs() < f32::EPSILON);
        assert!((cfg.colors.border_width - 0.0).abs() < f32::EPSILON);
        assert_eq!(cfg.animation.fps, 240);
        assert_eq!(cfg.behavior.allowed_protocols, vec!["https", "mailto"]);
        assert_eq!(cfg.behavior.max_image_bytes, 32 * 1024 * 1024);
    }

    #[test]
    fn roundtrips_default_config_to_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let created = Config::load_or_create(&path).unwrap();
        let reloaded = Config::load_or_create(&path).unwrap();
        assert_eq!(created, reloaded);
    }
}
