//! Windows 10/11 Toast notification data model and safe XML parser.
//!
//! Supports standard Windows Toast XML schema:
//! - `<toast launch="..." duration="short|long">`
//! - `<visual><binding template="ToastGeneric">`
//! - `<text>` (`Text1`, `Text2`, `Text3`) and `<text placement="attribution">`
//! - `<image placement="appLogoOverride" hint-crop="circle" src="..."/>`
//! - `<image placement="hero" src="..."/>`
//! - `<image src="..."/>` (inline bottom image)
//! - `<actions><input type="text|selection" ...><selection .../><action .../></actions>`
//! - `<audio silent="true"/>`

use std::path::{Path, PathBuf};

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::security::{
    check_xml_safety, sanitize_text_field, validate_local_image_path, validate_protocol_uri,
    SecurityError, MAX_XML_DEPTH, MAX_XML_ELEMENTS,
};

/// Errors produced while parsing a Windows Toast XML payload.
#[derive(Debug, Error)]
pub enum ToastParseError {
    /// Security constraint violated before or during parsing.
    #[error("security validation failed: {0}")]
    Security(#[from] SecurityError),
    /// Malformed XML syntax.
    #[error("XML parse error: {0}")]
    Xml(#[from] quick_xml::Error),
    /// Invalid UTF-8 in XML attribute or text node.
    #[error("UTF-8 decode error: {0}")]
    Utf8(#[from] std::str::Utf8Error),
}

/// Duration hint from `<toast duration="short|long">`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToastDuration {
    /// Standard short toast (~5s).
    #[default]
    Short,
    /// Long toast (~25s).
    Long,
}

/// Activation behavior for a `<action>` button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ActivationType {
    /// Brings the target app to foreground (default).
    #[default]
    Foreground,
    /// Invokes a background handler without stealing focus.
    Background,
    /// Launches a URI protocol (validated against `allowed_protocols`).
    Protocol,
    /// System action (e.g., `dismiss` or `snooze`).
    System,
}

/// Image crop style (`hint-crop="circle"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ImageCrop {
    /// Default rectangular crop.
    #[default]
    None,
    /// Circular avatar crop.
    Circle,
}

/// Image attached to a toast (`appLogoOverride`, `hero`, or inline).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToastImage {
    /// Validated local file path to the image asset.
    pub path: PathBuf,
    /// Crop hint (`circle` vs `none`).
    #[serde(default)]
    pub crop: ImageCrop,
    /// Accessible alternative text.
    #[serde(default)]
    pub alt: String,
    /// Eagerly snapshotted raw image bytes (protects against short-lived browser `.tmp` files
    /// deleted before the UI thread decodes the toast).
    #[serde(skip)]
    pub bytes: Option<Vec<u8>>,
}

/// Option inside a `<input type="selection">` dropdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionOption {
    /// Selection option identifier returned upon activation.
    pub id: String,
    /// Display label.
    pub content: String,
}

/// Interactive input element in `<actions>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ToastInput {
    /// Freeform text input (`input[type="text"]`).
    Text {
        /// Input field identifier.
        id: String,
        /// Optional title label.
        #[serde(default)]
        title: String,
        /// Placeholder hint displayed when empty.
        #[serde(default)]
        placeholder: String,
        /// Initial text value.
        #[serde(default)]
        value: String,
    },
    /// Dropdown selection (`input[type="selection"]`).
    Selection {
        /// Selection field identifier.
        id: String,
        /// Optional title label.
        #[serde(default)]
        title: String,
        /// Currently selected option ID.
        #[serde(default)]
        selected_id: String,
        /// Available selectable options.
        #[serde(default)]
        items: Vec<SelectionOption>,
    },
}

/// Interactive action button in `<actions>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToastAction {
    /// Button display label.
    pub content: String,
    /// Arguments or URI passed when activated.
    #[serde(default)]
    pub arguments: String,
    /// Activation behavior.
    #[serde(default)]
    pub activation_type: ActivationType,
    /// Optional associated input ID (for quick-reply buttons).
    #[serde(default)]
    pub input_id: Option<String>,
}

