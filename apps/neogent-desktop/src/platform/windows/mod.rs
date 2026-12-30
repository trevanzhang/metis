//! Windows platform integration for neogent-desktop (Phase 1A).
//!
//! - `single_instance`: Named Mutex + Named Pipe wake for second launches.
//! - `hotkey`: global hotkey config parsing, debounce and registration.
//! - `tray`: system tray icon and native menu.
//! - `display`: per-display work-area placement math and monitor queries.
//! - `window`: Win32 focus capture/restore, show/hide, auto-hide predicate.

pub mod display;
pub mod hotkey;
pub mod single_instance;
pub mod tray;
pub mod window;
