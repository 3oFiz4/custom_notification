# custom-notification

A lightweight, low-memory native Windows 10 & 11 toast notification replacement built in Rust with `tiny-skia`, `softbuffer`, and `fontdue`.

## Features

- **Native Windows 10/11 Toast Compatibility**
  - Captures system notifications via `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db` (read-only WAL watcher — zero admin/MSIX required) or WinRT `UserNotificationListener` when packaged, plus a local Named Pipe IPC (`\\.\pipe\custom-notification-v1`).
  - Non-destructively suppresses the stock Windows 10/11 toast popup banner via an out-of-context `SetWinEventHook` (`EVENT_OBJECT_SHOW`) while running.
  - Supports standard Windows Toast XML: `Text1` / `Text2` / `Text3`, `#attribution`, `appLogoOverride` (circular profile icon) with app-icon fallback, `hero` top banner image, inline bottom image, `input[type="text"]`, expandable `input[type="selection"]` dropdowns, and corner-bracket action buttons.
- **Dynamic Icon-Driven Accent & Glow**
  - Extracts the dominant vibrant color from the notification icon to drive the left edge, top/bottom fading gradient borders, and soft ambient glow.
  - When no icon is present, defaults cleanly to white (`#FFFFFF`, configurable) and expands `Text1`, `Text2`, and `Text3` into the icon space.
- **Zero Hand-Authored SVGs**
  - Renders crisp UI glyphs (`×`, `≡`, `>`, `v`, `^`) directly from installed **JetBrainsMono Nerd Font** (auto-discovered in Windows user/system font folders, with automatic fallback).
- **Smooth Animations & Topmost Floating Windows**
  - Configurable spawn (`slide-and-fade`, `slide-down`, `slide-horizontal`, `fade`, `none`), exit fade, and stack reflow glide animations.
  - Uses `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED` so toasts float above all apps without stealing focus (keyboard focus activates only when clicking a text input box).
  - Hardware-composited opacity fades via `SetLayeredWindowAttributes` and idle sleeping for minimal CPU and memory overhead.
- **Fully Configurable via TOML**
  - Colors, border width/fade stop, glow opacity/spread, font family/path/sizes, Nerd Font glyphs, screen anchor, margins, monitor target, animations, and security allowlists.

## Quick Start

```powershell
# Generate default config at %APPDATA%\custom-notification\config.toml
cargo run --release -- init-config

# Preview all toast layouts & animations live on your desktop
cargo run --release -- demo

# Start the background Windows 10/11 notification replacement daemon
cargo run --release -- daemon

# Send a custom notification to the running daemon (or standalone if daemon is stopped)
cargo run --release -- send `
  --app "Discord" `
  --title "Alice" `
  --body "Build succeeded on main" `
  --body2 "All 27 security & visual tests passed." `
  --attribution "#ci"
```

### Render Offline PNG Previews

```powershell
cargo run -- demo --config config.example.toml --save-previews ./previews
```

## Configuration

See [config.example.toml](config.example.toml) for every available setting. By default, configuration is stored at `%APPDATA%\custom-notification\config.toml` and created automatically on first launch.

Key sections:
- `[position]` — `anchor` (`top-right`, `top-left`, `top-center`, `bottom-right`, `bottom-left`, `bottom-center`), `margin_x`, `margin_y` (defaults to `36` for top status bars), `stack_gap`, `max_visible`, `monitor`, `width`.
- `[colors]` — `background`, `no_icon_accent`, `override_accent`, text palette, control borders, `glow_opacity`, `glow_spread`, `border_width`, `border_fade_stop`.
- `[font]` — `family`, `path`, per-role font sizes, and Nerd Font glyph codepoints (`glyph_close`, `glyph_menu`, `glyph_input_chevron`, `glyph_select_chevron`, `glyph_select_chevron_up`).
- `[layout]` — paddings, `icon_size`, `hero_height`, `inline_image_height`, `input_height`, `button_height`, corner bracket dimensions, `show_controls` (`always` | `hover` | `interactive`).
- `[animation]` — `spawn_style`, `fade_style`, durations, `slide_distance_px`, `fps`, `easing`.
- `[behavior]` — timeouts, `pause_on_hover`, `source` (`auto` | `wpndb` | `winrt` | `ipc-only`), `suppress_native_toast`, `allowed_protocols`, size/dimension limits, and `muted_apps`.

## Security

Every untrusted input boundary is hardened and verified in `tests/security_and_visual.rs`:

- **XML Safety**: Rejects `<!DOCTYPE` / `<!ENTITY` (XXE / Billion Laughs), oversized payloads, excessive nesting depth (`> 32`), and element floods (`> 512`).
- **Protocol Allowlist**: Action and launch URIs are strictly checked against `behavior.allowed_protocols` (default: `https`, `http`, `mailto`, `ms-settings`), blocking `cmd:`, `powershell:`, `file:`, `ms-msdt:`, `javascript:`, and control characters.
- **Image Path & Decompression Guards**: Rejects UNC paths (`\\server\share` NTLM leakage), remote URLs, `..` traversal, non-image extensions, oversized files, and extreme pixel dimensions before decoding pixels.
- **Text Sanitization**: Strips ASCII control characters and Unicode Bidi override characters (`U+202E`, etc.).
- **Local-Only IPC**: Named Pipe uses `PIPE_REJECT_REMOTE_CLIENTS` with a strict `128 KiB` payload cap.

## Development & CI

This repository enforces:
- **AngularJS Commit Convention** (`<type>(<scope>): <subject>`) checked in CI.
- **Strict Linting**: `cargo fmt --all -- --check` and `cargo clippy --all-targets -- -D warnings`.
- **Tests & Audit**: `cargo test --all-targets` and `cargo-deny` advisory/license checks via `.github/workflows/ci.yml`.
