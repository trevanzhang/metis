//! Per-display placement math and Win32 monitor queries.
//!
//! All pure geometry is expressed in DIP (96 DPI logical pixels) within a
//! single monitor's coordinate space, so it is independent of the monitor's
//! scale factor and can be unit-tested without a display.

use serde::{Deserialize, Serialize};

pub const DESKTOP_MARGIN_DIP: f32 = 12.0;
pub const WINDOW_DEFAULT_WIDTH: f32 = 480.0;
pub const WINDOW_DEFAULT_HEIGHT: f32 = 720.0;
pub const WINDOW_MIN_WIDTH: f32 = 360.0;
pub const WINDOW_MIN_HEIGHT: f32 = 440.0;
/// A window is considered "still on this monitor" if at least this much of it
/// overlaps the monitor's usable work area (DIP).
pub const MIN_VISIBLE_WIDTH: f32 = 96.0;
pub const MIN_VISIBLE_HEIGHT: f32 = 64.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RectD {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl RectD {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn center(self) -> (f32, f32) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    pub fn intersection(self, other: RectD) -> Option<RectD> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right > left && bottom > top {
            Some(RectD::new(left, top, right - left, bottom - top))
        } else {
            None
        }
    }
}

/// A monitor descriptor. `key` is the stable Win32 device name (e.g. `\\.\DISPLAY1`)
/// used to remember per-display placement across restarts.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorGeometry {
    pub key: String,
    pub primary: bool,
    /// Full monitor rectangle in DIP using this monitor's scale.
    pub monitor: RectD,
    /// Usable work area (excluding taskbar/appbars) in the same coordinates.
    pub work: RectD,
    pub scale: f32,
}

/// Placement remembered per display, relative to the work area's top-left and
/// expressed in DIP so it survives DPI changes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedPlacement {
    pub width: f32,
    pub height: f32,
    pub offset_x: f32,
    pub offset_y: f32,
}

pub fn rect_from_physical_px(left: i32, top: i32, right: i32, bottom: i32, scale: f32) -> RectD {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    RectD::new(
        left as f32 / scale,
        top as f32 / scale,
        (right - left) as f32 / scale,
        (bottom - top) as f32 / scale,
    )
}

pub fn monitor_geometry(
    key: String,
    primary: bool,
    scale: f32,
    monitor_px: (i32, i32, i32, i32),
    work_px: (i32, i32, i32, i32),
) -> MonitorGeometry {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    MonitorGeometry {
        key,
        primary,
        monitor: rect_from_physical_px(
            monitor_px.0,
            monitor_px.1,
            monitor_px.2,
            monitor_px.3,
            scale,
        ),
        work: rect_from_physical_px(work_px.0, work_px.1, work_px.2, work_px.3, scale),
        scale,
    }
}

/// Clamp a desired size to the work area while preserving at least the 12 DIP
/// margin on every side. On very small screens the full work area wins over the
/// nominal minimum size so the window never sticks off-screen.
pub fn fit_size_to_work_area(work: RectD, desired_width: f32, desired_height: f32) -> (f32, f32) {
    let available_width = (work.width - 2.0 * DESKTOP_MARGIN_DIP).max(1.0);
    let available_height = (work.height - 2.0 * DESKTOP_MARGIN_DIP).max(1.0);
    let effective_min_width = WINDOW_MIN_WIDTH.min(available_width);
    let effective_min_height = WINDOW_MIN_HEIGHT.min(available_height);
    let width = desired_width
        .max(effective_min_width)
        .min(available_width)
        .max(1.0);
    let height = desired_height
        .max(effective_min_height)
        .min(available_height)
        .max(1.0);
    (width, height)
}