/// Complete normalized Windows Toast notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToastNotification {
    /// Unique notification ID (from WPN DB, `WinRT`, or IPC generator).
    #[serde(default)]
    pub id: u64,
    /// Optional replacement tag.
    #[serde(default)]
    pub tag: Option<String>,
    /// Optional notification group.
    #[serde(default)]
    pub group: Option<String>,
    /// Application User Model ID (AUMID).
    #[serde(default)]
    pub app_id: String,
    /// Human-readable application display name (`app_name`).
    #[serde(default)]
    pub app_name: String,
    /// Fallback application icon resolved from Windows handler assets.
    #[serde(default)]
    pub app_icon_path: Option<PathBuf>,
    /// Eagerly snapshotted fallback icon bytes (from handler `IconUri` or browser favicon cache).
    #[serde(skip)]
    pub app_icon_bytes: Option<Vec<u8>>,
    /// Launch arguments or URI when clicking the toast body.
    #[serde(default)]
    pub launch: Option<String>,
    /// Display duration hint.
    #[serde(default)]
    pub duration: ToastDuration,
    /// Whether notification audio is silenced.
    #[serde(default)]
    pub silent: bool,
    /// Text lines (`Text1`, `Text2`, `Text3`).
    #[serde(default)]
    pub texts: Vec<String>,
    /// Optional attribution tag (`#attribution`).
    #[serde(default)]
    pub attribution: Option<String>,
    /// Profile or app logo override image (`placement="appLogoOverride"`).
    #[serde(default)]
    pub app_logo_override: Option<ToastImage>,
    /// Top banner hero image (`placement="hero"`).
    #[serde(default)]
    pub hero_image: Option<ToastImage>,
    /// Bottom inline image.
    #[serde(default)]
    pub inline_image: Option<ToastImage>,
    /// Interactive inputs (text fields and selection dropdowns).
    #[serde(default)]
    pub inputs: Vec<ToastInput>,
    /// Interactive action buttons.
    #[serde(default)]
    pub actions: Vec<ToastAction>,
}

impl ToastNotification {
    /// Returns the effective profile/app icon path to display on the left side.
    ///
    /// Prefers `app_logo_override` (profile icon), falling back to `app_icon_path`
    /// (application icon). Returns `None` if neither is available or exists on disk,
    /// in which case `Text1..3` expand into the icon space and the accent color becomes white.
    #[must_use]
    pub fn effective_icon_path(&self) -> Option<&Path> {
        if let Some(ref logo) = self.app_logo_override {
            if logo.path.is_file() {
                return Some(logo.path.as_path());
            }
        }
        if let Some(ref app_icon) = self.app_icon_path {
            if app_icon.is_file() {
                return Some(app_icon.as_path());
            }
        }
        None
    }

    /// Returns pre-loaded raw icon bytes if eagerly snapshotted or resolved from cache.
    #[must_use]
    pub fn effective_icon_bytes(&self) -> Option<&[u8]> {
        if let Some(ref logo) = self.app_logo_override {
            if let Some(ref bytes) = logo.bytes {
                if !bytes.is_empty() {
                    return Some(bytes.as_slice());
                }
            }
        }
        if let Some(ref bytes) = self.app_icon_bytes {
            if !bytes.is_empty() {
                return Some(bytes.as_slice());
            }
        }
        None
    }

    /// Eagerly read local image files into memory (bounded by `max_bytes`) so short-lived
    /// temporary files (such as Chromium/Vivaldi `Notification Resources\*.tmp` icons deleted
    /// after a few seconds) remain available when the toast is rendered or dequeued.
    pub fn snapshot_local_images(&mut self, max_bytes: usize) {
        if let Some(ref mut logo) = self.app_logo_override {
            if logo.bytes.is_none() {
                logo.bytes = read_bounded_image_file(&logo.path, max_bytes);
            }
        }
        if let Some(ref mut hero) = self.hero_image {
            if hero.bytes.is_none() {
                hero.bytes = read_bounded_image_file(&hero.path, max_bytes);
            }
        }
        if let Some(ref mut inline) = self.inline_image {
            if inline.bytes.is_none() {
                inline.bytes = read_bounded_image_file(&inline.path, max_bytes);
            }
        }
        if self.app_icon_bytes.is_none() {
            if let Some(ref app_icon) = self.app_icon_path {
                self.app_icon_bytes = read_bounded_image_file(app_icon, max_bytes);
            }
        }
    }

