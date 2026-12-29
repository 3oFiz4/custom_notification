//! Custom Windows 10/11 Toast Notification Engine.
//!
//! Renders native Windows toast notifications using `tiny-skia` and `softbuffer`
//! with minimal memory overhead, dominant-color icon gradients, Nerd Font icons,
//! smooth spawn/fade animations, and full TOML configurability.

pub mod animation;
pub mod color;
pub mod config;
pub mod font;
pub mod ipc;
pub mod listener;
pub mod render;
pub mod security;
pub mod suppress;
pub mod toast;
#[cfg(windows)]
pub mod window;