/// Compute the top-left for a window of `width` x `height` inside the work
/// area, honoring `desired` when given and otherwise centering. The result
/// always keeps at least `DESKTOP_MARGIN_DIP` from every work-area edge (or
/// touches the edge when the window fills the available area).
pub fn clamp_origin_to_work_area(
    work: RectD,
    width: f32,
    height: f32,
    desired: Option<(f32, f32)>,
) -> (f32, f32) {
    let min_x = work.x + DESKTOP_MARGIN_DIP;
    let max_x = (work.right() - DESKTOP_MARGIN_DIP - width).max(min_x);
    let min_y = work.y + DESKTOP_MARGIN_DIP;
    let max_y = (work.bottom() - DESKTOP_MARGIN_DIP - height).max(min_y);
    let (x, y) = desired.unwrap_or_else(|| {
        (
            work.x + (work.width - width) / 2.0,
            work.y + (work.height - height) / 2.0,
        )
    });
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

/// Resolve the window rectangle on a given monitor's work area.
///
/// Without a saved placement the default 480x720 DIP window is centered. With
/// one, its size and relative offset are reused as long as they remain visible
/// inside the work area (clamped with the 12 DIP margin).
pub fn resolve_window_rect(
    work: RectD,
    saved: Option<SavedPlacement>,
    fallback_size: (f32, f32),
) -> RectD {
    let desired_size = saved.map(|s| (s.width, s.height)).unwrap_or(fallback_size);
    let (width, height) = fit_size_to_work_area(work, desired_size.0, desired_size.1);
    let desired_origin = saved.map(|s| {
        (
            work.x + DESKTOP_MARGIN_DIP + s.offset_x,
            work.y + DESKTOP_MARGIN_DIP + s.offset_y,
        )
    });
    let (x, y) = clamp_origin_to_work_area(work, width, height, desired_origin);
    RectD::new(x, y, width, height)
}

/// Convert an existing window rectangle back into a per-display placement.
pub fn placement_from_rect(work: RectD, rect: RectD) -> SavedPlacement {
    SavedPlacement {
        width: rect.width,
        height: rect.height,
        offset_x: rect.x - (work.x + DESKTOP_MARGIN_DIP),
        offset_y: rect.y - (work.y + DESKTOP_MARGIN_DIP),
    }
}

/// Whether enough of `rect` overlaps the monitor's work area to remain usable.
pub fn rect_visible_on_monitor(rect: RectD, monitor: &MonitorGeometry) -> bool {
    let Some(overlap) = rect.intersection(monitor.work) else {
        return false;
    };
    let need_w = MIN_VISIBLE_WIDTH.min(monitor.work.width - 2.0 * DESKTOP_MARGIN_DIP);
    let need_h = MIN_VISIBLE_HEIGHT.min(monitor.work.height - 2.0 * DESKTOP_MARGIN_DIP);
    overlap.width >= need_w.max(1.0) && overlap.height >= need_h.max(1.0)
}

/// Choose the monitor for showing the window:
/// 1. the monitor under the foreground anchor point (the window the user was
///    just looking at), 2. the previously preferred monitor if still present,
/// 3. the primary monitor, 4. the first monitor.
pub fn select_monitor<'a>(
    monitors: &'a [MonitorGeometry],
    anchor_point: Option<(f32, f32)>,
    preferred_key: Option<&str>,
) -> Option<&'a MonitorGeometry> {
    if let Some((x, y)) = anchor_point
        && let Some(found) = monitors
            .iter()
            .find(|m| m.monitor.contains(x, y) || m.work.contains(x, y))
    {
        return Some(found);
    }
    if let Some(key) = preferred_key
        && let Some(found) = monitors.iter().find(|m| m.key == key)
    {
        return Some(found);
    }
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
}

/// Re-homing rule when a monitor disappears: if the current rect is no longer
/// visible on any monitor, clamp it onto the best fallback monitor while
/// preserving its size where possible.
pub fn clamp_rect_to_monitors(
    rect: RectD,
    monitors: &[MonitorGeometry],
    preferred_key: Option<&str>,
) -> (RectD, String) {
    if let Some(current) = monitors.iter().find(|m| rect_visible_on_monitor(rect, m)) {
        let clamped = resolve_window_rect(
            current.work,
            Some(placement_from_rect(current.work, rect)),
            (rect.width, rect.height),
        );
        return (clamped, current.key.clone());
    }
    let Some(target) = select_monitor(monitors, None, preferred_key).or_else(|| monitors.first())
    else {
        return (rect, preferred_key.unwrap_or_default().to_string());
    };
    let (width, height) = fit_size_to_work_area(target.work, rect.width, rect.height);
    let (x, y) = clamp_origin_to_work_area(target.work, width, height, None);
    (RectD::new(x, y, width, height), target.key.clone())
}

