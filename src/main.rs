//! CLI and daemon entrypoint for `custom-notification`.
//!
//! Commands:
//! - `daemon [--config <path>]`: Run the Windows 10/11 notification replacement daemon.
//! - `demo [--config <path>] [--save-previews <dir>]`: Showcase all toast UI variants.
//! - `send [flags]`: Send a custom notification via IPC (or render standalone if daemon is offline).
//! - `init-config [--config <path>]`: Generate default `config.toml`.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;

use custom_notification::config::Config;
use custom_notification::font::FontEngine;
use custom_notification::ipc::{send_to_daemon, IpcMessage};
use custom_notification::listener::spawn_listeners;
use custom_notification::render::{render_toast, PreparedAssets, ToastUiState};
use custom_notification::security::{sanitize_text_field, validate_local_image_path};
use custom_notification::suppress::NativeToastSuppressor;
use custom_notification::toast::{
    ActivationType, ImageCrop, SelectionOption, ToastAction, ToastDuration, ToastImage, ToastInput,
    ToastNotification,
};
use custom_notification::window::ToastManager;
use image::{Rgba, RgbaImage};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if !args.is_empty() {
        attach_parent_console_if_present();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    match run_cli(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            error!("{msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn attach_parent_console_if_present() {
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    // SAFETY: Attaches to an existing parent terminal when invoked with CLI flags;
    // never allocates a new console window when launched from Explorer or startup.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console_if_present() {}

fn run_cli(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("custom-notification {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let (cmd, rest) = match args.first().map(String::as_str) {
        None => ("daemon", &[][..]),
        Some(first) if first.starts_with('-') => ("daemon", args),
        Some(first) => (first, &args[1..]),
    };

    let config_path =
        find_flag_value(rest, "--config").map_or_else(Config::default_path, PathBuf::from);

    match cmd {
        "daemon" => run_daemon(&config_path),
        "demo" => {
            let save_dir = find_flag_value(rest, "--save-previews").map(PathBuf::from);
            run_demo(&config_path, save_dir.as_deref())
        }
        "send" => run_send(&config_path, rest),
        "init-config" => run_init_config(&config_path),
        other => Err(format!(
            "unknown command '{other}'. Run with --help for usage."
        )),
    }
}

fn run_init_config(path: &Path) -> Result<(), String> {
    let cfg = Config::load_or_create(path).map_err(|e| format!("failed to init config: {e}"))?;
    println!("Config ready at: {}", path.display());
    println!(
        "Anchor: {:?}, Width: {}px, Font: {}",
        cfg.position.anchor, cfg.position.width, cfg.font.family
    );
    Ok(())
}

fn run_daemon(config_path: &Path) -> Result<(), String> {
    let config =
        Config::load_or_create(config_path).map_err(|e| format!("failed to load config: {e}"))?;
    info!(config = %config_path.display(), "starting custom-notification daemon");

    if !config.behavior.suppress_native_toast {
        warn!(
            "config.behavior.suppress_native_toast is false, but continuous daemon mode \
             enforces native Windows notification suppression"
        );
    }
    let _suppressor = NativeToastSuppressor::start()
        .map_err(|e| format!("failed to start native Windows notification suppression: {e}"))?;

    let (tx, rx) = mpsc::channel::<ToastNotification>();
    spawn_listeners(&config, tx);

    let mut manager =
        ToastManager::new(config).map_err(|e| format!("failed to initialize windowing: {e}"))?;
    manager
        .run(Some(&rx), false)
        .map_err(|e| format!("daemon loop error: {e}"))
}

fn run_demo(config_path: &Path, save_dir: Option<&Path>) -> Result<(), String> {
    let config =
        Config::load_or_create(config_path).map_err(|e| format!("failed to load config: {e}"))?;
    let variants = build_demo_variants(&config);

    if let Some(dir) = save_dir {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create preview dir: {e}"))?;
        let mut font =
            FontEngine::load(&config.font).map_err(|e| format!("failed to load font: {e}"))?;
        for (name, toast, assets, expand_selection) in &variants {
            let mut ui = ToastUiState::from_toast(toast);
            if *expand_selection {
                ui.expanded_selection = Some(1);
            }
            if let Some((pixmap, _)) = render_toast(toast, assets, &ui, &config, &mut font) {
                let out_path = dir.join(format!("{name}.png"));
                pixmap
                    .save_png(&out_path)
                    .map_err(|e| format!("failed to save {}: {e}", out_path.display()))?;
                info!(path = %out_path.display(), "saved toast preview");
            }
        }
        return Ok(());
    }

    let mut manager =
        ToastManager::new(config).map_err(|e| format!("failed to initialize windowing: {e}"))?;
    for (_, toast, assets, _) in variants {
        manager.push_with_assets(toast, assets);
    }
    manager
        .run(None, true)
        .map_err(|e| format!("demo loop error: {e}"))
}

fn run_send(config_path: &Path, args: &[String]) -> Result<(), String> {
    let config =
        Config::load_or_create(config_path).map_err(|e| format!("failed to load config: {e}"))?;

    let message = find_flag_value(args, "--xml").map_or_else(
        || {
            let app_name =
                find_flag_value(args, "--app").unwrap_or_else(|| "CustomNotify".to_owned());
            let mut texts = Vec::new();
            if let Some(t1) = find_flag_value(args, "--title") {
                texts.push(sanitize_text_field(&t1, 280));
            }
            if let Some(t2) = find_flag_value(args, "--body") {
                texts.push(sanitize_text_field(&t2, 280));
            }
            if let Some(t3) = find_flag_value(args, "--body2") {
                texts.push(sanitize_text_field(&t3, 280));
            }
            if texts.is_empty() {
                texts.push("Custom Notification".to_owned());
                texts.push("Windows 10/11 native toast replacement.".to_owned());
            }

            let app_logo_override = find_flag_value(args, "--icon")
                .and_then(|raw| validate_local_image_path(&raw).ok())
                .map(|path| ToastImage {
                    path,
                    crop: ImageCrop::Circle,
                    alt: String::new(),
                    bytes: None,
                });
            let hero_image = find_flag_value(args, "--hero")
                .and_then(|raw| validate_local_image_path(&raw).ok())
                .map(|path| ToastImage {
                    path,
                    crop: ImageCrop::None,
                    alt: String::new(),
                    bytes: None,
                });
            let inline_image = find_flag_value(args, "--inline")
                .and_then(|raw| validate_local_image_path(&raw).ok())
                .map(|path| ToastImage {
                    path,
                    crop: ImageCrop::None,
                    alt: String::new(),
                    bytes: None,
                });

            let toast = ToastNotification {
                app_name: sanitize_text_field(&app_name, 64),
                texts,
                attribution: find_flag_value(args, "--attribution")
                    .map(|a| sanitize_text_field(&a, 64)),
                app_logo_override,
                hero_image,
                inline_image,
                ..ToastNotification::default()
            };
            IpcMessage::Toast {
                toast: Box::new(toast),
            }
        },
        |xml| {
            let app_name = find_flag_value(args, "--app").unwrap_or_default();
            IpcMessage::Xml { app_name, xml }
        },
    );

    match send_to_daemon(&message) {
        Ok(()) => {
            info!("notification dispatched to running daemon");
            Ok(())
        }
        Err(err) => {
            warn!(error = %err, "daemon not reachable; rendering standalone toast");
            let toast = match message {
                IpcMessage::Toast { toast } => *toast,
                IpcMessage::Xml { app_name, xml } => {
                    let mut parsed = custom_notification::toast::parse_toast_xml(
                        &xml,
                        config.behavior.max_xml_bytes,
                    )
                    .map_err(|e| format!("invalid XML: {e}"))?;
                    if !app_name.is_empty() {
                        parsed.app_name = app_name;
                    }
                    parsed
                }
            };
            let mut manager = ToastManager::new(config)
                .map_err(|e| format!("failed to initialize windowing: {e}"))?;
            manager.push(toast);
            manager
                .run(None, true)
                .map_err(|e| format!("standalone render error: {e}"))
        }
    }
}

fn build_demo_variants(
    config: &Config,
) -> Vec<(&'static str, ToastNotification, PreparedAssets, bool)> {
    let crimson_avatar = make_crimson_demo_icon(64);
    let blue_banner = make_windows_blue_demo_banner(config.position.width, 160);

    // 1. Full interactive toast (matches mockup 0)
    let interactive = ToastNotification {
        app_name: "app_name".to_owned(),
        texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
        attribution: Some("#attribution".to_owned()),
        duration: ToastDuration::Long,
        inputs: vec![
            ToastInput::Text {
                id: "reply".to_owned(),
                title: String::new(),
                placeholder: "input[type=\"text\"]".to_owned(),
                value: String::new(),
            },
            ToastInput::Selection {
                id: "select".to_owned(),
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
                arguments: "action=1".to_owned(),
                activation_type: ActivationType::Foreground,
                input_id: None,
            },
            ToastAction {
                content: "button[1]".to_owned(),
                arguments: "action=2".to_owned(),
                activation_type: ActivationType::Foreground,
                input_id: None,
            },
        ],
        ..ToastNotification::default()
    };
    let interactive_assets =
        PreparedAssets::from_in_memory(Some(crimson_avatar.clone()), None, None, config);

    // 2. Compact 3-line toast (matches mockup 1 top)
    let compact_3 = ToastNotification {
        app_name: "Discord".to_owned(),
        texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
        attribution: Some("#attribution".to_owned()),
        ..ToastNotification::default()
    };
    let compact_3_assets =
        PreparedAssets::from_in_memory(Some(crimson_avatar.clone()), None, None, config);

    // 3. Compact 2-line toast (matches mockup 1 bottom)
    let compact_2 = ToastNotification {
        app_name: "Discord".to_owned(),
        texts: vec!["Text1".to_owned(), "Text2".to_owned()],
        attribution: Some("#attribution".to_owned()),
        ..ToastNotification::default()
    };
    let compact_2_assets =
        PreparedAssets::from_in_memory(Some(crimson_avatar.clone()), None, None, config);

    // 4. Iconless toast (white accent, Text1/2/3 take icon space)
    let no_icon = ToastNotification {
        app_name: "System".to_owned(),
        texts: vec![
            "Text1".to_owned(),
            "Text2 (no icon -> white accent)".to_owned(),
            "Text3 occupies full icon space".to_owned(),
        ],
        attribution: Some("#system".to_owned()),
        ..ToastNotification::default()
    };
    let no_icon_assets = PreparedAssets::from_in_memory(None, None, None, config);

    // 5. Hero image toast (matches mockup 2 top)
    let hero = ToastNotification {
        app_name: "Windows".to_owned(),
        texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
        attribution: Some("#attribution".to_owned()),
        ..ToastNotification::default()
    };
    let hero_assets = PreparedAssets::from_in_memory(
        Some(crimson_avatar.clone()),
        Some(blue_banner.clone()),
        None,
        config,
    );

    // 6. Inline image toast (matches mockup 2 bottom)
    let inline = ToastNotification {
        app_name: "Windows".to_owned(),
        texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
        attribution: Some("#attribution".to_owned()),
        ..ToastNotification::default()
    };
    let inline_assets =
        PreparedAssets::from_in_memory(Some(crimson_avatar), None, Some(blue_banner), config);

    vec![
        ("preview_interactive", interactive, interactive_assets, true),
        ("preview_compact_3line", compact_3, compact_3_assets, false),
        ("preview_compact_2line", compact_2, compact_2_assets, false),
        ("preview_no_icon_white", no_icon, no_icon_assets, false),
        ("preview_hero_image", hero, hero_assets, false),
        ("preview_inline_image", inline, inline_assets, false),
    ]
}

fn make_crimson_demo_icon(size: u32) -> RgbaImage {
    let mut img = RgbaImage::new(size, size);
    let half = size as f32 * 0.5;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - half;
            let dy = y as f32 - half;
            let dist = dx.hypot(dy) / half;
            let red = (240.0 * (1.0 - dist * 0.55)).clamp(40.0, 255.0) as u8;
            let green = (24.0 * (1.0 - dist * 0.4)).clamp(10.0, 50.0) as u8;
            let blue = (32.0 * (1.0 - dist * 0.4)).clamp(10.0, 60.0) as u8;
            img.put_pixel(x, y, Rgba([red, green, blue, 255]));
        }
    }
    img
}

fn make_windows_blue_demo_banner(width: u32, height: u32) -> RgbaImage {
    let mut img = RgbaImage::new(width, height);
    for py in 0..height {
        for px in 0..width {
            let nx = px as f32 / width as f32;
            let ny = py as f32 / height as f32;
            let glow = (1.0 - ((nx - 0.72).hypot(ny - 0.5) * 1.45)).clamp(0.0, 1.0);
            let red = (8.0 + glow * 35.0) as u8;
            let green = (38.0 + glow * 135.0) as u8;
            let blue = (88.0 + glow * 165.0) as u8;
            img.put_pixel(px, py, Rgba([red, green, blue, 255]));
        }
    }
    img
}

fn find_flag_value(args: &[String], flag: &str) -> Option<String> {
    for idx in 0..args.len() {
        if args[idx] == flag {
            return args.get(idx + 1).cloned();
        }
        if let Some(rest) = args[idx].strip_prefix(flag) {
            if let Some(val) = rest.strip_prefix('=') {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn print_help() {
    println!(
        "\
custom-notification {} — Lightweight Windows 10/11 Toast UI Replacement

USAGE:
    custom-notification [COMMAND] [OPTIONS]

COMMANDS:
    daemon                  Run the floating topmost notification daemon (default)
    demo                    Display live showcase of all toast layouts & animations
    send                    Send a custom notification to the running daemon
    init-config             Create default TOML config file if missing

OPTIONS:
    --config <PATH>         Override config file path
    --save-previews <DIR>   (demo) Export rendered PNG previews of all toast variants
    --app <NAME>            (send) Application display name
    --title <TEXT1>         (send) Primary line (Text1)
    --body <TEXT2>          (send) Secondary line (Text2)
    --body2 <TEXT3>         (send) Tertiary line (Text3)
    --attribution <TAG>     (send) Attribution label (e.g. #general)
    --icon <PATH>           (send) Local profile/app icon image path
    --hero <PATH>           (send) Local top hero image path
    --inline <PATH>         (send) Local bottom inline image path
    --xml <XML>             (send) Raw Windows Toast XML payload
    -h, --help              Print help information
    -V, --version           Print version
",
        env!("CARGO_PKG_VERSION")
    );
}
