//! Platform integration events shared by the Windows layer, the Tokio
//! runtime bridge and the GPUI UI thread.

use std::time::Instant;

use crate::backend::BackendEvent;
use crate::runtime::UiEvent;

pub mod clipboard;

pub mod windows;

/// Actions triggered from the native tray menu / tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleShowHide,
    TogglePin,
    OpenHotkeySettings,
    Quit,
}

/// Unified event channel consumed by a single GPUI foreground task.
/// Everything stays `Send` so platform threads and the Tokio runtime can post
/// events without touching UI state directly.
#[derive(Debug, Clone)]
pub enum PlatformEvent {
    /// Global hotkey pressed (already debounced for key repeat by the OS
    /// `MOD_NOREPEAT` flag; the UI applies an additional debounce).
    HotkeyPressed { at: Instant },
    /// Native tray menu item or left-click on the tray icon.
    Tray(TrayAction),
    /// A second launch of the app woke this primary instance.
    SecondInstanceWake,
    /// Backend events (snapshots, streaming `AppEvent`s, translation deltas,
    /// connection test results) forwarded from the Tokio runtime bridge.
    Backend(BackendEvent),
    /// Completed background UI command (submit, session switch, settings,
    /// search, ...) delivered from the ordered runtime workers.
    Ui(UiEvent),
}
