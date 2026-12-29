//! Local Windows Named Pipe IPC for sending structured or XML notifications
//! to a running `custom-notification` daemon.

use std::sync::mpsc::Sender;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::security::sanitize_text_field;
use crate::toast::{parse_toast_xml, ToastNotification, ToastParseError};

/// Named Pipe path for local IPC communication.
pub const PIPE_NAME: &str = r"\\.\pipe\custom-notification-v1";

/// Maximum accepted IPC payload size in bytes (prevents memory exhaustion).
pub const MAX_IPC_BYTES: usize = 128 * 1024;

/// Errors produced by IPC parsing, serving, or client writes.
#[derive(Debug, Error)]
pub enum IpcError {
    /// Incoming IPC payload exceeded [`MAX_IPC_BYTES`].
    #[error("IPC payload exceeds maximum allowed size ({actual} > {MAX_IPC_BYTES} bytes)")]
    PayloadTooLarge {
        /// Actual byte length.
        actual: usize,
    },
    /// Invalid UTF-8 bytes received.
    #[error("IPC payload is not valid UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    /// Invalid JSON payload.
    #[error("IPC JSON decode error: {0}")]
    Json(#[from] serde_json::Error),
    /// Invalid Toast XML payload.
    #[error("IPC XML parse error: {0}")]
    Xml(#[from] ToastParseError),
    /// OS I/O error on the Named Pipe.
    #[error("IPC pipe I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Wire format accepted over the Named Pipe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "lowercase")]
pub enum IpcMessage {
    /// Raw Windows Toast XML document.
    Xml {
        /// Optional application name override.
        #[serde(default)]
        app_name: String,
        /// Toast XML string.
        xml: String,
    },
    /// Pre-structured [`ToastNotification`].
    Toast {
        /// Structured notification payload.
        toast: Box<ToastNotification>,
    },
}

/// Safely decode and validate raw bytes received over IPC into a [`ToastNotification`].
///
/// Supports:
/// - Raw `<toast ...>` XML strings directly
/// - JSON-encoded [`IpcMessage`] envelopes
/// - Direct JSON-encoded [`ToastNotification`] objects
///
/// # Errors
/// Returns [`IpcError`] if the payload exceeds size limits or fails security/schema validation.
pub fn parse_ipc_payload(
    bytes: &[u8],
    max_xml_bytes: usize,
) -> Result<ToastNotification, IpcError> {
    if bytes.len() > MAX_IPC_BYTES {
        return Err(IpcError::PayloadTooLarge {
            actual: bytes.len(),
        });
    }
    let text = std::str::from_utf8(bytes)?.trim();
    if text.is_empty() {
        return Err(IpcError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "empty IPC payload",
        )));
    }

    if text.starts_with('<') {
        let mut toast = parse_toast_xml(text, max_xml_bytes)?;
        if toast.app_name.is_empty() {
            "Notification".clone_into(&mut toast.app_name);
        }
        return Ok(toast);
    }

    if let Ok(envelope) = serde_json::from_str::<IpcMessage>(text) {
        return match envelope {
            IpcMessage::Xml { app_name, xml } => {
                let mut toast = parse_toast_xml(&xml, max_xml_bytes)?;
                if !app_name.is_empty() {
                    toast.app_name = sanitize_text_field(&app_name, 64);
                }
                Ok(toast)
            }
            IpcMessage::Toast { mut toast } => {
                sanitize_structured_toast(&mut toast);
                Ok(*toast)
            }
        };
    }

    let mut toast: ToastNotification = serde_json::from_str(text)?;
    sanitize_structured_toast(&mut toast);
    Ok(toast)
}

fn sanitize_structured_toast(toast: &mut ToastNotification) {
    toast.app_name = sanitize_text_field(&toast.app_name, 64);
    toast.app_id = sanitize_text_field(&toast.app_id, 128);
    toast.texts = toast
        .texts
        .iter()
        .take(3)
        .map(|line| sanitize_text_field(line, 280))
        .filter(|line| !line.is_empty())
        .collect();
    toast.attribution = toast
        .attribution
        .as_deref()
        .map(|a| sanitize_text_field(a, 64))
        .filter(|a| !a.is_empty());
    if let Some(ref logo) = toast.app_logo_override {
        if crate::security::validate_local_image_path(&logo.path.to_string_lossy()).is_err() {
            toast.app_logo_override = None;
        }
    }
    if let Some(ref hero) = toast.hero_image {
        if crate::security::validate_local_image_path(&hero.path.to_string_lossy()).is_err() {
            toast.hero_image = None;
        }
    }
    if let Some(ref inline) = toast.inline_image {
        if crate::security::validate_local_image_path(&inline.path.to_string_lossy()).is_err() {
            toast.inline_image = None;
        }
    }
}

/// Start the Windows Named Pipe IPC server in a background thread.
#[cfg(windows)]
pub fn spawn_ipc_server(tx: Sender<ToastNotification>, max_xml_bytes: usize) {
    use std::ffi::c_void;
    use std::time::Duration;

    use tracing::{debug, warn};
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{ReadFile, PIPE_ACCESS_INBOUND};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    std::thread::Builder::new()
        .name("ipc-pipe-server".to_owned())
        .spawn(move || {
            let pipe_name = HSTRING::from(PIPE_NAME);
            loop {
                // SAFETY: Valid local-only inbound named pipe (`PIPE_REJECT_REMOTE_CLIENTS`).
                let handle = unsafe {
                    CreateNamedPipeW(
                        &pipe_name,
                        PIPE_ACCESS_INBOUND,
                        PIPE_TYPE_BYTE
                            | PIPE_READMODE_BYTE
                            | PIPE_WAIT
                            | PIPE_REJECT_REMOTE_CLIENTS,
                        PIPE_UNLIMITED_INSTANCES,
                        0,
                        MAX_IPC_BYTES as u32,
                        0,
                        None,
                    )
                };
                if handle == INVALID_HANDLE_VALUE {
                    warn!("failed to create IPC named pipe; retrying shortly");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }

                // SAFETY: Valid pipe handle created above.
                let connected = unsafe { ConnectNamedPipe(handle, None) };
                let ok = connected.is_ok()
                    || connected
                        .err()
                        .is_some_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult());

                if ok {
                    let mut data = Vec::with_capacity(2048);
                    let mut chunk = [0u8; 4096];
                    let mut overflowed = false;

                    loop {
                        let mut bytes_read = 0u32;
                        // SAFETY: Valid pipe handle and writable slice buffer.
                        let res = unsafe {
                            ReadFile(handle, Some(&mut chunk), Some(&mut bytes_read), None)
                        };
                        if res.is_err() || bytes_read == 0 {
                            break;
                        }
                        if data.len().saturating_add(bytes_read as usize) > MAX_IPC_BYTES {
                            overflowed = true;
                            break;
                        }
                        data.extend_from_slice(&chunk[..bytes_read as usize]);
                    }

                    if overflowed {
                        warn!("rejected oversized IPC pipe payload (> {MAX_IPC_BYTES} bytes)");
                    } else if !data.is_empty() {
                        match parse_ipc_payload(&data, max_xml_bytes) {
                            Ok(toast) => {
                                debug!(app = %toast.app_name, "received notification over IPC");
                                if tx.send(toast).is_err() {
                                    // SAFETY: Closing valid handle on receiver shutdown.
                                    unsafe {
                                        let _ = DisconnectNamedPipe(handle);
                                        let _ = CloseHandle(handle);
                                    }
                                    return;
                                }
                            }
                            Err(err) => warn!(error = %err, "rejected invalid IPC payload"),
                        }
                    }
                }

                // SAFETY: Valid pipe handle; clean up instance before next accept.
                let _unused_ptr: *const c_void = std::ptr::null();
                unsafe {
                    let _ = DisconnectNamedPipe(handle);
                    let _ = CloseHandle(handle);
                }
            }
        })
        .ok();
}