// ---------------------------------------------------------------------------
// Win32 queries
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod win32 {
    use super::*;
    use windows::Win32::Foundation::{LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
        MONITOR_DEFAULTTOPRIMARY, MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::core::BOOL;

    fn geometry_from_hmonitor(hmonitor: HMONITOR) -> Option<MonitorGeometry> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        unsafe {
            if !GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
                return None;
            }
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let scale = unsafe {
            if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
                && dpi_x > 0
            {
                dpi_x as f32 / 96.0
            } else {
                1.0
            }
        };
        let name_len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let key = String::from_utf16_lossy(&info.szDevice[..name_len]);
        let primary = (info.monitorInfo.dwFlags & 1) != 0;
        let m = info.monitorInfo.rcMonitor;
        let w = info.monitorInfo.rcWork;
        Some(monitor_geometry(
            key,
            primary,
            scale,
            (m.left, m.top, m.right, m.bottom),
            (w.left, w.top, w.right, w.bottom),
        ))
    }

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = data.0 as *mut Vec<HMONITOR>;
        unsafe {
            (*list).push(hmonitor);
        }
        BOOL(1)
    }

    pub fn enumerate_monitors() -> Vec<MonitorGeometry> {
        let mut handles: Vec<HMONITOR> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_proc),
                LPARAM(&mut handles as *mut _ as _),
            );
        }
        handles
            .into_iter()
            .filter_map(geometry_from_hmonitor)
            .collect()
    }

    pub fn monitor_for_window(hwnd: windows::Win32::Foundation::HWND) -> Option<MonitorGeometry> {
        let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmonitor.is_invalid() {
            return None;
        }
        geometry_from_hmonitor(hmonitor)
    }

    pub fn primary_monitor() -> Option<MonitorGeometry> {
        let hmonitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        if hmonitor.is_invalid() {
            return None;
        }
        geometry_from_hmonitor(hmonitor)
    }

    pub fn monitor_for_point(x: i32, y: i32) -> Option<MonitorGeometry> {
        let hmonitor = unsafe {
            MonitorFromPoint(
                POINT { x, y },
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
            )
        };
        if hmonitor.is_invalid() {
            return None;
        }
        geometry_from_hmonitor(hmonitor)
    }
}

