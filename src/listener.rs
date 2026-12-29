//! Windows 10 & 11 system notification listeners.
//!
//! Supports two native Windows ingestion backends:
//! 1. **WPN Database Watcher (`wpndatabase.db`)**: Works immediately on every
//!    unpackaged Windows 10 & 11 installation with zero admin privileges or MSIX
//!    packaging by reading `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db`
//!    in strict read-only mode whenever its WAL file updates.
//! 2. **`WinRT` `UserNotificationListener`**: Used automatically when running
//!    inside a packaged / sparse-packaged identity with user notification access.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OpenFlags};
use tracing::{debug, info, warn};

use crate::config::{Config, ListenerSource};
use crate::security::{sanitize_text_field, validate_local_image_path};
use crate::toast::{parse_toast_xml, ToastNotification};

/// Default location of the Windows Push Notifications database.
#[must_use]
pub fn default_wpn_db_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| {
        PathBuf::from(base)
            .join("Microsoft")
            .join("Windows")
            .join("Notifications")
            .join("wpndatabase.db")
    })
}

/// Start the configured Windows notification listener backend(s) in background threads.
pub fn spawn_listeners(config: &Config, tx: Sender<ToastNotification>) {
    // Always expose local Named Pipe IPC for CLI/script notifications.
    #[cfg(windows)]
    crate::ipc::spawn_ipc_server(tx.clone(), config.behavior.max_xml_bytes);

    match config.behavior.source {
        ListenerSource::IpcOnly => {
            info!("notification source set to ipc-only");
        }
        ListenerSource::WpnDb => {
            spawn_wpn_db_watcher(config, tx);
        }
        ListenerSource::WinRt =>
        {
            #[cfg(windows)]
            if !try_spawn_winrt_listener(tx) {
                warn!("WinRT UserNotificationListener unavailable (app is unpackaged)");
            }
        }
        ListenerSource::Auto => {
            #[cfg(windows)]
            {
                if try_spawn_winrt_listener(tx.clone()) {
                    info!("using WinRT UserNotificationListener backend");
                    return;
                }
            }
            info!("using Windows WPN database watcher backend");
            spawn_wpn_db_watcher(config, tx);
        }
    }
}

fn spawn_wpn_db_watcher(config: &Config, tx: Sender<ToastNotification>) {
    let Some(db_path) = default_wpn_db_path() else {
        warn!("LOCALAPPDATA is unset; cannot watch Windows WPN notification database");
        return;
    };
    let poll_interval = Duration::from_millis(config.behavior.wpn_poll_interval_ms);
    let max_xml_bytes = config.behavior.max_xml_bytes;

    let _ = std::thread::Builder::new()
        .name("wpn-db-watcher".to_owned())
        .spawn(move || {
            let mut last_id = query_max_notification_id(&db_path).unwrap_or(0);
            let mut last_stamp = file_change_stamp(&db_path);
            info!(
                db = %db_path.display(),
                initial_max_id = last_id,
                "watching Windows notification database"
            );

            loop {
                std::thread::sleep(poll_interval);
                let current_stamp = file_change_stamp(&db_path);
                if current_stamp == last_stamp {
                    continue;
                }
                last_stamp = current_stamp;

                match fetch_new_wpn_toasts(&db_path, last_id, max_xml_bytes) {
                    Ok((new_max, toasts)) => {
                        if new_max > last_id {
                            last_id = new_max;
                        }
                        for toast in toasts {
                            debug!(
                                id = toast.id,
                                app = %toast.app_name,
                                "captured Windows toast notification"
                            );
                            if tx.send(toast).is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "transient error reading wpndatabase.db");
                    }
                }
            }
        });
}

fn open_wpn_readonly(path: &Path) -> Result<Connection, rusqlite::Error> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_millis(250))?;
    let _ = conn.pragma_update(None, "query_only", "ON");
    Ok(conn)
}

fn query_max_notification_id(path: &Path) -> Result<i64, rusqlite::Error> {
    let conn = open_wpn_readonly(path)?;
    conn.query_row("SELECT COALESCE(MAX(Id), 0) FROM Notification", [], |row| {
        row.get(0)
    })
}

