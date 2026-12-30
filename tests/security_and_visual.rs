//! Integration security tests and visual/layout regression tests.

use custom_notification::config::{Config, RgbaColor};
use custom_notification::font::FontEngine;
use custom_notification::ipc::{parse_ipc_payload, IpcError, MAX_IPC_BYTES};
use custom_notification::render::{
    copy_pixmap_to_softbuffer, render_toast, PreparedAssets, ToastLayout, ToastUiState,
};
use custom_notification::security::{
    check_image_file_limits, check_xml_safety, sanitize_text_field, validate_local_image_path,
    validate_protocol_uri, SecurityError, MAX_XML_DEPTH, MAX_XML_ELEMENTS,
};
use custom_notification::toast::{
    parse_toast_xml, SelectionOption, ToastAction, ToastInput, ToastNotification, ToastParseError,
};
use image::{Rgba, RgbaImage};

#[test]
fn blocks_dangerous_protocol_schemes_and_control_characters() {
    let allowed = Config::default().behavior.allowed_protocols;

    // Allowed safe schemes
    assert!(validate_protocol_uri("https://github.com/rust-lang/rust", &allowed).is_ok());
    assert!(validate_protocol_uri("mailto:dev@example.com", &allowed).is_ok());
    assert!(validate_protocol_uri("ms-settings:notifications", &allowed).is_ok());

    // Dangerous schemes must be rejected
    for malicious in [
        "cmd:/c calc.exe",
        "powershell:-EncodedCommand AAAA",
        "file:///C:/Windows/System32/calc.exe",
        "ms-msdt:/id PCWDiagnostic",
        "javascript:alert(1)",
        "vbscript:msgbox(1)",
        "https://example.com/\0nullbyte",
        "https://example.com/\r\nInjected-Header: 1",
        "no-scheme-at-all",
        "",
    ] {
        assert!(
            validate_protocol_uri(malicious, &allowed).is_err(),
            "expected protocol '{malicious}' to be blocked"
        );
    }
}

#[test]
fn blocks_unc_ssrf_path_traversal_and_non_image_files() {
    for bad in [
        r"\\attacker.example\share\icon.png",
        "//attacker.example/share/icon.png",
        "file://attacker.example/share/icon.png",
        "https://attacker.example/tracker.png",
        r"C:\Users\Public\..\..\Windows\System32\shell32.png",
        r"C:\Temp\payload.exe",
        r"C:\Temp\script.ps1",
        r"C:\Temp\manual.svg",
        "C:\\Temp\\null\0.png",
        "",
    ] {
        assert!(
            validate_local_image_path(bad).is_err(),
            "expected image path '{bad}' to be rejected"
        );
    }

    assert!(validate_local_image_path("file:///C:/Users/Public/avatar.png").is_ok());
    assert!(validate_local_image_path("File:///C:/Users/Public/avatar.gif?v=1").is_ok());
    assert!(validate_local_image_path("file://localhost/C:/Users/Public/avatar.jfif").is_ok());
    assert!(validate_local_image_path(r"C:\Users\Public\banner.jpg").is_ok());
}

#[test]
fn blocks_xml_xxe_oversize_deep_nesting_and_element_floods() {
    // DTD / XXE
    let dtd = "<!DOCTYPE toast [<!ENTITY x SYSTEM 'file:///C:/Windows/win.ini'>]><toast/>";
    assert_eq!(
        check_xml_safety(dtd, 64 * 1024),
        Err(SecurityError::XmlForbiddenDtd)
    );

    // Oversized XML
    let oversized = format!("<toast>{}</toast>", "A".repeat(70_000));
    assert!(matches!(
        parse_toast_xml(&oversized, 64 * 1024),
        Err(ToastParseError::Security(SecurityError::XmlTooLarge { .. }))
    ));

    // Excessive nesting depth
    let open: String = (0..=MAX_XML_DEPTH + 2).map(|_| "<a>").collect();
    let close: String = (0..=MAX_XML_DEPTH + 2).map(|_| "</a>").collect();
    let deep_xml = format!("{open}{close}");
    assert!(matches!(
        parse_toast_xml(&deep_xml, 64 * 1024),
        Err(ToastParseError::Security(SecurityError::XmlTooDeep(_)))
    ));

    // Excessive element count
    let many_elements: String = (0..=MAX_XML_ELEMENTS + 5).map(|_| "<x/>").collect();
    let flood_xml = format!("<toast>{many_elements}</toast>");
    assert!(matches!(
        parse_toast_xml(&flood_xml, 64 * 1024),
        Err(ToastParseError::Security(
            SecurityError::XmlTooManyElements(_)
        ))
    ));
}

