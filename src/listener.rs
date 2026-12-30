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
use crate::toast::{default_local_image_search_dirs, parse_toast_xml, ToastNotification};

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
        ListenerSource::WinRt => {
            #[cfg(windows)]
            if !try_spawn_winrt_listener(
                tx,
                config.behavior.max_xml_bytes,
                config.behavior.max_image_bytes,
            ) {
                warn!("WinRT UserNotificationListener unavailable (app is unpackaged)");
            }
        }
        ListenerSource::Auto => {
            #[cfg(windows)]
            {
                if try_spawn_winrt_listener(
                    tx.clone(),
                    config.behavior.max_xml_bytes,
                    config.behavior.max_image_bytes,
                ) {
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
    let max_image_bytes = config.behavior.max_image_bytes;

    let _ = std::thread::Builder::new()
        .name("wpn-db-watcher".to_owned())
        .spawn(move || {
            let mut last_id = query_max_notification_id(&db_path).unwrap_or(0);
            let mut last_stamp = file_change_stamp(&db_path);
            let mut idle_ticks: u8 = 0;
            info!(
                db = %db_path.display(),
                initial_max_id = last_id,
                "watching Windows notification database"
            );

            loop {
                std::thread::sleep(poll_interval);
                let current_stamp = file_change_stamp(&db_path);
                let stamp_changed = current_stamp != last_stamp;
                if stamp_changed {
                    last_stamp = current_stamp;
                    idle_ticks = 0;
                } else {
                    // On Windows NTFS, WpnUserService keeps wpndatabase.db-wal open and writes
                    // frames in-place, which can leave directory metadata unchanged for several
                    // seconds. Periodically probe MAX(Id) directly so browser `.tmp` icons are
                    // captured well before Chromium's 6-second cleanup timer deletes them.
                    idle_ticks = idle_ticks.saturating_add(1);
                    if idle_ticks < 3 {
                        continue;
                    }
                    idle_ticks = 0;
                    match query_max_notification_id(&db_path) {
                        Ok(current_max) if current_max > last_id => {}
                        _ => continue,
                    }
                }

                match fetch_new_wpn_toasts_with_image_limit(
                    &db_path,
                    last_id,
                    max_xml_bytes,
                    max_image_bytes,
                ) {
                    Ok((new_max, toasts)) => {
                        if new_max > last_id {
                            last_id = new_max;
                        }
                        for toast in toasts {
                            debug!(
                                id = toast.id,
                                app = %toast.app_name,
                                has_icon_bytes = toast.effective_icon_bytes().is_some(),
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
    fetch_new_wpn_toasts_with_image_limit(path, since_id, max_xml_bytes, 4 * 1024 * 1024)
}

fn fetch_new_wpn_toasts_with_image_limit(
    path: &Path,
    since_id: i64,
    max_xml_bytes: usize,
    max_image_bytes: usize,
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
        if let Some(toast) = build_toast_from_wpn_row(
            id,
            payload.as_deref(),
            tag,
            group,
            primary_id,
            display_name,
            icon_uri,
            max_xml_bytes,
            max_image_bytes,
        ) {
            results.push(toast);
        }
    }

    Ok((max_id, results))
}

#[cfg(windows)]
fn fetch_wpn_toast_by_id(
    path: &Path,
    id: i64,
    max_xml_bytes: usize,
    max_image_bytes: usize,
) -> Option<ToastNotification> {
    let conn = open_wpn_readonly(path).ok()?;
    let mut stmt = conn
        .prepare(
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
            WHERE n.Id = ?1
            LIMIT 1
            "#,
        )
        .ok()?;

    let (row_id, payload, tag, group, primary_id, display_name, icon_uri) = stmt
        .query_row([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<Vec<u8>>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .ok()?;

    build_toast_from_wpn_row(
        row_id,
        payload.as_deref(),
        tag,
        group,
        primary_id,
        display_name,
        icon_uri,
        max_xml_bytes,
        max_image_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_toast_from_wpn_row(
    id: i64,
    payload: Option<&[u8]>,
    tag: Option<String>,
    group: Option<String>,
    primary_id: Option<String>,
    display_name: Option<String>,
    icon_uri: Option<String>,
    max_xml_bytes: usize,
    max_image_bytes: usize,
) -> Option<ToastNotification> {
    let raw_bytes = payload?;
    let xml_str = std::str::from_utf8(raw_bytes).ok()?;
    let mut toast = parse_toast_xml(xml_str, max_xml_bytes).ok()?;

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

    // Eagerly snapshot local image files (especially Chromium/Vivaldi `Notification Resources\*.tmp`)
    // before the browser's short cleanup timer deletes them.
    toast.snapshot_local_images(max_image_bytes);

    // If a browser website notification has no icon (or its `.tmp` file was already deleted),
    // fall back to the website's cached favicon in the browser's local `Favicons` SQLite DB.
    if toast.effective_icon_bytes().is_none() {
        if let Some(favicon_bytes) = resolve_browser_website_favicon(&toast, max_image_bytes) {
            toast.app_icon_bytes = Some(favicon_bytes);
        }
    }

    // If Text2/Text3 references a local image filename (e.g. `Uploaded foo.png`), embed it.
    toast.resolve_embedded_text_image(&default_local_image_search_dirs(), max_image_bytes);

    (!toast.texts.is_empty()).then_some(toast)
}

type FileStamp = (
    Option<SystemTime>,
    u64,
    Option<SystemTime>,
    u64,
    Option<SystemTime>,
    u64,
);

fn file_change_stamp(db_path: &Path) -> FileStamp {
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    let db_meta = fs::metadata(db_path).ok();
    let wal_meta = fs::metadata(&wal_path).ok();
    let shm_meta = fs::metadata(&shm_path).ok();
    (
        db_meta.as_ref().and_then(|m| m.modified().ok()),
        db_meta.as_ref().map_or(0, fs::Metadata::len),
        wal_meta.as_ref().and_then(|m| m.modified().ok()),
        wal_meta.as_ref().map_or(0, fs::Metadata::len),
        shm_meta.as_ref().and_then(|m| m.modified().ok()),
        shm_meta.as_ref().map_or(0, fs::Metadata::len),
    )
}

/// Extract `(profile_dir, website_origin_or_host)` from a Chromium-family notification's
/// `launch` payload (e.g. `0|1|Default|Vivaldi.XYZ|0|https://www.bennish.net/|...`) or
/// `<text placement="attribution">` domain.
fn extract_website_origin_and_profile(toast: &ToastNotification) -> Option<(String, String)> {
    let mut profile = "Default".to_owned();
    let mut origin: Option<String> = None;

    if let Some(ref launch) = toast.launch {
        let parts: Vec<&str> = launch.split('|').collect();
        if parts.len() >= 6 {
            let candidate_profile = parts[2].trim();
            if !candidate_profile.is_empty()
                && !candidate_profile.contains(['\\', '/', ':', '.'])
                && candidate_profile.len() <= 64
            {
                candidate_profile.clone_into(&mut profile);
            }
            for part in &parts[3..] {
                let p = part.trim();
                if p.starts_with("https://") || p.starts_with("http://") {
                    origin = Some(p.trim_end_matches('/').to_owned());
                    break;
                }
            }
        } else if launch.starts_with("https://") || launch.starts_with("http://") {
            origin = Some(launch.trim_end_matches('/').to_owned());
        }
    }

    if origin.is_none() {
        if let Some(ref attr) = toast.attribution {
            let host = attr.trim().trim_start_matches("via ").trim();
            if !host.is_empty()
                && host.contains('.')
                && !host.contains([' ', '/', '\\', ':'])
                && host.len() <= 253
            {
                origin = Some(host.to_owned());
            }
        }
    }

    origin.map(|o| (profile, o))
}

fn chromium_user_data_dir_for_aumid(aumid: &str) -> Option<PathBuf> {
    let local_app_data = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let lower = aumid.to_ascii_lowercase();
    let rel: &[&str] = if lower.contains("vivaldi") {
        &["Vivaldi", "User Data"]
    } else if lower.contains("chrome") {
        &["Google", "Chrome", "User Data"]
    } else if lower.contains("msedge") || lower.contains("microsoftedge") {
        &["Microsoft", "Edge", "User Data"]
    } else if lower.contains("brave") {
        &["BraveSoftware", "Brave-Browser", "User Data"]
    } else if lower.contains("opera") {
        &["Opera Software", "Opera Stable"]
    } else {
        return None;
    };

    let mut path = local_app_data;
    for seg in rel {
        path.push(seg);
    }
    path.is_dir().then_some(path)
}

fn resolve_browser_website_favicon(
    toast: &ToastNotification,
    max_image_bytes: usize,
) -> Option<Vec<u8>> {
    let (profile, origin_or_host) = extract_website_origin_and_profile(toast)?;

    // Also try deriving User Data dir directly from an existing appLogoOverride path
    // (e.g. `<User Data>\Notification Resources\<guid>.tmp`), which works for custom browser
    // channels (Beta/Dev/Canary/Snapshot) even if AUMID naming varies.
    let mut user_data_dirs: Vec<PathBuf> = Vec::new();
    if let Some(ref logo) = toast.app_logo_override {
        if let Some(parent) = logo.path.parent() {
            if parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("Notification Resources"))
            {
                if let Some(ud) = parent.parent() {
                    user_data_dirs.push(ud.to_path_buf());
                }
            }
        }
    }
    if let Some(ud) = chromium_user_data_dir_for_aumid(&toast.app_id) {
        if !user_data_dirs.contains(&ud) {
            user_data_dirs.push(ud);
        }
    }

    for ud in user_data_dirs {
        let favicons_db = ud.join(&profile).join("Favicons");
        if favicons_db.is_file() {
            if let Some(bytes) =
                lookup_browser_favicon_in_db(&favicons_db, &origin_or_host, max_image_bytes)
            {
                return Some(bytes);
            }
        }
    }
    None
}

/// Query a Chromium-schema `Favicons` `SQLite` database (read-only) for the largest cached
/// favicon bitmap matching `origin_or_host` (e.g. `https://www.bennish.net` or `www.bennish.net`).
pub(crate) fn lookup_browser_favicon_in_db(
    db_path: &Path,
    origin_or_host: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let mut patterns: Vec<String> = Vec::new();
    let trimmed = origin_or_host.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        patterns.push(format!("{trimmed}/%"));
        patterns.push(format!("{trimmed}%"));
    } else {
        patterns.push(format!("https://{trimmed}/%"));
        patterns.push(format!("http://{trimmed}/%"));
        patterns.push(format!("https://{trimmed}%"));
    }

    if let Ok(conn) = open_wpn_readonly(db_path) {
        if let Ok(found) = query_favicon_from_conn(&conn, &patterns, max_bytes) {
            return found;
        }
    }
    // If the running browser holds a SQLite lock on `Favicons`, retry with `immutable=1`
    // so read-only queries succeed without contending with the browser's write lock.
    let conn = open_favicon_db_immutable(db_path).ok()?;
    query_favicon_from_conn(&conn, &patterns, max_bytes)
        .ok()
        .flatten()
}

fn query_favicon_from_conn(
    conn: &Connection,
    patterns: &[String],
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT b.image_data \
         FROM icon_mapping m \
         JOIN favicon_bitmaps b ON m.icon_id = b.icon_id \
         WHERE m.page_url LIKE ?1 AND b.image_data IS NOT NULL \
         ORDER BY b.width DESC, length(b.image_data) DESC \
         LIMIT 1",
    )?;

    for pattern in patterns {
        match stmt.query_row([pattern], |row| row.get::<_, Vec<u8>>(0)) {
            Ok(bytes) if !bytes.is_empty() && bytes.len() <= max_bytes => return Ok(Some(bytes)),
            Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

fn open_favicon_db_immutable(path: &Path) -> Result<Connection, rusqlite::Error> {
    let path_str = path.to_string_lossy().replace('\\', "/");
    let uri = format!("file:{path_str}?mode=ro&immutable=1");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(uri, flags)?;
    let _ = conn.pragma_update(None, "query_only", "ON");
    Ok(conn)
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
    let segments: Vec<&str> = without_exe
        .split('.')
        .filter(|seg| !seg.is_empty())
        .collect();
    let chosen = segments
        .iter()
        .rev()
        .find(|seg| !is_opaque_aumid_hash(seg))
        .or_else(|| segments.last())
        .copied()
        .unwrap_or(without_exe);
    if chosen.is_empty() {
        "Windows".to_owned()
    } else {
        chosen.to_owned()
    }
}

fn is_opaque_aumid_hash(seg: &str) -> bool {
    seg.len() >= 16
        && seg
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && seg.bytes().any(|b| b.is_ascii_digit())
}

#[cfg(windows)]
fn try_spawn_winrt_listener(
    tx: Sender<ToastNotification>,
    max_xml_bytes: usize,
    max_image_bytes: usize,
) -> bool {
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

    let wpn_db_path = default_wpn_db_path();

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
                            let app_id = notif
                                .AppInfo()
                                .and_then(|info| info.AppUserModelId())
                                .map_or_else(|_| String::new(), |s| s.to_string_lossy());
                            let app_name = notif
                                .AppInfo()
                                .and_then(|info| info.DisplayInfo())
                                .and_then(|d| d.DisplayName())
                                .map_or_else(|_| String::new(), |s| s.to_string_lossy());

                            // Hydrate the complete Toast XML (appLogoOverride, hero/inline images,
                            // attribution, actions, inputs, and eager `.tmp` snapshotting) from
                            // `wpndatabase.db` using the matching notification `Id`.
                            let hydrated = wpn_db_path.as_deref().and_then(|db| {
                                fetch_wpn_toast_by_id(
                                    db,
                                    i64::from(id),
                                    max_xml_bytes,
                                    max_image_bytes,
                                )
                                .or_else(|| {
                                    std::thread::sleep(Duration::from_millis(25));
                                    fetch_wpn_toast_by_id(
                                        db,
                                        i64::from(id),
                                        max_xml_bytes,
                                        max_image_bytes,
                                    )
                                })
                            });

                            if let Some(mut toast) = hydrated {
                                let clean_name = sanitize_text_field(&app_name, 64);
                                if !clean_name.is_empty() {
                                    toast.app_name = clean_name;
                                }
                                if toast.app_id.is_empty() && !app_id.is_empty() {
                                    toast.app_id = sanitize_text_field(&app_id, 128);
                                }
                                if tx.send(toast).is_err() {
                                    return;
                                }
                                continue;
                            }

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
                                let clean_name = sanitize_text_field(&app_name, 64);
                                let mut toast = ToastNotification {
                                    id: u64::from(id),
                                    app_id: sanitize_text_field(&app_id, 128),
                                    app_name: if clean_name.is_empty() {
                                        prettify_aumid(&app_id)
                                    } else {
                                        clean_name
                                    },
                                    texts,
                                    ..ToastNotification::default()
                                };
                                toast.resolve_embedded_text_image(
                                    &default_local_image_search_dirs(),
                                    max_image_bytes,
                                );
                                if tx.send(toast).is_err() {
                                    return;
                                }
                            }
                        }
                        initialized = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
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
        assert_eq!(
            prettify_aumid("Vivaldi.YAR52RZ5KFIFIIYNXFIE77LHFY"),
            "Vivaldi"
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

    #[test]
    fn extracts_website_origin_and_looks_up_browser_favicon() {
        let dir = tempfile::tempdir().unwrap();
        let user_data = dir.path().join("User Data");
        let notif_dir = user_data.join("Notification Resources");
        let profile_dir = user_data.join("Default");
        fs::create_dir_all(&notif_dir).unwrap();
        fs::create_dir_all(&profile_dir).unwrap();

        // Create a real PNG image in memory for the mock Favicons DB
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(32, 32, image::Rgba([20, 140, 240, 255]));
        img.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();

        let favicons_db = profile_dir.join("Favicons");
        {
            let conn = Connection::open(&favicons_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE icon_mapping (id INTEGER PRIMARY KEY, page_url TEXT, icon_id INTEGER);
                 CREATE TABLE favicon_bitmaps (id INTEGER PRIMARY KEY, icon_id INTEGER, image_data BLOB, width INTEGER, height INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO icon_mapping VALUES (1, 'https://www.bennish.net/web-notifications.html', 7)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO favicon_bitmaps VALUES (1, 7, ?1, 32, 32)",
                [&png_bytes],
            )
            .unwrap();
        }

        // Simulate a Vivaldi website notification whose `.tmp` icon file was already deleted.
        let deleted_tmp = notif_dir.join("gone-icon.tmp");
        let xml = format!(
            r#"<toast launch="0|1|Default|Vivaldi.YAR52RZ5KFIFIIYNXFIE77LHFY|0|https://www.bennish.net/|n#https://www.bennish.net#4">
                <visual><binding template="ToastGeneric">
                    <text>Notification #4</text>
                    <text>Body</text>
                    <text placement="attribution">www.bennish.net</text>
                    <image placement="appLogoOverride" src="{}" hint-crop="none"/>
                </binding></visual>
            </toast>"#,
            deleted_tmp.display()
        );
        let toast = parse_toast_xml(&xml, 64 * 1024).unwrap();
        assert_eq!(
            extract_website_origin_and_profile(&toast),
            Some(("Default".to_owned(), "https://www.bennish.net".to_owned()))
        );

        let found = resolve_browser_website_favicon(&toast, 1024 * 1024).unwrap();
        assert_eq!(found, png_bytes);
    }
}
