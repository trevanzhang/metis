//! System tray icon, native context menu and event forwarding.
//!
//! The tray is created on the main thread so that `tray-icon`'s hidden window
//! shares GPUI's Win32 message loop. Menu and tray icon events arrive on
//! global channels and are forwarded to the application event channel from
//! dedicated listener threads.

use crate::platform::{PlatformEvent, TrayAction};

pub const MENU_ID_TOGGLE: &str = "neogent-toggle";
pub const MENU_ID_PIN: &str = "neogent-pin";
pub const MENU_ID_HOTKEY: &str = "neogent-hotkey";
pub const MENU_ID_QUIT: &str = "neogent-quit";

pub fn action_for_menu_id(id: &str) -> Option<TrayAction> {
    match id {
        MENU_ID_TOGGLE => Some(TrayAction::ToggleShowHide),
        MENU_ID_PIN => Some(TrayAction::TogglePin),
        MENU_ID_HOTKEY => Some(TrayAction::OpenHotkeySettings),
        MENU_ID_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

/// Programmatic 32x32 RGBA tray icon: rounded dark-blue tile with a white
/// ring mark. Pure so it can be asserted in unit tests.
pub fn tray_icon_rgba() -> Vec<u8> {
    const SIZE: i32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let radius = 7.0f32;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = ((y * SIZE + x) * 4) as usize;
            // Rounded rectangle signed distance.
            let cx = (x as f32 + 0.5) - SIZE as f32 / 2.0;
            let cy = (y as f32 + 0.5) - SIZE as f32 / 2.0;
            let qx = cx.abs() - (SIZE as f32 / 2.0 - radius);
            let qy = cy.abs() - (SIZE as f32 / 2.0 - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let inside_rect = outside + qx.max(qy).min(0.0) - radius <= 0.0;
            if !inside_rect {
                continue;
            }
            // Diagonal gradient from deep blue to periwinkle.
            let t = ((x + y) as f32 / (2.0 * SIZE as f32)).clamp(0.0, 1.0);
            let mut r = 47.0 + (110.0 - 47.0) * t;
            let mut g = 75.0 + (139.0 - 75.0) * t;
            let mut b = 216.0 + (255.0 - 216.0) * t;

            // White ring + center dot.
            let dist = (cx * cx + cy * cy).sqrt();
            let ring = (dist - 8.0).abs() <= 1.6;
            let dot = dist <= 2.2;
            if ring || dot {
                r = 245.0;
                g = 247.0;
                b = 255.0;
            }
            rgba[idx] = r as u8;
            rgba[idx + 1] = g as u8;
            rgba[idx + 2] = b as u8;
            rgba[idx + 3] = 255;
        }
    }
    rgba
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
            .name("neogent-tray-menu".into())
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
            .name("neogent-tray-icon".into())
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