    /// If `inline_image` and `hero_image` are absent and `Text2` or `Text3` references an image
    /// file (`...[file_name].[png|jpg|jpeg|webp|gif|bmp|ico|jfif]`), attempt to locate that image
    /// locally, embed it as `inline_image`, and remove the filename token from the text line.
    pub fn resolve_embedded_text_image(&mut self, search_dirs: &[PathBuf], max_bytes: usize) {
        if self.inline_image.is_some() || self.hero_image.is_some() || self.texts.len() < 2 {
            return;
        }

        for idx in 1..self.texts.len() {
            let line = self.texts[idx].clone();
            let Some((matched_token, cleaned_line)) = extract_image_token_from_text(&line) else {
                continue;
            };

            let resolved_path =
                resolve_local_text_image_path(&matched_token, self.launch.as_deref(), search_dirs);
            let Some(path) = resolved_path else {
                continue;
            };

            let Some(bytes) = read_bounded_image_file(&path, max_bytes) else {
                continue;
            };

            self.inline_image = Some(ToastImage {
                path,
                crop: ImageCrop::None,
                alt: matched_token,
                bytes: Some(bytes),
            });

            if cleaned_line.is_empty() {
                self.texts.remove(idx);
            } else {
                self.texts[idx] = cleaned_line;
            }
            return;
        }
    }

    /// Resolve a safe clickable URI exposed by this notification when the user clicks its body.
    ///
    /// Checks (in order):
    /// 1. `launch` directly (e.g. `https://example.com`, `mailto:...`, `ms-settings:...`)
    /// 2. Embedded URI inside `launch` (e.g. Chromium's `0|1|Default|Vivaldi.XYZ|0|https://...`)
    /// 3. First `http://`/`https://` URL appearing in `texts`
    /// 4. First `ActivationType::Protocol` action's `arguments`
    /// 5. Domain host in `attribution` (promoted to `https://<host>` when `https` is allowed)
    #[must_use]
    pub fn resolve_click_uri(&self, allowed_protocols: &[String]) -> Option<String> {
        if let Some(ref launch) = self.launch {
            if let Ok(safe) = validate_protocol_uri(launch, allowed_protocols) {
                return Some(safe);
            }
            if let Some(embedded) = extract_uri_from_launch(launch, allowed_protocols) {
                return Some(embedded);
            }
        }

        for line in &self.texts {
            if let Some(url) = extract_http_url_from_text(line, allowed_protocols) {
                return Some(url);
            }
        }

        for action in &self.actions {
            if action.activation_type == ActivationType::Protocol {
                if let Ok(safe) = validate_protocol_uri(&action.arguments, allowed_protocols) {
                    return Some(safe);
                }
            }
        }

        if let Some(ref attr) = self.attribution {
            let host = attr.trim().trim_start_matches("via ").trim();
            if !host.is_empty()
                && host.contains('.')
                && !host.contains([' ', '/', '\\', ':', '@', '"', '\''])
                && host.len() <= 253
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            {
                let candidate = format!("https://{host}");
                if let Ok(safe) = validate_protocol_uri(&candidate, allowed_protocols) {
                    return Some(safe);
                }
            }
        }

        None
    }

    /// Returns `true` if this toast contains any interactive controls (inputs or buttons).
    #[must_use]
    pub fn is_interactive(&self) -> bool {
        !self.inputs.is_empty() || !self.actions.is_empty()
    }

    /// Primary title line (`Text1`).
    #[must_use]
    pub fn text1(&self) -> Option<&str> {
        self.texts.first().map(String::as_str)
    }

