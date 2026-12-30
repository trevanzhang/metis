//! Platform integration events shared by the Windows layer, the Tokio
//! runtime bridge and the GPUI UI thread.

use std::time::Instant;

use neogent_core::AppEvent;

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
    /// Phase 2 `AppEvent` forwarded from the Tokio runtime bridge (Phase 1A
    /// emits local-echo equivalents with the same contract shape).
    Runtime(AppEvent),
    /// Bridge-level failure that is not an `AppEvent`.
    RuntimeError { run_id: String, message: String },
}
