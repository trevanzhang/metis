//! metis Windows desktop shell (GPUI + Windows API).
//!
//! The binary entry point is `main.rs`; this library crate exposes the pure
//! logic modules (metrics, markdown, window placement, hotkey parsing, Esc
//! priority, command filtering) so they can be unit tested without opening a
//! window.

pub mod backend;
pub mod credentials;
pub mod markdown;
pub mod metrics;
pub mod settings;
pub mod state;

pub mod platform;

pub mod runtime;

pub mod ui;