    /// Secondary line (`Text2`).
    #[must_use]
    pub fn text2(&self) -> Option<&str> {
        self.texts.get(1).map(String::as_str)
    }

    /// Tertiary line (`Text3`).
    #[must_use]
    pub fn text3(&self) -> Option<&str> {
        self.texts.get(2).map(String::as_str)
    }
}

/// Parse a Windows 10/11 Toast XML payload into a sanitized [`ToastNotification`].
///
/// # Errors
/// Returns [`ToastParseError`] on security violations or malformed XML.
pub fn parse_toast_xml(xml: &str, max_bytes: usize) -> Result<ToastNotification, ToastParseError> {
    check_xml_safety(xml, max_bytes)?;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut toast = ToastNotification::default();
    let mut depth: usize = 0;
    let mut element_count: usize = 0;

    let mut in_text = false;
    let mut current_text_is_attribution = false;
    let mut current_text_buf = String::new();
    let mut active_selection_idx: Option<usize> = None;
    let mut legacy_image_template = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref start)) => {
                depth += 1;
                element_count += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(SecurityError::XmlTooDeep(MAX_XML_DEPTH).into());
                }
                if element_count > MAX_XML_ELEMENTS {
                    return Err(SecurityError::XmlTooManyElements(MAX_XML_ELEMENTS).into());
                }
                handle_element_start(
                    start,
                    false,
                    &mut toast,
                    &mut in_text,
                    &mut current_text_is_attribution,
                    &mut current_text_buf,
                    &mut active_selection_idx,
                    &mut legacy_image_template,
                )?;
            }
            Ok(Event::Empty(ref start)) => {
                element_count += 1;
                if element_count > MAX_XML_ELEMENTS {
                    return Err(SecurityError::XmlTooManyElements(MAX_XML_ELEMENTS).into());
                }
                handle_element_start(
                    start,
                    true,
                    &mut toast,
                    &mut in_text,
                    &mut current_text_is_attribution,
                    &mut current_text_buf,
                    &mut active_selection_idx,
                    &mut legacy_image_template,
                )?;
            }
            Ok(Event::Text(text)) => {
                if in_text {
                    let decoded = text.unescape()?;
                    if !current_text_buf.is_empty() {
                        current_text_buf.push(' ');
                    }
                    current_text_buf.push_str(&decoded);
                }
            }
            Ok(Event::CData(cdata)) => {
                if in_text {
                    let s = std::str::from_utf8(cdata.as_ref())?;
                    current_text_buf.push_str(s);
                }
            }
            Ok(Event::End(ref end)) => {
                depth = depth.saturating_sub(1);
                let local = end.local_name();
                let name = std::str::from_utf8(local.as_ref())?;
                if name.eq_ignore_ascii_case("text") && in_text {
                    let cleaned = sanitize_text_field(&current_text_buf, 280);
                    if !cleaned.is_empty() {
                        if current_text_is_attribution {
                            toast.attribution = Some(cleaned);
                        } else if toast.texts.len() < 3 {
                            toast.texts.push(cleaned);
                        }
                    }
                    in_text = false;
                    current_text_is_attribution = false;
                    current_text_buf.clear();
                } else if name.eq_ignore_ascii_case("input") {
                    active_selection_idx = None;
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(ToastParseError::Xml(err)),
        }
    }

    Ok(toast)
}

