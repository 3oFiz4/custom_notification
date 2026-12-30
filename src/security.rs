//! Security validation and input sanitization helpers.
//!
//! Guards against:
//! - XML entity expansion / DTD injection (XXE / Billion Laughs)
//! - Unsafe protocol activation (`cmd:`, `powershell:`, arbitrary executables)
//! - UNC path NTLM leakage (`\\attacker\share\icon.png`) and `..` path traversal
//! - Unicode Bidi spoofing and control-character injection in toast text
//! - Image decompression bombs / memory exhaustion

use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// Maximum permitted URI length for protocol activation.
pub const MAX_URI_LEN: usize = 2048;

/// Maximum permitted XML element nesting depth.
pub const MAX_XML_DEPTH: usize = 32;

/// Maximum permitted XML element count per toast payload.
pub const MAX_XML_ELEMENTS: usize = 512;

/// Security validation failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SecurityError {
    /// XML payload exceeds configured byte cap.
    #[error("XML payload exceeds maximum allowed size ({actual} > {limit} bytes)")]
    XmlTooLarge {
        /// Actual byte length.
        actual: usize,
        /// Configured limit.
        limit: usize,
    },
    /// XML contains forbidden DTD or entity declarations.
    #[error("XML payload contains forbidden DOCTYPE or ENTITY declaration")]
    XmlForbiddenDtd,
    /// XML nesting exceeds safe recursion bound.
    #[error("XML nesting depth exceeded safe limit ({0})")]
    XmlTooDeep(usize),
    /// XML contains too many elements.
    #[error("XML element count exceeded safe limit ({0})")]
    XmlTooManyElements(usize),
    /// Protocol URI failed scheme allowlist or syntax validation.
    #[error("disallowed or malformed URI: {0}")]
    UnsafeUri(String),
    /// Image path failed traversal, UNC, or extension validation.
    #[error("disallowed image path: {0}")]
    UnsafeImagePath(String),
    /// Image file exceeds size limit or dimension limit.
    #[error("image exceeds safety limits: {0}")]
    ImageLimitExceeded(String),
}

/// Inspect raw XML text before parsing to block oversized payloads and DTD/XXE attacks.
///
/// # Errors
/// Returns [`SecurityError::XmlTooLarge`] or [`SecurityError::XmlForbiddenDtd`].
pub fn check_xml_safety(xml: &str, max_bytes: usize) -> Result<(), SecurityError> {
    if xml.len() > max_bytes {
        return Err(SecurityError::XmlTooLarge {
            actual: xml.len(),
            limit: max_bytes,
        });
    }
    let upper = xml.to_ascii_uppercase();
    if upper.contains("<!DOCTYPE") || upper.contains("<!ENTITY") {
        return Err(SecurityError::XmlForbiddenDtd);
    }
    Ok(())
}

/// Validate that a URI uses an explicitly allowlisted protocol scheme and contains
/// no control characters or null bytes.
///
/// # Errors
/// Returns [`SecurityError::UnsafeUri`] if validation fails.
pub fn validate_protocol_uri(
    uri: &str,
    allowed_protocols: &[String],
) -> Result<String, SecurityError> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URI_LEN {
        return Err(SecurityError::UnsafeUri(
            "URI is empty or exceeds length limit".to_owned(),
        ));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(SecurityError::UnsafeUri(
            "URI contains control characters".to_owned(),
        ));
    }
    let Some((scheme_raw, rest)) = trimmed.split_once(':') else {
        return Err(SecurityError::UnsafeUri("URI is missing scheme".to_owned()));
    };
    if rest.is_empty() {
        return Err(SecurityError::UnsafeUri(
            "URI has empty target after scheme".to_owned(),
        ));
    }
    let scheme = scheme_raw.to_ascii_lowercase();
    if !scheme
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return Err(SecurityError::UnsafeUri(
            "URI scheme contains illegal characters".to_owned(),
        ));
    }
    if !allowed_protocols.iter().any(|allowed| allowed == &scheme) {
        return Err(SecurityError::UnsafeUri(format!(
            "scheme '{scheme}' is not in allowed_protocols"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Validate and normalize a local image path referenced in a Windows Toast payload.
///
/// Rejects:
/// - Remote URLs (`http://`, `https://`, etc.) to avoid unsolicited network fetches
/// - UNC / network share paths (`\\server\share`) to prevent NTLM credential leaks
/// - Parent directory traversal (`..`)
/// - Control characters or null bytes
/// - Non-image file extensions
///
/// # Errors
/// Returns [`SecurityError::UnsafeImagePath`] if the path is disallowed.
pub fn validate_local_image_path(raw_src: &str) -> Result<PathBuf, SecurityError> {
    let trimmed = raw_src.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URI_LEN {
        return Err(SecurityError::UnsafeImagePath(
            "empty or oversized image path".to_owned(),
        ));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(SecurityError::UnsafeImagePath(
            "image path contains control characters".to_owned(),
        ));
    }

    let normalized = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("file:///") {
        let stripped = &trimmed[8..];
        let without_query = stripped.split(['?', '#']).next().unwrap_or(stripped);
        percent_decode(without_query)
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        let stripped = &trimmed[7..];
        // `file://localhost/C:/...` is a valid local file URI; other hosts are remote UNC paths.
        let stripped = if stripped.len() >= 10 && stripped[..10].eq_ignore_ascii_case("localhost/")
        {
            &stripped[10..]
        } else {
            stripped
        };
        let without_query = stripped.split(['?', '#']).next().unwrap_or(stripped);
        let decoded = percent_decode(without_query);
        let bytes = decoded.as_bytes();
        if !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':') {
            return Err(SecurityError::UnsafeImagePath(
                "remote file:// UNC host is forbidden".to_owned(),
            ));
        }
        decoded
    } else if trimmed.contains("://") {
        return Err(SecurityError::UnsafeImagePath(
            "remote image URI schemes are forbidden".to_owned(),
        ));
    } else {
        trimmed.to_owned()
    };

    if normalized.starts_with("\\\\") || normalized.starts_with("//") {
        return Err(SecurityError::UnsafeImagePath(
            "UNC network paths are forbidden".to_owned(),
        ));
    }

    let path = PathBuf::from(&normalized);
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(SecurityError::UnsafeImagePath(
                "path traversal ('..') is forbidden".to_owned(),
            ));
        }
    }

    if !has_allowed_image_extension(&path) {
        return Err(SecurityError::UnsafeImagePath(format!(
            "unsupported image extension for '{}'",
            path.display()
        )));
    }

    Ok(path)
}

/// Sanitize display text from untrusted toast payloads.
///
/// Strips ASCII control characters (normalizing newlines/tabs to spaces) and
/// removes Unicode bidirectional override characters that can spoof UI text.
#[must_use]
pub fn sanitize_text_field(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars));
    let mut prev_space = false;

    for ch in input.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') && !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if ch == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }

    out.trim_end().to_owned()
}