#[cfg(target_os = "windows")]
pub use win32::{enumerate_monitors, monitor_for_point, monitor_for_window, primary_monitor};

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> RectD {
        RectD::new(0.0, 0.0, 1920.0, 1040.0)
    }

    #[test]
    fn default_window_is_centered_with_margin() {
        let rect = resolve_window_rect(work(), None, (WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT));
        assert_eq!(rect.width, 480.0);
        assert_eq!(rect.height, 720.0);
        assert_eq!(rect.x, (1920.0 - 480.0) / 2.0);
        assert_eq!(rect.y, (1040.0 - 720.0) / 2.0);
        assert!(rect.x >= DESKTOP_MARGIN_DIP);
        assert!(rect.y >= DESKTOP_MARGIN_DIP);
        assert!(rect.right() <= 1920.0 - DESKTOP_MARGIN_DIP);
        assert!(rect.bottom() <= 1040.0 - DESKTOP_MARGIN_DIP);
    }

    #[test]
    fn minimum_size_is_respected_and_margin_kept() {
        let work = RectD::new(100.0, 50.0, 1280.0, 680.0);
        let rect = resolve_window_rect(
            work,
            Some(SavedPlacement {
                width: 100.0,
                height: 100.0,
                offset_x: 5000.0,
                offset_y: 5000.0,
            }),
            (480.0, 720.0),
        );
        assert_eq!(rect.width, WINDOW_MIN_WIDTH);
        assert_eq!(rect.height, WINDOW_MIN_HEIGHT);
        assert!(rect.x >= work.x + DESKTOP_MARGIN_DIP);
        assert!(rect.y >= work.y + DESKTOP_MARGIN_DIP);
        assert!(rect.right() <= work.right() - DESKTOP_MARGIN_DIP + 0.001);
        assert!(rect.bottom() <= work.bottom() - DESKTOP_MARGIN_DIP + 0.001);
    }

    #[test]
    fn small_work_area_prioritizes_full_visibility() {
        let tiny = RectD::new(0.0, 0.0, 320.0, 240.0);
        let rect = resolve_window_rect(tiny, None, (WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT));
        assert_eq!(rect.width, 320.0 - 2.0 * DESKTOP_MARGIN_DIP);
        assert_eq!(rect.height, 240.0 - 2.0 * DESKTOP_MARGIN_DIP);
        assert_eq!(rect.x, DESKTOP_MARGIN_DIP);
        assert_eq!(rect.y, DESKTOP_MARGIN_DIP);

        let tiny2 = RectD::new(0.0, 0.0, 20.0, 14.0);
        let rect = resolve_window_rect(tiny2, None, (480.0, 720.0));
        assert!(rect.x >= 0.0 && rect.y >= 0.0);
        assert!(rect.width > 0.0 && rect.height > 0.0);
        assert!(rect.right() <= 20.0);
        assert!(rect.bottom() <= 14.0);
    }

    #[test]
    fn saved_placement_roundtrips_relative_to_work_area() {
        let work = RectD::new(-1920.0, 120.0, 1920.0, 1040.0);
        let saved = SavedPlacement {
            width: 520.0,
            height: 640.0,
            offset_x: 40.0,
            offset_y: 30.0,
        };
        let rect = resolve_window_rect(work, Some(saved), (480.0, 720.0));
        assert_eq!(
            rect,
            RectD::new(-1920.0 + 12.0 + 40.0, 120.0 + 12.0 + 30.0, 520.0, 640.0)
        );
        let back = placement_from_rect(work, rect);
        assert!((back.width - saved.width).abs() < 0.001);
        assert!((back.offset_x - saved.offset_x).abs() < 0.001);
        assert!((back.offset_y - saved.offset_y).abs() < 0.001);
    }

    #[test]
    fn monitor_scaling_converts_physical_rect_to_dip() {
        let geo = monitor_geometry(
            "\\\\.\\DISPLAY1".into(),
            true,
            1.5,
            (0, 0, 2880, 1620),
            (0, 0, 2880, 1560),
        );
        assert_eq!(geo.monitor, RectD::new(0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(geo.work, RectD::new(0.0, 0.0, 1920.0, 1040.0));
        let rect = resolve_window_rect(geo.work, None, (480.0, 720.0));
        assert_eq!(rect.width, 480.0);
        assert!(rect.right() <= geo.work.right() - 12.0);
    }

    #[test]
    fn select_monitor_prefers_anchor_then_preferred_then_primary() {
        let monitors = vec![
            MonitorGeometry {
                key: "\\\\.\\DISPLAY1".into(),
                primary: true,
                monitor: RectD::new(0.0, 0.0, 1920.0, 1080.0),
                work: RectD::new(0.0, 0.0, 1920.0, 1040.0),
                scale: 1.0,
            },
            MonitorGeometry {
                key: "\\\\.\\DISPLAY2".into(),
                primary: false,
                monitor: RectD::new(1920.0, 0.0, 2560.0, 1440.0),
                work: RectD::new(1920.0, 0.0, 2560.0, 1400.0),
                scale: 1.5,
            },
        ];
        assert_eq!(
            select_monitor(&monitors, Some((2500.0, 400.0)), Some("\\\\.\\DISPLAY1"))
                .unwrap()
                .key,
            "\\\\.\\DISPLAY2"
        );
        assert_eq!(
            select_monitor(&monitors, None, Some("\\\\.\\DISPLAY2"))
                .unwrap()
                .key,
            "\\\\.\\DISPLAY2"
        );
        assert_eq!(
            select_monitor(&monitors, None, None).unwrap().key,
            "\\\\.\\DISPLAY1"
        );
        assert_eq!(
            select_monitor(&monitors, Some((99999.0, 99999.0)), Some("missing"))
                .unwrap()
                .key,
            "\\\\.\\DISPLAY1"
        );
    }

    #[test]
    fn removed_monitor_clamps_window_back_to_visible_area() {
        let monitors = vec![MonitorGeometry {
            key: "\\\\.\\DISPLAY1".into(),
            primary: true,
            monitor: RectD::new(0.0, 0.0, 1920.0, 1080.0),
            work: RectD::new(0.0, 0.0, 1920.0, 1040.0),
            scale: 1.0,
        }];
        // Window was on a second monitor at x=2000 that has been unplugged.
        let offscreen = RectD::new(2200.0, 100.0, 480.0, 720.0);
        assert!(!rect_visible_on_monitor(offscreen, &monitors[0]));
        let (clamped, key) = clamp_rect_to_monitors(offscreen, &monitors, None);
        assert_eq!(key, "\\\\.\\DISPLAY1");
        assert!(rect_visible_on_monitor(clamped, &monitors[0]));
        assert!(clamped.x >= DESKTOP_MARGIN_DIP);
        assert!(clamped.right() <= 1920.0 - DESKTOP_MARGIN_DIP + 0.001);
        assert_eq!(clamped.width, 480.0);
        assert_eq!(clamped.height, 720.0);

        // Sliver visible (10px) is also re-homed.
        let sliver = RectD::new(1910.0, 100.0, 480.0, 720.0);
        assert!(!rect_visible_on_monitor(sliver, &monitors[0]));
        let (clamped, _) = clamp_rect_to_monitors(sliver, &monitors, None);
        assert!(rect_visible_on_monitor(clamped, &monitors[0]));
    }

    #[test]
    fn visible_window_is_kept_and_clamped_with_margin() {
        let monitors = vec![MonitorGeometry {
            key: "\\\\.\\DISPLAY1".into(),
            primary: true,
            monitor: RectD::new(0.0, 0.0, 1920.0, 1080.0),
            work: RectD::new(0.0, 0.0, 1920.0, 1040.0),
            scale: 1.0,
        }];
        let rect = RectD::new(100.0, 50.0, 480.0, 720.0);
        let (clamped, _) = clamp_rect_to_monitors(rect, &monitors, None);
        assert_eq!(clamped, rect);
    }
}