/// Query new Windows toast notifications with `Id > since_id` from a WPN `SQLite` database.
///
/// # Errors
/// Returns [`rusqlite::Error`] if opening or querying the database fails.
pub fn fetch_new_wpn_toasts(
    path: &Path,
    since_id: i64,
    max_xml_bytes: usize,
) -> Result<(i64, Vec<ToastNotification>), rusqlite::Error> {
    let conn = open_wpn_readonly(path)?;
    let mut stmt = conn.prepare(
        r#"
        SELECT
            n.Id,
            n.Payload,
            n.Tag,
            n."Group",
            h.PrimaryId,
            (SELECT a.AssetValue FROM HandlerAssets a
             WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'DisplayName' LIMIT 1),
            (SELECT a.AssetValue FROM HandlerAssets a
             WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'IconUri' LIMIT 1)
        FROM Notification n
        LEFT JOIN NotificationHandler h ON n.HandlerId = h.RecordId
        WHERE n.Id > ?1 AND LOWER(COALESCE(n.Type, '')) = 'toast'
        ORDER BY n.Id ASC
        LIMIT 32
        "#,
    )?;

    let mut max_id = since_id;
    let mut results = Vec::new();

    let rows = stmt.query_map([since_id], |row| {
        let id: i64 = row.get(0)?;
        let payload: Option<Vec<u8>> = row.get(1)?;
        let tag: Option<String> = row.get(2)?;
        let group: Option<String> = row.get(3)?;
        let primary_id: Option<String> = row.get(4)?;
        let display_name: Option<String> = row.get(5)?;
        let icon_uri: Option<String> = row.get(6)?;
        Ok((id, payload, tag, group, primary_id, display_name, icon_uri))
    })?;

    for row_res in rows {
        let Ok((id, payload, tag, group, primary_id, display_name, icon_uri)) = row_res else {
            continue;
        };
        if id > max_id {
            max_id = id;
        }
        let Some(raw_bytes) = payload else {
            continue;
        };
        let Ok(xml_str) = std::str::from_utf8(&raw_bytes) else {
            continue;
        };
        let Ok(mut toast) = parse_toast_xml(xml_str, max_xml_bytes) else {
            continue;
        };

        toast.id = id.max(0) as u64;
        toast.tag = tag;
        toast.group = group;
        let aumid = primary_id.unwrap_or_default();
        toast.app_name = display_name
            .filter(|n| !n.trim().is_empty())
            .map_or_else(|| prettify_aumid(&aumid), |n| sanitize_text_field(&n, 64));
        toast.app_id = sanitize_text_field(&aumid, 128);

        if let Some(uri) = icon_uri {
            if let Ok(icon_path) = validate_local_image_path(&uri) {
                toast.app_icon_path = Some(icon_path);
            }
        }

        if !toast.texts.is_empty() {
            results.push(toast);
        }
    }

    Ok((max_id, results))
}

fn file_change_stamp(db_path: &Path) -> (Option<SystemTime>, u64, Option<SystemTime>, u64) {
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let db_meta = fs::metadata(db_path).ok();
    let wal_meta = fs::metadata(&wal_path).ok();
    (
        db_meta.as_ref().and_then(|m| m.modified().ok()),
        db_meta.as_ref().map_or(0, fs::Metadata::len),
        wal_meta.as_ref().and_then(|m| m.modified().ok()),
        wal_meta.as_ref().map_or(0, fs::Metadata::len),
    )
}

