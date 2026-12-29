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
    check_xml_safety, sanitize_text_field, validate_local_image_path, SecurityError, MAX_XML_DEPTH,
    MAX_XML_ELEMENTS,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToastImage {
    /// Validated local file path to the image asset.
    pub path: PathBuf,
    /// Crop hint (`circle` vs `none`).
    #[serde(default)]
    pub crop: ImageCrop,
    /// Accessible alternative text.
    #[serde(default)]
    pub alt: String,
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

fn handle_element_start(
    start: &BytesStart<'_>,
    is_empty: bool,
    toast: &mut ToastNotification,
    in_text: &mut bool,
    current_text_is_attribution: &mut bool,
    current_text_buf: &mut String,
    active_selection_idx: &mut Option<usize>,
) -> Result<(), ToastParseError> {
    let tag = std::str::from_utf8(start.local_name().as_ref())?.to_ascii_lowercase();

    match tag.as_str() {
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

                    let img = ToastImage { path, crop, alt };
                    match placement.to_ascii_lowercase().as_str() {
                        "applogooverride" => {
                            toast.app_logo_override = Some(ToastImage {
                                crop: ImageCrop::Circle,
                                ..img
                            });
                        }
                        "hero" => toast.hero_image = Some(img),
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
}