#[test]
fn strips_unicode_bidi_overrides_and_control_chars() {
    let spoofed = "Hello \u{202E}gpj.exe\u{202C}\x07\x1B[31mWorld\nLine2";
    let clean = sanitize_text_field(spoofed, 128);
    assert!(!clean.contains('\u{202E}'));
    assert!(!clean.contains('\u{202C}'));
    assert!(!clean.contains('\x07'));
    assert!(!clean.contains('\x1B'));
    assert!(clean.contains("Hello"));
    assert!(clean.contains("Line2"));
}

#[test]
fn enforces_image_size_and_dimension_limits() {
    let dir = tempfile::tempdir().unwrap();
    let img_path = dir.path().join("sample.png");
    let img = RgbaImage::from_pixel(128, 128, Rgba([200, 10, 10, 255]));
    img.save(&img_path).unwrap();

    // Passes generous limits
    assert_eq!(
        check_image_file_limits(&img_path, 1024 * 1024, 512).unwrap(),
        (128, 128)
    );

    // Chromium/Electron/Vivaldi/Discord save PNG icons with `.tmp` extension — must load cleanly
    let tmp_icon_path = dir.path().join("chromium-icon.tmp");
    std::fs::copy(&img_path, &tmp_icon_path).unwrap();
    let validated = validate_local_image_path(&tmp_icon_path.to_string_lossy()).unwrap();
    assert_eq!(
        check_image_file_limits(&validated, 1024 * 1024, 512).unwrap(),
        (128, 128)
    );
    let mut tmp_toast = ToastNotification {
        texts: vec!["Chromium".to_owned(), "Icon test".to_owned()],
        app_logo_override: Some(custom_notification::toast::ToastImage {
            path: validated,
            crop: custom_notification::toast::ImageCrop::Circle,
            alt: String::new(),
            bytes: None,
        }),
        ..ToastNotification::default()
    };
    let tmp_assets = PreparedAssets::from_toast(&tmp_toast, &Config::default());
    assert!(tmp_assets.icon.is_some());
    assert_ne!(tmp_assets.accent, RgbaColor::WHITE);

    // Eagerly snapshotted bytes must survive browser `.tmp` deletion before rendering
    tmp_toast.snapshot_local_images(1024 * 1024);
    std::fs::remove_file(&tmp_icon_path).unwrap();
    assert!(!tmp_icon_path.exists());
    let snapshotted_assets = PreparedAssets::from_toast(&tmp_toast, &Config::default());
    assert!(snapshotted_assets.icon.is_some());
    assert_ne!(snapshotted_assets.accent, RgbaColor::WHITE);

    // Legacy ToastImageAndText02 template maps unplaced <image> to app_logo_override
    let legacy_xml = r#"<toast><visual><binding template="ToastImageAndText02"><image id="1" src="C:/Temp/site.gif"/><text id="1">Site</text><text id="2">Hello</text></binding></visual></toast>"#;
    let legacy_parsed = parse_toast_xml(legacy_xml, 64 * 1024).unwrap();
    assert!(legacy_parsed.app_logo_override.is_some());
    assert!(legacy_parsed.inline_image.is_none());
    // Rejects dimension > cap (decompression bomb guard)
    assert!(matches!(
        check_image_file_limits(&img_path, 1024 * 1024, 64),
        Err(SecurityError::ImageLimitExceeded(_))
    ));
    // Rejects byte size > cap
    assert!(matches!(
        check_image_file_limits(&img_path, 10, 512),
        Err(SecurityError::ImageLimitExceeded(_))
    ));
}

#[test]
fn ipc_rejects_oversized_and_sanitizes_malicious_fields() {
    let too_big = vec![b' '; MAX_IPC_BYTES + 10];
    assert!(matches!(
        parse_ipc_payload(&too_big, 64 * 1024),
        Err(IpcError::PayloadTooLarge { .. })
    ));

    let payload = r#"{
        "format": "toast",
        "toast": {
            "app_name": "Evil\u202EApp",
            "texts": ["Line1\nInjected", "Line2", "Line3", "IgnoredLine4"],
            "app_logo_override": { "path": "\\\\evil\\share\\leak.png" }
        }
    }"#;
    let parsed = parse_ipc_payload(payload.as_bytes(), 64 * 1024).unwrap();
    assert_eq!(parsed.app_name, "EvilApp");
    assert_eq!(parsed.texts.len(), 3);
    assert!(parsed.app_logo_override.is_none());
}