#[allow(clippy::too_many_arguments)]
fn handle_element_start(
    start: &BytesStart<'_>,
    is_empty: bool,
    toast: &mut ToastNotification,
    in_text: &mut bool,
    current_text_is_attribution: &mut bool,
    current_text_buf: &mut String,
    active_selection_idx: &mut Option<usize>,
    legacy_image_template: &mut bool,
) -> Result<(), ToastParseError> {
    let tag = std::str::from_utf8(start.local_name().as_ref())?.to_ascii_lowercase();

    match tag.as_str() {
        "binding" => {
            if let Some(template) = get_attr(start, "template")? {
                let lower = template.to_ascii_lowercase();
                *legacy_image_template = lower.starts_with("toastimageandtext");
            }
        }
        "toast" => {
            if let Some(launch) = get_attr(start, "launch")? {
                toast.launch = Some(sanitize_text_field(&launch, 1024));
            }
            if let Some(duration) = get_attr(start, "duration")? {
                if duration.eq_ignore_ascii_case("long") {
                    toast.duration = ToastDuration::Long;
                }
            }
        }
        "audio" => {
            if let Some(silent) = get_attr(start, "silent")? {
                toast.silent = silent.eq_ignore_ascii_case("true");
            }
        }
        "text" if !is_empty => {
            *in_text = true;
            current_text_buf.clear();
            *current_text_is_attribution = get_attr(start, "placement")?
                .is_some_and(|p| p.eq_ignore_ascii_case("attribution"));
        }
        "image" => {
            if let Some(src) = get_attr(start, "src")? {
                if let Ok(path) = validate_local_image_path(&src) {
                    let placement = get_attr(start, "placement")?.unwrap_or_default();
                    let crop = if get_attr(start, "hint-crop")?
                        .is_some_and(|c| c.eq_ignore_ascii_case("circle"))
                    {
                        ImageCrop::Circle
                    } else {
                        ImageCrop::None
                    };
                    let alt = get_attr(start, "alt")?
                        .map(|a| sanitize_text_field(&a, 128))
                        .unwrap_or_default();

                    let img = ToastImage {
                        path,
                        crop,
                        alt,
                        bytes: None,
                    };
                    match placement.to_ascii_lowercase().as_str() {
                        "applogooverride" => {
                            toast.app_logo_override = Some(ToastImage {
                                crop: ImageCrop::Circle,
                                ..img
                            });
                        }
                        "hero" => toast.hero_image = Some(img),
                        "" if *legacy_image_template && toast.app_logo_override.is_none() => {
                            toast.app_logo_override = Some(ToastImage {
                                crop: ImageCrop::Circle,
                                ..img
                            });
                        }
                        _ => {
                            if toast.inline_image.is_none() {
                                toast.inline_image = Some(img);
                            }
                        }
                    }
                }
            }
        }
        "input" => {
            let id = get_attr(start, "id")?
                .map(|v| sanitize_text_field(&v, 64))
                .unwrap_or_default();
            let kind = get_attr(start, "type")?.unwrap_or_else(|| "text".to_owned());
            let title = get_attr(start, "title")?
                .map(|v| sanitize_text_field(&v, 128))
                .unwrap_or_default();
            let default_input = get_attr(start, "defaultInput")?
                .map(|v| sanitize_text_field(&v, 256))
                .unwrap_or_default();

            if kind.eq_ignore_ascii_case("selection") {
                let idx = toast.inputs.len();
                toast.inputs.push(ToastInput::Selection {
                    id,
                    title,
                    selected_id: default_input,
                    items: Vec::new(),
                });
                if !is_empty {
                    *active_selection_idx = Some(idx);
                }
            } else {
                let placeholder = get_attr(start, "placeHolderContent")?
                    .map(|v| sanitize_text_field(&v, 128))
                    .unwrap_or_default();
                toast.inputs.push(ToastInput::Text {
                    id,
                    title,
                    placeholder,
                    value: default_input,
                });
            }
        }
        "selection" => {
            if let Some(sel_idx) = *active_selection_idx {
                if let Some(ToastInput::Selection {
                    items, selected_id, ..
                }) = toast.inputs.get_mut(sel_idx)
                {
                    let id = get_attr(start, "id")?
                        .map(|v| sanitize_text_field(&v, 64))
                        .unwrap_or_default();
                    let content = get_attr(start, "content")?
                        .map(|v| sanitize_text_field(&v, 128))
                        .unwrap_or_default();
                    if !content.is_empty() && items.len() < 16 {
                        if selected_id.is_empty() {
                            selected_id.clone_from(&id);
                        }
                        items.push(SelectionOption { id, content });
                    }
                }
            }
        }
        "action" => {
            // Skip right-click / context-menu actions (e.g. Chromium's
            // "Go to Vivaldi notification settings" entry) so they don't render as buttons.
            let is_context_menu = get_attr(start, "placement")?
                .is_some_and(|p| p.eq_ignore_ascii_case("contextmenu"));
            if is_context_menu {
                return Ok(());
            }
            let content = get_attr(start, "content")?
                .map(|v| sanitize_text_field(&v, 64))
                .unwrap_or_default();
            if !content.is_empty() && toast.actions.len() < 5 {
                let arguments = get_attr(start, "arguments")?
                    .map(|v| sanitize_text_field(&v, 1024))
                    .unwrap_or_default();
                let activation_type = match get_attr(start, "activationType")?
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "background" => ActivationType::Background,
                    "protocol" => ActivationType::Protocol,
                    "system" => ActivationType::System,
                    _ => ActivationType::Foreground,
                };
                let input_id =
                    get_attr(start, "hint-inputId")?.map(|v| sanitize_text_field(&v, 64));
                toast.actions.push(ToastAction {
                    content,
                    arguments,
                    activation_type,
                    input_id,
                });
            }
        }
        _ => {}
    }

    Ok(())
}

