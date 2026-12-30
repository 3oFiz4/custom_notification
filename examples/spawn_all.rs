//! Spawns notifications exercising every supported `ToastNotification` field,
//! enum variant, image slot, interactive input, action activation type, and
//! Windows Toast XML payload.
//!
//! Usage:
//! ```text
//! cargo run --release --example spawn_all
//! cargo run --release --example spawn_all -- --single
//! cargo run --release --example spawn_all -- --delay-ms 500 --config config.example.toml
//! ```

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use custom_notification::config::Config;
use custom_notification::ipc::{send_to_daemon, IpcMessage};
use custom_notification::toast::{
    parse_toast_xml, ActivationType, ImageCrop, SelectionOption, ToastAction, ToastDuration,
    ToastImage, ToastInput, ToastNotification,
};
#[cfg(windows)]
use custom_notification::window::ToastManager;
use image::{Rgba, RgbaImage};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

struct DemoAssetPaths {
    icon_crimson: PathBuf,
    icon_emerald: PathBuf,
    icon_amber: PathBuf,
    icon_violet: PathBuf,
    app_fallback: PathBuf,
    hero_banner: PathBuf,
    inline_banner: PathBuf,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return ExitCode::SUCCESS;
    }

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let config_path =
        find_flag_value(args, "--config").map_or_else(Config::default_path, PathBuf::from);
    let delay_ms = find_flag_value(args, "--delay-ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(350);
    let single_only = args.iter().any(|a| a == "--single");

    let config =
        Config::load_or_create(&config_path).map_err(|e| format!("failed to load config: {e}"))?;

    let asset_dir = env::temp_dir().join("custom-notification-spawn-all");
    let assets = generate_demo_assets(&asset_dir, config.position.width)?;

    let messages = if single_only {
        vec![("kitchen-sink", build_kitchen_sink(&assets))]
    } else {
        build_all_messages(&assets)
    };

    dispatch_messages(&messages, &config, Duration::from_millis(delay_ms))
}