/// Verify an image file's byte length and header dimensions before decoding full pixels.
///
/// # Errors
/// Returns [`SecurityError::ImageLimitExceeded`] when limits are exceeded or header is unreadable.
pub fn check_image_file_limits(
    path: &Path,
    max_bytes: usize,
    max_dimension: u32,
) -> Result<(u32, u32), SecurityError> {
    let metadata = std::fs::metadata(path)
        .map_err(|err| SecurityError::ImageLimitExceeded(format!("failed to stat image: {err}")))?;
    if metadata.len() as usize > max_bytes {
        return Err(SecurityError::ImageLimitExceeded(format!(
            "file size {} exceeds limit {}",
            metadata.len(),
            max_bytes
        )));
    }
    let reader = image::ImageReader::open(path)
        .and_then(image::ImageReader::with_guessed_format)
        .map_err(|err| {
            SecurityError::ImageLimitExceeded(format!("failed to read image header: {err}"))
        })?;
    let (w, h) = reader.into_dimensions().map_err(|err| {
        SecurityError::ImageLimitExceeded(format!("failed to read image header: {err}"))
    })?;
    if w == 0 || h == 0 || w > max_dimension || h > max_dimension {
        return Err(SecurityError::ImageLimitExceeded(format!(
            "dimensions {w}x{h} exceed limit {max_dimension}x{max_dimension}"
        )));
    }
    Ok((w, h))
}

/// Verify in-memory image bytes' length and header dimensions before decoding full pixels.
///
/// # Errors
/// Returns [`SecurityError::ImageLimitExceeded`] when limits are exceeded or header is unreadable.
pub fn check_image_bytes_limits(
    bytes: &[u8],
    max_bytes: usize,
    max_dimension: u32,
) -> Result<(u32, u32), SecurityError> {
    if bytes.is_empty() || bytes.len() > max_bytes {
        return Err(SecurityError::ImageLimitExceeded(format!(
            "buffer size {} exceeds limit {}",
            bytes.len(),
            max_bytes
        )));
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| {
            SecurityError::ImageLimitExceeded(format!("failed to read image header: {err}"))
        })?;
    let (w, h) = reader.into_dimensions().map_err(|err| {
        SecurityError::ImageLimitExceeded(format!("failed to read image header: {err}"))
    })?;
    if w == 0 || h == 0 || w > max_dimension || h > max_dimension {
        return Err(SecurityError::ImageLimitExceeded(format!(
            "dimensions {w}x{h} exceed limit {max_dimension}x{max_dimension}"
        )));
    }
    Ok((w, h))
}

fn has_allowed_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    // Chromium/Electron/Vivaldi/Discord save Windows toast icons as `.tmp` files
    // containing raw PNG/JPEG data; magic-byte validation happens in `check_image_file_limits`.
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "jfif" | "webp" | "bmp" | "ico" | "gif" | "tmp"
    )
}

const fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{061C}'
    )
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[idx + 1..idx + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    decoded.push(val);
                    idx += 3;
                    continue;
                }
            }
        }
        decoded.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