/// Default local directories searched when a toast's `Text2`/`Text3` mentions a bare image
/// filename (e.g. `Uploaded vivaldi_NHJHuzoffH.png`).
#[must_use]
pub fn default_local_image_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let base = PathBuf::from(profile);
        for rel in [
            &["Pictures", "Screenshots"][..],
            &["Pictures"][..],
            &["Documents", "ShareX", "Screenshots"][..],
            &["Downloads"][..],
            &["Desktop"][..],
        ] {
            let mut p = base.clone();
            for seg in rel {
                p.push(seg);
            }
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    let tmp = std::env::temp_dir();
    if tmp.is_dir() && !dirs.contains(&tmp) {
        dirs.push(tmp);
    }
    dirs
}

fn has_embedded_image_extension(token: &str) -> bool {
    let Some((_, ext)) = token.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "jfif" | "webp" | "bmp" | "gif" | "ico"
    )
}

fn extract_image_token_from_text(line: &str) -> Option<(String, String)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for (idx, raw) in tokens.iter().enumerate() {
        let trimmed = raw.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | ':'
            )
        });
        if trimmed.len() < 5
            || trimmed.contains("://")
            || trimmed.starts_with("\\\\")
            || !has_embedded_image_extension(trimmed)
        {
            continue;
        }
        let mut remaining = Vec::with_capacity(tokens.len().saturating_sub(1));
        for (i, t) in tokens.iter().enumerate() {
            if i != idx {
                remaining.push(*t);
            }
        }
        let cleaned = remaining.join(" ").trim().to_owned();
        return Some((trimmed.to_owned(), cleaned));
    }
    None
}

fn resolve_local_text_image_path(
    token: &str,
    launch: Option<&str>,
    search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    // 1. Direct local path in text (e.g. `C:\Users\...\image.png`).
    if token.contains(['\\', '/']) {
        if let Ok(path) = validate_local_image_path(token) {
            if path.is_file() {
                return Some(path);
            }
        }
    }

    // 2. Local image path in the toast's `launch` attribute (common for screenshot tools).
    if let Some(launch_str) = launch {
        if let Ok(path) = validate_local_image_path(launch_str) {
            if path.is_file() {
                return Some(path);
            }
        }
    }

    // 3. Bare filename lookup across local user screenshot/picture/download directories.
    let file_name = Path::new(token).file_name()?.to_str()?;
    for dir in search_dirs {
        if let Some(found) = find_file_in_dir(dir, file_name, 2) {
            if let Ok(valid) = validate_local_image_path(&found.to_string_lossy()) {
                return Some(valid);
            }
        }
    }
    None
}