#[cfg(windows)]
fn dispatch_messages(
    messages: &[(&'static str, IpcMessage)],
    config: &Config,
    delay: Duration,
) -> Result<(), String> {
    let Some((first_label, first_msg)) = messages.first() else {
        return Ok(());
    };

    if send_to_daemon(first_msg).is_ok() {
        info!(variant = first_label, "sent notification to running daemon");
        for (label, msg) in &messages[1..] {
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            send_to_daemon(msg).map_err(|e| format!("failed to send '{label}' to daemon: {e}"))?;
            info!(variant = label, "sent notification to running daemon");
        }
        return Ok(());
    }

    warn!("daemon not reachable; rendering all notifications standalone");
    let mut manager = ToastManager::new(config.clone())
        .map_err(|e| format!("failed to initialize windowing: {e}"))?;

    for (label, msg) in messages {
        let toast = resolve_message(msg, config.behavior.max_xml_bytes)?;
        info!(variant = label, app = %toast.app_name, "queued standalone toast");
        manager.push(toast);
    }

    manager
        .run(None, true)
        .map_err(|e| format!("standalone render error: {e}"))
}

#[cfg(not(windows))]
fn dispatch_messages(
    messages: &[(&'static str, IpcMessage)],
    config: &Config,
    _delay: Duration,
) -> Result<(), String> {
    for (label, msg) in messages {
        let toast = resolve_message(msg, config.behavior.max_xml_bytes)?;
        info!(variant = label, app = %toast.app_name, "validated notification payload");
    }
    Ok(())
}

fn resolve_message(
    message: &IpcMessage,
    max_xml_bytes: usize,
) -> Result<ToastNotification, String> {
    match message {
        IpcMessage::Toast { toast } => Ok((**toast).clone()),
        IpcMessage::Xml { app_name, xml } => {
            let mut parsed =
                parse_toast_xml(xml, max_xml_bytes).map_err(|e| format!("invalid XML: {e}"))?;
            if !app_name.is_empty() {
                parsed.app_name.clone_from(app_name);
            }
            Ok(parsed)
        }
    }
}

/// Builds a single notification with every supported field populated.
fn build_kitchen_sink(assets: &DemoAssetPaths) -> IpcMessage {
    IpcMessage::Toast {
        toast: Box::new(ToastNotification {
            id: 1001,
            tag: Some("build-main-42".to_owned()),
            group: Some("ci-pipeline".to_owned()),
            app_id: "com.squirrel.Discord.Discord".to_owned(),
            app_name: "Discord".to_owned(),
            app_icon_path: Some(assets.app_fallback.clone()),
            app_icon_bytes: None,
            launch: Some("https://github.com/actions".to_owned()),
            duration: ToastDuration::Long,
            silent: false,
            texts: vec![
                "Alice (All Fields Active)".to_owned(),
                "Build succeeded on main — icon, hero, inline, inputs & actions".to_owned(),
                "All 27 security & visual tests passed across every layout.".to_owned(),
            ],
            attribution: Some("#ci".to_owned()),
            app_logo_override: Some(ToastImage {
                path: assets.icon_crimson.clone(),
                crop: ImageCrop::Circle,
                alt: "Alice avatar".to_owned(),
                bytes: None,
            }),
            hero_image: Some(ToastImage {
                path: assets.hero_banner.clone(),
                crop: ImageCrop::None,
                alt: "CI pipeline hero banner".to_owned(),
                bytes: None,
            }),
            inline_image: Some(ToastImage {
                path: assets.inline_banner.clone(),
                crop: ImageCrop::None,
                alt: "Build telemetry preview".to_owned(),
                bytes: None,
            }),
            inputs: vec![
                ToastInput::Text {
                    id: "reply".to_owned(),
                    title: "Quick reply".to_owned(),
                    placeholder: "Reply to #ci...".to_owned(),
                    value: String::new(),
                },
                ToastInput::Selection {
                    id: "env".to_owned(),
                    title: "Target environment".to_owned(),
                    selected_id: "staging".to_owned(),
                    items: vec![
                        SelectionOption {
                            id: "staging".to_owned(),
                            content: "Deploy to Staging".to_owned(),
                        },
                        SelectionOption {
                            id: "canary".to_owned(),
                            content: "Deploy to Canary (10%)".to_owned(),
                        },
                        SelectionOption {
                            id: "prod".to_owned(),
                            content: "Deploy to Production".to_owned(),
                        },
                    ],
                },
            ],
            actions: vec![
                ToastAction {
                    content: "Send".to_owned(),
                    arguments: "action=reply".to_owned(),
                    activation_type: ActivationType::Foreground,
                    input_id: Some("reply".to_owned()),
                },
                ToastAction {
                    content: "Approve".to_owned(),
                    arguments: "action=approve".to_owned(),
                    activation_type: ActivationType::Background,
                    input_id: None,
                },
                ToastAction {
                    content: "Open Logs".to_owned(),
                    arguments: "https://example.com/ci/42".to_owned(),
                    activation_type: ActivationType::Protocol,
                    input_id: None,
                },
                ToastAction {
                    content: "Dismiss".to_owned(),
                    arguments: "dismiss".to_owned(),
                    activation_type: ActivationType::System,
                    input_id: None,
                },
            ],
        }),
    }
}

/// Builds a suite covering every layout, field, enum variant, and IPC envelope format.
fn build_all_messages(assets: &DemoAssetPaths) -> Vec<(&'static str, IpcMessage)> {
    let icon_xml = xml_escape(&assets.icon_emerald.to_string_lossy());
    let hero_xml = xml_escape(&assets.hero_banner.to_string_lossy());
    let inline_xml = xml_escape(&assets.inline_banner.to_string_lossy());

    let raw_xml = format!(
        r#"<toast launch="https://example.com/xml" duration="long">
  <visual>
    <binding template="ToastGeneric">
      <text>XML Payload (Full Schema)</text>
      <text>Parsed from raw Windows Toast XML via IpcMessage::Xml</text>
      <text>Includes silent audio, hero, inline, text &amp; selection inputs</text>
      <text placement="attribution">#xml-schema</text>
      <image placement="appLogoOverride" hint-crop="circle" alt="Emerald avatar" src="{icon_xml}"/>
      <image placement="hero" alt="Hero banner" src="{hero_xml}"/>
      <image alt="Inline image" src="{inline_xml}"/>
    </binding>
  </visual>
  <actions>
    <input id="note" type="text" title="Note" placeHolderContent="Type a quick note..." defaultInput="LGTM"/>
    <input id="priority" type="selection" title="Priority" defaultInput="p1">
      <selection id="p0" content="P0 — Critical"/>
      <selection id="p1" content="P1 — Normal"/>
      <selection id="p2" content="P2 — Low"/>
    </input>
    <action content="Reply" arguments="reply=note" activationType="foreground" hint-inputId="note"/>
    <action content="Ack" arguments="ack=1" activationType="background"/>
    <action content="Docs" arguments="https://example.com/docs" activationType="protocol"/>
    <action content="Mute" arguments="dismiss" activationType="system"/>
  </actions>
  <audio silent="true"/>
</toast>"#
    );

    vec![
        // 1. Everything at once via structured IpcMessage::Toast
        ("kitchen-sink", build_kitchen_sink(assets)),
        // 2. Everything via raw Windows Toast XML (IpcMessage::Xml)
        (
            "full-xml",
            IpcMessage::Xml {
                app_name: "ToastXML".to_owned(),
                xml: raw_xml,
            },
        ),
        // 3. Minimal 1-line, iconless (triggers white accent & full-width text)
        (
            "minimal-iconless",
            IpcMessage::Toast {
                toast: Box::new(ToastNotification {
                    id: 1002,
                    app_name: "System".to_owned(),
                    duration: ToastDuration::Short,
                    silent: true,
                    texts: vec!["Single-line iconless notification (white accent)".to_owned()],
                    ..ToastNotification::default()
                }),
            },
        ),
        // 4. 2-line compact using app_icon_path fallback (no app_logo_override)
        (
            "compact-2line-fallback-icon",
            IpcMessage::Toast {
                toast: Box::new(ToastNotification {
                    id: 1003,
                    app_name: "Terminal".to_owned(),
                    app_icon_path: Some(assets.app_fallback.clone()),
                    duration: ToastDuration::Short,
                    texts: vec![
                        "Fallback App Icon".to_owned(),
                        "Uses app_icon_path when app_logo_override is absent.".to_owned(),
                    ],
                    ..ToastNotification::default()
                }),
            },
        ),
        // 5. 3-line compact with circular icon + attribution
        (
            "compact-3line-emerald",
            IpcMessage::Toast {
                toast: Box::new(ToastNotification {
                    id: 1004,
                    app_name: "GitHub".to_owned(),
                    duration: ToastDuration::Short,
                    texts: vec![
                        "Release v0.1.0".to_owned(),
                        "Tagged and published successfully.".to_owned(),
                        "Zero clippy warnings, all tests green.".to_owned(),
                    ],
                    attribution: Some("#releases".to_owned()),
                    app_logo_override: Some(ToastImage {
                        path: assets.icon_emerald.clone(),
                        crop: ImageCrop::Circle,
                        alt: "Emerald badge".to_owned(),
                        bytes: None,
                    }),
                    ..ToastNotification::default()
                }),
            },
        ),
        // 6. Hero image variant with amber icon
        (
            "hero-image-amber",
            IpcMessage::Toast {
                toast: Box::new(ToastNotification {
                    id: 1005,
                    app_name: "Windows".to_owned(),
                    duration: ToastDuration::Short,
                    texts: vec![
                        "Hero Banner Preview".to_owned(),
                        "Top full-bleed hero_image with dominant amber icon accent.".to_owned(),
                        "Click body or close button to dismiss.".to_owned(),
                    ],
                    attribution: Some("#media".to_owned()),
                    app_logo_override: Some(ToastImage {
                        path: assets.icon_amber.clone(),
                        crop: ImageCrop::Circle,
                        alt: "Amber icon".to_owned(),
                        bytes: None,
                    }),
                    hero_image: Some(ToastImage {
                        path: assets.hero_banner.clone(),
                        crop: ImageCrop::None,
                        alt: "Hero banner".to_owned(),
                        bytes: None,
                    }),
                    ..ToastNotification::default()
                }),
            },
        ),
        // 7. Inline image variant with violet icon
        (
            "inline-image-violet",
            IpcMessage::Toast {
                toast: Box::new(ToastNotification {
                    id: 1006,
                    app_name: "Monitor".to_owned(),
                    duration: ToastDuration::Short,
                    texts: vec![
                        "Inline Image Preview".to_owned(),
                        "Bottom inline_image with dominant violet icon accent.".to_owned(),
                        "Supports PNG, JPEG, WebP, BMP, and ICO.".to_owned(),
                    ],
                    attribution: Some("#analytics".to_owned()),
                    app_logo_override: Some(ToastImage {
                        path: assets.icon_violet.clone(),
                        crop: ImageCrop::None,
                        alt: "Violet icon".to_owned(),
                        bytes: None,
                    }),
                    inline_image: Some(ToastImage {
                        path: assets.inline_banner.clone(),
                        crop: ImageCrop::None,
                        alt: "Inline telemetry banner".to_owned(),
                        bytes: None,
                    }),
                    ..ToastNotification::default()
                }),
            },
        ),
    ]
}

fn generate_demo_assets(dir: &Path, width: u32) -> Result<DemoAssetPaths, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create temp asset dir '{}': {e}", dir.display()))?;

    let icon_crimson = dir.join("icon_crimson.png");
    let icon_emerald = dir.join("icon_emerald.png");
    let icon_amber = dir.join("icon_amber.png");
    let icon_violet = dir.join("icon_violet.png");
    let app_fallback = dir.join("app_fallback_cyan.png");
    let hero_banner = dir.join("hero_banner.png");
    let inline_banner = dir.join("inline_banner.png");

    save_png(&icon_crimson, &make_radial_icon(64, [235, 36, 56]))?;
    save_png(&icon_emerald, &make_radial_icon(64, [32, 210, 128]))?;
    save_png(&icon_amber, &make_radial_icon(64, [245, 170, 32]))?;
    save_png(&icon_violet, &make_radial_icon(64, [156, 82, 245]))?;
    save_png(&app_fallback, &make_radial_icon(64, [40, 200, 235]))?;
    save_png(
        &hero_banner,
        &make_banner(width, 160, [10, 42, 96], [42, 168, 255]),
    )?;
    save_png(
        &inline_banner,
        &make_banner(width, 160, [26, 16, 52], [186, 84, 255]),
    )?;

    Ok(DemoAssetPaths {
        icon_crimson,
        icon_emerald,
        icon_amber,
        icon_violet,
        app_fallback,
        hero_banner,
        inline_banner,
    })
}

fn save_png(path: &Path, img: &RgbaImage) -> Result<(), String> {
    img.save(path)
        .map_err(|e| format!("failed to save '{}': {e}", path.display()))
}

fn make_radial_icon(size: u32, rgb: [u8; 3]) -> RgbaImage {
    let mut img = RgbaImage::new(size, size);
    let half = size as f32 * 0.5;
    for y in 0..size {
        for x in 0..size {
            let dist = ((x as f32 - half).hypot(y as f32 - half) / half).clamp(0.0, 1.0);
            let factor = 1.0 - dist * 0.45;
            img.put_pixel(
                x,
                y,
                Rgba([
                    (f32::from(rgb[0]) * factor) as u8,
                    (f32::from(rgb[1]) * factor) as u8,
                    (f32::from(rgb[2]) * factor) as u8,
                    255,
                ]),
            );
        }
    }
    img
}

fn make_banner(width: u32, height: u32, base: [u8; 3], glow_rgb: [u8; 3]) -> RgbaImage {
    let mut img = RgbaImage::new(width, height);
    for py in 0..height {
        for px in 0..width {
            let nx = px as f32 / width.max(1) as f32;
            let ny = py as f32 / height.max(1) as f32;
            let glow = (1.0 - (nx - 0.72).hypot(ny - 0.5) * 1.4).clamp(0.0, 1.0);
            let blend = |b: u8, g: u8| -> u8 {
                (f32::from(b) + (f32::from(g) - f32::from(b)) * glow).clamp(0.0, 255.0) as u8
            };
            img.put_pixel(
                px,
                py,
                Rgba([
                    blend(base[0], glow_rgb[0]),
                    blend(base[1], glow_rgb[1]),
                    blend(base[2], glow_rgb[2]),
                    255,
                ]),
            );
        }
    }
    img
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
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
spawn_all — Spawn notifications covering every supported field & variant

USAGE:
    cargo run --release --example spawn_all -- [OPTIONS]

OPTIONS:
    --single            Only spawn the single kitchen-sink toast with all fields active
    --delay-ms <MS>     Delay between IPC sends when daemon is running (default: 350)
    --config <PATH>     Override config file path
    -h, --help          Print help information
"
    );
}