/// Send an [`IpcMessage`] to the running `custom-notification` daemon over the Named Pipe.
///
/// # Errors
/// Returns [`IpcError`] if serialization fails or the daemon pipe is not listening.
#[cfg(windows)]
pub fn send_to_daemon(message: &IpcMessage) -> Result<(), IpcError> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let payload = serde_json::to_vec(message)?;
    if payload.len() > MAX_IPC_BYTES {
        return Err(IpcError::PayloadTooLarge {
            actual: payload.len(),
        });
    }
    let mut pipe = OpenOptions::new().write(true).open(PIPE_NAME)?;
    pipe.write_all(&payload)?;
    pipe.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_ipc_payloads() {
        let huge = vec![b'a'; MAX_IPC_BYTES + 1];
        assert!(matches!(
            parse_ipc_payload(&huge, 64 * 1024),
            Err(IpcError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn parses_raw_xml_and_json_envelopes() {
        let xml = b"<toast><visual><binding><text>Hello</text><text>World</text></binding></visual></toast>";
        let t1 = parse_ipc_payload(xml, 64 * 1024).unwrap();
        assert_eq!(t1.texts, vec!["Hello", "World"]);

        let msg = IpcMessage::Toast {
            toast: Box::new(ToastNotification {
                app_name: "TestApp\u{202E}spoof".to_owned(),
                texts: vec!["Title".to_owned(), "Body".to_owned()],
                ..ToastNotification::default()
            }),
        };
        let encoded = serde_json::to_vec(&msg).unwrap();
        let t2 = parse_ipc_payload(&encoded, 64 * 1024).unwrap();
        assert_eq!(t2.app_name, "TestAppspoof");
        assert_eq!(t2.texts, vec!["Title", "Body"]);
    }
}