fn find_file_in_dir(dir: &Path, target_name: &str, max_depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
            {
                return Some(path);
            }
        } else if max_depth > 0 && path.is_dir() {
            subdirs.push(path);
        }
    }
    if max_depth > 0 {
        // Check newest subdirectories first (e.g. ShareX `YYYY-MM` folders).
        subdirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        for sub in subdirs.into_iter().take(16) {
            if let Some(found) = find_file_in_dir(&sub, target_name, max_depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn extract_uri_from_launch(launch: &str, allowed_protocols: &[String]) -> Option<String> {
    for raw_part in launch.split(|c: char| c == '|' || c.is_whitespace() || c == '"' || c == '\'') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let candidate = part
            .strip_prefix("url=")
            .or_else(|| part.strip_prefix("URL="))
            .or_else(|| part.strip_prefix("uri="))
            .or_else(|| part.strip_prefix("href="))
            .unwrap_or(part);
        if candidate.contains("://") {
            if let Ok(safe) = validate_protocol_uri(candidate, allowed_protocols) {
                return Some(safe);
            }
        }
    }
    None
}

fn extract_http_url_from_text(line: &str, allowed_protocols: &[String]) -> Option<String> {
    for raw in line.split_whitespace() {
        let trimmed = raw
            .trim_start_matches(['(', '[', '<', '"', '\''])
            .trim_end_matches([')', ']', '>', '"', '\'', '.', ',', ';', ':', '!', '?']);
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            if let Ok(safe) = validate_protocol_uri(trimmed, allowed_protocols) {
                return Some(safe);
            }
        }
    }
    None
}

fn read_bounded_image_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    // Retry briefly in case the browser just finished writing the `.tmp` file and still holds a transient lock.
    for attempt in 0..3 {
        match std::fs::metadata(path) {
            Ok(meta) => {
                let len = meta.len() as usize;
                if len == 0 || len > max_bytes {
                    return None;
                }
                match std::fs::read(path) {
                    Ok(bytes) if !bytes.is_empty() && bytes.len() <= max_bytes => {
                        return Some(bytes);
                    }
                    Err(err)
                        if attempt < 2
                            && (err.kind() == std::io::ErrorKind::PermissionDenied
                                || err.raw_os_error() == Some(32)) =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                    Ok(_) | Err(_) => return None,
                }
            }
            Err(err)
                if attempt < 2
                    && (err.kind() == std::io::ErrorKind::PermissionDenied
                        || err.raw_os_error() == Some(32)) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
    None
}

fn get_attr(start: &BytesStart<'_>, target: &str) -> Result<Option<String>, ToastParseError> {
    for attr_res in start.attributes() {
        let attr = attr_res.map_err(quick_xml::Error::InvalidAttr)?;
        let local = attr.key.local_name();
        let key = std::str::from_utf8(local.as_ref())?;
        if key.eq_ignore_ascii_case(target) {
            let val = attr.unescape_value()?;
            return Ok(Some(val.into_owned()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_interactive_windows_toast_xml() {
        let xml = r#"
        <toast launch="https://example.com/chat" duration="long">
            <visual>
                <binding template="ToastGeneric">
                    <text>Text1</text>
                    <text>Text2</text>
                    <text>Text3</text>
                    <text placement="attribution">#attribution</text>
                    <image placement="appLogoOverride" hint-crop="circle" src="C:/Windows/Web/Wallpaper/avatar.png"/>
                    <image placement="hero" src="C:/Windows/Web/Wallpaper/hero.jpg"/>
                    <image src="C:/Windows/Web/Wallpaper/inline.png"/>
                </binding>
            </visual>
            <actions>
                <input id="reply" type="text" placeHolderContent="input[type=&quot;text&quot;]"/>
                <input id="snooze" type="selection" defaultInput="1">
                    <selection id="1" content="selection[1]"/>
                    <selection id="2" content="selection[2]"/>
                </input>
                <action content="button[1]" arguments="action=1" activationType="foreground"/>
                <action content="button[2]" arguments="https://example.com" activationType="protocol"/>
            </actions>
            <audio silent="true"/>
        </toast>
        "#;

        let parsed = parse_toast_xml(xml, 64 * 1024).unwrap();
        assert_eq!(parsed.duration, ToastDuration::Long);
        assert!(parsed.silent);
        assert_eq!(parsed.texts, vec!["Text1", "Text2", "Text3"]);
        assert_eq!(parsed.attribution.as_deref(), Some("#attribution"));
        assert!(parsed.app_logo_override.is_some());
        assert!(parsed.hero_image.is_some());
        assert!(parsed.inline_image.is_some());
        assert_eq!(parsed.inputs.len(), 2);
        assert_eq!(parsed.actions.len(), 2);
        assert_eq!(parsed.actions[1].activation_type, ActivationType::Protocol);
    }

    #[test]
    fn blocks_xxe_dtd_and_unc_images() {
        let xxe = r#"<!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><toast><visual><binding><text>&xxe;</text></binding></visual></toast>"#;
        assert!(matches!(
            parse_toast_xml(xxe, 64 * 1024),
            Err(ToastParseError::Security(SecurityError::XmlForbiddenDtd))
        ));

        let unc_xml = r#"<toast><visual><binding><text>Hi</text><image placement="appLogoOverride" src="\\evil.server\share\leak.png"/></binding></visual></toast>"#;
        let parsed = parse_toast_xml(unc_xml, 64 * 1024).unwrap();
        assert!(parsed.app_logo_override.is_none());
    }

    #[test]
    fn embeds_local_image_referenced_in_text2_and_strips_filename() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("vivaldi_NHJHuzoffH.png");
        let img = image::RgbaImage::from_pixel(32, 32, image::Rgba([40, 180, 90, 255]));
        img.save(&img_path).unwrap();

        let mut toast = ToastNotification {
            texts: vec![
                "Discord".to_owned(),
                "Uploaded vivaldi_NHJHuzoffH.png".to_owned(),
            ],
            ..ToastNotification::default()
        };
        toast.resolve_embedded_text_image(&[dir.path().to_path_buf()], 1024 * 1024);

        let embedded = toast
            .inline_image
            .as_ref()
            .expect("image should be embedded");
        assert_eq!(embedded.path, img_path);
        assert!(embedded.bytes.as_ref().is_some_and(|b| !b.is_empty()));
        assert_eq!(toast.texts, vec!["Discord", "Uploaded"]);
    }

    #[test]
    fn resolves_click_uri_from_chromium_launch_text_and_attribution() {
        let allowed = vec!["https".to_owned(), "http".to_owned(), "mailto".to_owned()];

        // 1. Chromium pipe-delimited launch payload
        let chromium = ToastNotification {
            launch: Some(
                "0|1|Default|Vivaldi.YAR52RZ5KFIFIIYNXFIE77LHFY|0|https://www.bennish.net/|n#https://www.bennish.net#4"
                    .to_owned(),
            ),
            ..ToastNotification::default()
        };
        assert_eq!(
            chromium.resolve_click_uri(&allowed).as_deref(),
            Some("https://www.bennish.net/")
        );

        // 2. URL inside text body
        let in_text = ToastNotification {
            texts: vec![
                "GitHub".to_owned(),
                "See https://github.com/rust-lang/rust/pull/1.".to_owned(),
            ],
            ..ToastNotification::default()
        };
        assert_eq!(
            in_text.resolve_click_uri(&allowed).as_deref(),
            Some("https://github.com/rust-lang/rust/pull/1")
        );

        // 3. Attribution domain fallback
        let attr_only = ToastNotification {
            attribution: Some("www.bennish.net".to_owned()),
            ..ToastNotification::default()
        };
        assert_eq!(
            attr_only.resolve_click_uri(&allowed).as_deref(),
            Some("https://www.bennish.net")
        );

        // 4. Blocks dangerous schemes even when embedded in launch
        let unsafe_launch = ToastNotification {
            launch: Some("0|1|cmd://evil|javascript://alert(1)".to_owned()),
            ..ToastNotification::default()
        };
        assert!(unsafe_launch.resolve_click_uri(&allowed).is_none());
    }
}