/// Convert a Windows AUMID (e.g. `Microsoft.Windows.Explorer` or `Discord!App`)
/// into a clean short display name.
#[must_use]
pub fn prettify_aumid(aumid: &str) -> String {
    let cleaned = sanitize_text_field(aumid, 128);
    if cleaned.is_empty() {
        return "Windows".to_owned();
    }
    let before_bang = cleaned.split('!').next().unwrap_or(&cleaned);
    let path_tail = before_bang
        .rsplit(['\\', '/'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(before_bang);
    let without_exe = path_tail
        .strip_suffix(".exe")
        .or_else(|| path_tail.strip_suffix(".EXE"))
        .unwrap_or(path_tail);
    let last_segment = without_exe
        .rsplit('.')
        .find(|seg| !seg.is_empty())
        .unwrap_or(without_exe);
    if last_segment.is_empty() {
        "Windows".to_owned()
    } else {
        last_segment.to_owned()
    }
}

#[cfg(windows)]
fn try_spawn_winrt_listener(tx: Sender<ToastNotification>) -> bool {
    use std::collections::HashSet;

    use windows::UI::Notifications::Management::{
        UserNotificationListener, UserNotificationListenerAccessStatus,
    };
    use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};

    let Ok(listener) = UserNotificationListener::Current() else {
        return false;
    };
    let Ok(access_op) = listener.RequestAccessAsync() else {
        return false;
    };
    let Ok(status) = access_op.get() else {
        return false;
    };
    if status != UserNotificationListenerAccessStatus::Allowed {
        return false;
    }

    let _ = std::thread::Builder::new()
        .name("winrt-toast-listener".to_owned())
        .spawn(move || {
            let mut seen_ids: HashSet<u32> = HashSet::new();
            let mut initialized = false;

            loop {
                if let Ok(op) = listener.GetNotificationsAsync(NotificationKinds::Toast) {
                    if let Ok(list) = op.get() {
                        for notif in list {
                            let Ok(id) = notif.Id() else { continue };
                            if !seen_ids.insert(id) {
                                continue;
                            }
                            if !initialized {
                                continue;
                            }
                            let app_name = notif
                                .AppInfo()
                                .and_then(|info| info.DisplayInfo())
                                .and_then(|d| d.DisplayName())
                                .map_or_else(|_| "Windows".to_owned(), |s| s.to_string_lossy());

                            let mut texts = Vec::new();
                            if let Ok(n) = notif.Notification() {
                                if let Ok(visual) = n.Visual() {
                                    if let Ok(template) = KnownNotificationBindings::ToastGeneric()
                                    {
                                        if let Ok(binding) = visual.GetBinding(&template) {
                                            if let Ok(elems) = binding.GetTextElements() {
                                                for el in elems {
                                                    if let Ok(txt) = el.Text() {
                                                        let clean = sanitize_text_field(
                                                            &txt.to_string_lossy(),
                                                            280,
                                                        );
                                                        if !clean.is_empty() && texts.len() < 3 {
                                                            texts.push(clean);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            if !texts.is_empty() {
                                let toast = ToastNotification {
                                    id: u64::from(id),
                                    app_name: sanitize_text_field(&app_name, 64),
                                    texts,
                                    ..ToastNotification::default()
                                };
                                if tx.send(toast).is_err() {
                                    return;
                                }
                            }
                        }
                        initialized = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(400));
            }
        });

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prettifies_windows_aumids() {
        assert_eq!(prettify_aumid("Microsoft.Windows.Explorer"), "Explorer");
        assert_eq!(prettify_aumid(r"C:\Apps\Discord\Discord.exe"), "Discord");
        assert_eq!(
            prettify_aumid("com.squirrel.Discord.Discord!App"),
            "Discord"
        );
        assert_eq!(prettify_aumid(""), "Windows");
    }

    #[test]
    fn reads_toast_rows_from_mock_wpn_database() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wpndatabase.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE NotificationHandler (RecordId INTEGER PRIMARY KEY, PrimaryId TEXT);
                CREATE TABLE HandlerAssets (HandlerId INTEGER, AssetKey TEXT, AssetValue TEXT);
                CREATE TABLE Notification (
                    Id INTEGER PRIMARY KEY,
                    HandlerId INTEGER,
                    Type TEXT,
                    Payload BLOB,
                    Tag TEXT,
                    "Group" TEXT
                );
                INSERT INTO NotificationHandler VALUES (1, 'com.discord.app');
                INSERT INTO HandlerAssets VALUES (1, 'DisplayName', 'Discord');
                INSERT INTO Notification VALUES (
                    10, 1, 'toast',
                    CAST('<toast><visual><binding><text>Alice</text><text>Hey there!</text><text placement="attribution">#general</text></binding></visual></toast>' AS BLOB),
                    't1', 'g1'
                );
                "#,
            )
            .unwrap();
        }

        let (max_id, toasts) = fetch_new_wpn_toasts(&db_path, 0, 64 * 1024).unwrap();
        assert_eq!(max_id, 10);
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].app_name, "Discord");
        assert_eq!(toasts[0].texts, vec!["Alice", "Hey there!"]);
        assert_eq!(toasts[0].attribution.as_deref(), Some("#general"));
    }
}
