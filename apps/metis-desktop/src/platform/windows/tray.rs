//! System tray icon, native context menu and event forwarding.
//!
//! The tray is created on the main thread so that `tray-icon`'s hidden window
//! shares GPUI's Win32 message loop. Menu and tray icon events arrive on
//! global channels and are forwarded to the application event channel from
//! dedicated listener threads.

use crate::platform::{PlatformEvent, TrayAction};

pub const MENU_ID_TOGGLE: &str = "metis-toggle";
pub const MENU_ID_PIN: &str = "metis-pin";
pub const MENU_ID_HOTKEY: &str = "metis-hotkey";
pub const MENU_ID_QUIT: &str = "metis-quit";

pub fn action_for_menu_id(id: &str) -> Option<TrayAction> {
    match id {
        MENU_ID_TOGGLE => Some(TrayAction::ToggleShowHide),
        MENU_ID_PIN => Some(TrayAction::TogglePin),
        MENU_ID_HOTKEY => Some(TrayAction::OpenHotkeySettings),
        MENU_ID_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

const TRAY_ICON_PNG: &[u8] = include_bytes!("../../../../../assets/branding/metis-tray-32.png");

/// Decode the embedded 32x32 Metis branding PNG into raw RGBA pixels.
/// Pure so it can be asserted in unit tests.
pub fn tray_icon_rgba() -> Vec<u8> {
    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(TRAY_ICON_PNG))
        .expect("embedded metis-tray-32.png must be valid PNG");
    let decoded = image::DynamicImage::from_decoder(decoder)
        .expect("embedded metis-tray-32.png must decode")
        .into_rgba8();
    debug_assert_eq!(decoded.dimensions(), (32, 32));
    decoded.into_raw()
}

#[cfg(target_os = "windows")]
mod runtime {
    use super::*;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    /// Owns the tray icon and its menu items. Main thread only.
    pub struct TrayController {
        tray: TrayIcon,
        toggle_item: MenuItem,
        pin_item: MenuItem,
    }

    impl TrayController {
        pub fn new(tooltip: &str) -> Result<Self, String> {
            let menu = Menu::new();
            let toggle_item = MenuItem::with_id(MENU_ID_TOGGLE, "显示/隐藏", true, None);
            let pin_item = MenuItem::with_id(MENU_ID_PIN, "固定", true, None);
            let hotkey_item = MenuItem::with_id(MENU_ID_HOTKEY, "快捷键设置", true, None);
            let quit_item = MenuItem::with_id(MENU_ID_QUIT, "退出", true, None);
            menu.append(&toggle_item).map_err(|e| e.to_string())?;
            menu.append(&pin_item).map_err(|e| e.to_string())?;
            menu.append(&hotkey_item).map_err(|e| e.to_string())?;
            menu.append(&PredefinedMenuItem::separator())
                .map_err(|e| e.to_string())?;
            menu.append(&quit_item).map_err(|e| e.to_string())?;

            let icon = Icon::from_rgba(tray_icon_rgba(), 32, 32)
                .map_err(|e| format!("无法生成托盘图标：{e}"))?;
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_icon(icon)
                .with_tooltip(tooltip)
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| format!("无法创建托盘图标：{e}"))?;

            Ok(Self {
                tray,
                toggle_item,
                pin_item,
            })
        }

        pub fn set_pinned(&self, pinned: bool) {
            self.pin_item
                .set_text(if pinned { "取消固定" } else { "固定" });
        }

        pub fn set_window_visible(&self, visible: bool) {
            self.toggle_item
                .set_text(if visible { "隐藏" } else { "显示" });
        }

        pub fn set_tooltip(&self, tooltip: &str) {
            let _ = self.tray.set_tooltip(Some(tooltip));
        }
    }

    /// Forward native menu selections into the app event channel.
    pub fn spawn_menu_pump(sender: tokio::sync::mpsc::UnboundedSender<PlatformEvent>) {
        let receiver = MenuEvent::receiver().clone();
        let _ = std::thread::Builder::new()
            .name("metis-tray-menu".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    if let Some(action) = action_for_menu_id(event.id().as_ref()) {
                        let _ = sender.send(PlatformEvent::Tray(action));
                    }
                }
            });
    }

    /// Forward left-click / double-click on the tray icon into the app channel.
    pub fn spawn_tray_icon_pump(sender: tokio::sync::mpsc::UnboundedSender<PlatformEvent>) {
        let receiver = TrayIconEvent::receiver().clone();
        let _ = std::thread::Builder::new()
            .name("metis-tray-icon".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    let toggle = matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    );
                    if toggle {
                        let _ = sender.send(PlatformEvent::Tray(TrayAction::ToggleShowHide));
                    }
                }
            });
    }

    /// Initialize COM for the UI thread; safe to call multiple times.
    pub fn init_com() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
    }
}

#[cfg(target_os = "windows")]
pub use runtime::{TrayController, init_com, spawn_menu_pump, spawn_tray_icon_pump};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_ids_map_to_tray_actions() {
        assert_eq!(
            action_for_menu_id(MENU_ID_TOGGLE),
            Some(TrayAction::ToggleShowHide)
        );
        assert_eq!(action_for_menu_id(MENU_ID_PIN), Some(TrayAction::TogglePin));
        assert_eq!(
            action_for_menu_id(MENU_ID_HOTKEY),
            Some(TrayAction::OpenHotkeySettings)
        );
        assert_eq!(action_for_menu_id(MENU_ID_QUIT), Some(TrayAction::Quit));
        assert_eq!(action_for_menu_id("unknown"), None);
    }

    #[test]
    fn generated_tray_icon_has_expected_shape_and_pixels() {
        let rgba = tray_icon_rgba();
        assert_eq!(rgba.len(), 32 * 32 * 4);
        // Corners transparent, center opaque.
        assert_eq!(rgba[3], 0);
        let center = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(rgba[center + 3], 255);
        let opaque = rgba.chunks_exact(4).filter(|px| px[3] == 255).count();
        assert!(opaque > 100);
    }
}