#[test]
fn verifies_all_toast_layout_variants_and_softbuffer_packing() {
    let config = Config::default();
    let mut font = FontEngine::load(&config.font).unwrap();
    let red_icon = RgbaImage::from_pixel(64, 64, Rgba([230, 20, 28, 255]));
    let blue_banner = RgbaImage::from_pixel(380, 150, Rgba([16, 120, 220, 255]));

    // 2-line vs 3-line height difference
    let t2 = ToastNotification {
        texts: vec!["Text1".to_owned(), "Text2".to_owned()],
        ..ToastNotification::default()
    };
    let t3 = ToastNotification {
        texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
        ..ToastNotification::default()
    };
    let assets_icon = PreparedAssets::from_in_memory(Some(red_icon.clone()), None, None, &config);
    let l2 = ToastLayout::compute(
        &t2,
        &assets_icon,
        &ToastUiState::from_toast(&t2),
        &config,
        &font,
    );
    let l3 = ToastLayout::compute(
        &t3,
        &assets_icon,
        &ToastUiState::from_toast(&t3),
        &config,
        &font,
    );
    assert!(l3.height >= l2.height);

    // No-icon toast -> white border pixel and text shifted to padding_x
    let assets_none = PreparedAssets::from_in_memory(None, None, None, &config);
    assert_eq!(assets_none.accent, RgbaColor::WHITE);
    let (pm_none, layout_none) = render_toast(
        &t3,
        &assets_none,
        &ToastUiState::from_toast(&t3),
        &config,
        &mut font,
    )
    .unwrap();
    assert!(layout_none.icon_rect.is_none());
    assert!((layout_none.text_x - config.layout.padding_x as f32).abs() < f32::EPSILON);
    let border_px = pm_none.pixel(0, 10).unwrap();
    assert!(
        border_px.red() > 0
            && border_px.red() == border_px.green()
            && border_px.green() == border_px.blue(),
        "expected visible white hairline border pixel"
    );

    // Hero image and inline image variants
    let assets_hero = PreparedAssets::from_in_memory(
        Some(red_icon.clone()),
        Some(blue_banner.clone()),
        None,
        &config,
    );
    let (pm_hero, layout_hero) = render_toast(
        &t3,
        &assets_hero,
        &ToastUiState::from_toast(&t3),
        &config,
        &mut font,
    )
    .unwrap();
    assert!(layout_hero.hero_rect.is_some());
    assert!(pm_hero.height() > l3.height + 100);

    let assets_inline =
        PreparedAssets::from_in_memory(Some(red_icon), None, Some(blue_banner), &config);
    let (pm_inline, layout_inline) = render_toast(
        &t3,
        &assets_inline,
        &ToastUiState::from_toast(&t3),
        &config,
        &mut font,
    )
    .unwrap();
    assert!(layout_inline.inline_image_rect.is_some());
    assert!(pm_inline.height() > l3.height + 100);

    // Interactive toast softbuffer packing sanity check
    let interactive = ToastNotification {
        app_name: "app_name".to_owned(),
        texts: vec!["Text1".to_owned(), "Text2".to_owned(), "Text3".to_owned()],
        attribution: Some("#attribution".to_owned()),
        inputs: vec![
            ToastInput::Text {
                id: "t".to_owned(),
                title: String::new(),
                placeholder: "input[type=\"text\"]".to_owned(),
                value: String::new(),
            },
            ToastInput::Selection {
                id: "s".to_owned(),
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
                ..ToastAction::default()
            },
            ToastAction {
                content: "button[1]".to_owned(),
                ..ToastAction::default()
            },
        ],
        ..ToastNotification::default()
    };
    let (pm_int, _) = render_toast(
        &interactive,
        &assets_icon,
        &ToastUiState::from_toast(&interactive),
        &config,
        &mut font,
    )
    .unwrap();
    let mut sb = vec![0u32; (pm_int.width() * pm_int.height()) as usize];
    copy_pixmap_to_softbuffer(&pm_int, &mut sb);
    assert_ne!(sb[0], 0, "top-left border pixel should be non-black accent");
}
