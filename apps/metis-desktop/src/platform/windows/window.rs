//! Win32 window lifecycle helpers: foreground capture/restore, click-away
//! auto-hide decisions, show/hide without destroying the GPUI window,
//! per-display placement application and default-browser URL opening.

use super::display::{
    MonitorGeometry, RectD, SavedPlacement, clamp_rect_to_monitors, enumerate_monitors,
    placement_from_rect, rect_visible_on_monitor, resolve_window_rect,
};

/// Foreground window captured right before showing the floating window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForegroundSnapshot {
    /// Raw HWND address.
    pub hwnd: isize,
    pub process_id: u32,
}

/// Pure decision: restore focus to the captured window only when it still
/// exists, is visible, still belongs to the same process, and belongs to a
/// different process than ours. Destroyed or reused HWNDs are ignored
/// silently so there is no focus-thrashing loop.
pub fn should_restore_foreground(
    target_hwnd: isize,
    target_process_id: u32,
    current_self_process_id: u32,
    window_exists: bool,
    window_visible: bool,
    window_current_process_id: u32,
) -> bool {
    target_hwnd != 0
        && window_exists
        && window_visible
        && target_process_id != 0
        && target_process_id != current_self_process_id
        && window_current_process_id == target_process_id
}

/// Pure decision: should the window auto-hide on losing activation?
///
/// - Pinned windows never auto-hide.
/// - Hidden windows stay hidden.
/// - A null foreground window (desktop transition) does not hide.
/// - A foreground window in our own process (tray menu, popups, in-window
///   overlays) does not hide.
/// - IME candidate / input host processes do not hide the window.
/// - Any other process means the user clicked away, so hide (without stealing
///   focus back).
pub fn should_auto_hide_on_blur(
    pinned: bool,
    window_visible: bool,
    foreground_hwnd: isize,
    foreground_process_id: Option<u32>,
    self_process_id: u32,
    foreground_process_name: Option<&str>,
) -> bool {
    if pinned || !window_visible || foreground_hwnd == 0 {
        return false;
    }
    let Some(pid) = foreground_process_id else {
        return false;
    };
    if pid == 0 || pid == self_process_id {
        return false;
    }
    if let Some(name) = foreground_process_name
        && is_ime_or_input_process(name)
    {
        return false;
    }
    true
}

/// Process names that implement Windows IME composition/candidate UI. The
/// candidate window belongs to the input method, not the user clicking away.
pub fn is_ime_or_input_process(name: &str) -> bool {
    let base = name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "textinputhost.exe"
            | "ctfmon.exe"
            | "chsime.exe"
            | "chtime.exe"
            | "microsoft.ime.exe"
            | "imewnd.exe"
            | "tabtip.exe"
            | "inputpersonalization.exe"
    ) || base.contains("ime") && base.ends_with(".exe")
}

/// Whether the URL can be handed to the default browser.
pub fn is_external_url_allowed(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && !lower.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[cfg(target_os = "windows")]
mod win32 {
    use super::*;
    use windows::Win32::Foundation::{COLORREF, CloseHandle, FILETIME, HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DwmSetWindowAttribute,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, SetFocus, VIRTUAL_KEY, VK_MENU,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GCLP_HICON, GCLP_HICONSM, GWL_EXSTYLE, GWL_STYLE, GetForegroundWindow, GetSystemMetrics,
        GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_TOP, ICON_BIG, ICON_SMALL,
        IMAGE_ICON, IsIconic, IsWindow, IsWindowVisible, LR_DEFAULTSIZE, LR_SHARED, LoadImageW,
        SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_HIDE, SW_RESTORE, SW_SHOWNORMAL,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
        SendMessageW, SetClassLongPtrW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETICON, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    };
    use windows::core::{HSTRING, PCWSTR};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    pub fn hwnd_from_raw(raw: isize) -> HWND {
        HWND(raw as *mut core::ffi::c_void)
    }

    pub fn hwnd_raw(hwnd: HWND) -> isize {
        hwnd.0 as isize
    }

    /// Extract the native HWND from a GPUI window through `HasWindowHandle`.
    pub fn hwnd_from_window(window: &gpui::Window) -> Option<HWND> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(hwnd_from_raw(win32.hwnd.get())),
            _ => None,
        }
    }

    pub fn own_process_id() -> u32 {
        unsafe { GetCurrentProcessId() }
    }

    pub fn capture_foreground_target() -> Option<ForegroundSnapshot> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == GetCurrentProcessId() {
                return None;
            }
            Some(ForegroundSnapshot {
                hwnd: hwnd_raw(hwnd),
                process_id: pid,
            })
        }
    }

    /// Restore focus to the previously captured foreground window if it is
    /// still valid. Returns true when `SetForegroundWindow` was attempted.
    pub fn restore_foreground(snapshot: ForegroundSnapshot) -> bool {
        if snapshot.hwnd == 0 {
            return false;
        }
        unsafe {
            let hwnd = hwnd_from_raw(snapshot.hwnd);
            let exists = IsWindow(Some(hwnd)).as_bool();
            let visible = IsWindowVisible(hwnd).as_bool();
            let mut current_pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut current_pid));
            if !should_restore_foreground(
                snapshot.hwnd,
                snapshot.process_id,
                GetCurrentProcessId(),
                exists,
                visible,
                current_pid,
            ) {
                return false;
            }
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
            true
        }
    }

    fn foreground_process_name(pid: u32) -> Option<String> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buffer = [0u16; 512];
            let mut len = buffer.len() as u32;
            let result = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(handle);
            result.ok()?;
            let path = String::from_utf16_lossy(&buffer[..len as usize]);
            let name = path.rsplit(['\\', '/']).next().unwrap_or(&path);
            Some(name.to_string())
        }
    }

    /// Live check used by the blur auto-hide timer.
    pub fn should_hide_now(pinned: bool, window_visible: bool) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            let fg_raw = if fg.0.is_null() { 0 } else { hwnd_raw(fg) };
            let mut pid = 0u32;
            if !fg.0.is_null() {
                GetWindowThreadProcessId(fg, Some(&mut pid));
            }
            let name = if pid != 0 && pid != GetCurrentProcessId() {
                foreground_process_name(pid)
            } else {
                None
            };
            should_auto_hide_on_blur(
                pinned,
                window_visible,
                fg_raw,
                (pid != 0).then_some(pid),
                GetCurrentProcessId(),
                name.as_deref(),
            )
        }
    }

    pub fn is_window_visible(hwnd: HWND) -> bool {
        unsafe { IsWindowVisible(hwnd).as_bool() }
    }

    /// Hide without destroying the window, so the next hotkey wake keeps the
    /// GPUI view, draft, conversation and renderer warm.
    pub fn hide_window(hwnd: HWND) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }

    /// Keep the taskbar / Alt-Tab entry while the window is visible (removing
    /// `WS_EX_TOOLWINDOW` and setting `WS_EX_APPWINDOW`; hiding via `SW_HIDE`
    /// automatically removes the taskbar button until the next show), and strip
    /// maximize/minimize boxes while keeping `WS_THICKFRAME` for resizing.
    pub fn configure_floating_window(hwnd: HWND) {
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let current = WINDOW_EX_STYLE(ex as u32);
            let updated = (current & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW;
            if updated != current {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated.0 as isize);
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let current_style = WINDOW_STYLE(style as u32);
            let updated_style = current_style & !(WS_MAXIMIZEBOX | WS_MINIMIZEBOX);
            if updated_style != current_style {
                SetWindowLongPtrW(hwnd, GWL_STYLE, updated_style.0 as isize);
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    /// Show and foreground the window without going through GPUI's
    /// `activate_window`: GPUI 0.2.2 remembers a deferred `initial_placement`
    /// for windows opened hidden and would overwrite our per-display DIP
    /// placement on the first activation.
    pub fn show_and_focus(hwnd: HWND, _window: &gpui::Window) {
        unsafe {
            apply_window_icon(hwnd);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            }
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetForegroundWindow(hwnd);
            if GetForegroundWindow() != hwnd {
                // Tap Alt to satisfy the Windows foreground lock.
                let inputs = [
                    INPUT {
                        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(VK_MENU.0),
                                wScan: 0,
                                dwFlags: Default::default(),
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    },
                    INPUT {
                        r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(VK_MENU.0),
                                wScan: 0,
                                dwFlags: KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    },
                ];
                SendInput(&inputs, core::mem::size_of::<INPUT>() as i32);
                let _ = SetForegroundWindow(hwnd);
            }
            let _ = SetFocus(Some(hwnd));
        }
    }

    /// Bind the embedded multi-size `metis.ico` (Win32 resource ID 1) to both
    /// small and large window & class icons so the taskbar, Alt-Tab switcher,
    /// and window frame consistently display the Metis icon.
    pub fn apply_window_icon(hwnd: HWND) {
        if hwnd.0.is_null() {
            return;
        }
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return;
            };
            let icon_res = windows::core::PCWSTR(std::ptr::without_provenance::<u16>(1));
            let small_w = GetSystemMetrics(SM_CXSMICON).max(16);
            let small_h = GetSystemMetrics(SM_CYSMICON).max(16);
            if let Ok(small) = LoadImageW(
                Some(module.into()),
                icon_res,
                IMAGE_ICON,
                small_w,
                small_h,
                LR_SHARED,
            ) {
                let raw = small.0 as isize;
                let _ = SetClassLongPtrW(hwnd, GCLP_HICONSM, raw);
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(raw)),
                );
            }
            let big_w = GetSystemMetrics(SM_CXICON).max(32);
            let big_h = GetSystemMetrics(SM_CYICON).max(32);
            if let Ok(big) = LoadImageW(
                Some(module.into()),
                icon_res,
                IMAGE_ICON,
                big_w,
                big_h,
                LR_DEFAULTSIZE | LR_SHARED,
            ) {
                let raw = big.0 as isize;
                let _ = SetClassLongPtrW(hwnd, GCLP_HICON, raw);
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(raw)),
                );
            }
        }
    }

    /// Apply native DWM chrome matching the resolved Metis theme: keep the
    /// native rounded corner mask and immersive frame mode in sync so GPUI's
    /// square client canvas fills 100% of the rounded window with no corner
    /// wedges or double borders. Failures on older Windows are ignored.
    pub fn apply_dwm_window_chrome(hwnd: HWND, is_dark: bool) {
        if hwnd.0.is_null() {
            return;
        }
        unsafe {
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const core::ffi::c_void,
                core::mem::size_of_val(&corner) as u32,
            );
            // Win32 BOOL is a 4-byte int; windows 0.61 does not re-export it here.
            let dark: i32 = if is_dark { 1 } else { 0 };
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const core::ffi::c_void,
                core::mem::size_of_val(&dark) as u32,
            );
            // COLORREF is 0x00BBGGRR: subtle neutral frame borders matched to
            // Obsidian (dark) and Ceramic (light) G5 borders.
            let border_color = if is_dark {
                COLORREF(0x0036_2F2B)
            } else {
                COLORREF(0x00DEDAD8)
            };
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &border_color as *const _ as *const core::ffi::c_void,
                core::mem::size_of_val(&border_color) as u32,
            );
        }
    }

    /// One-shot setup for a freshly created hidden GPUI window given its raw
    /// HWND address.
    pub fn prepare_hidden_window(raw_hwnd: isize, is_dark: bool) {
        if raw_hwnd != 0 {
            let hwnd = hwnd_from_raw(raw_hwnd);
            configure_floating_window(hwnd);
            apply_window_icon(hwnd);
            apply_dwm_window_chrome(hwnd, is_dark);
        }
    }

    pub fn get_window_rect_px(hwnd: HWND) -> Option<RectD> {
        let mut rect = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut rect).ok()?;
        }
        Some(RectD::new(
            rect.left as f32,
            rect.top as f32,
            (rect.right - rect.left) as f32,
            (rect.bottom - rect.top) as f32,
        ))
    }

    /// Apply a DIP rectangle computed inside `monitor`'s coordinate space,
    /// converting to physical pixels for `SetWindowPos`.
    pub fn apply_dip_rect(hwnd: HWND, monitor: &MonitorGeometry, rect: RectD) {
        let scale = if monitor.scale > 0.0 {
            monitor.scale
        } else {
            1.0
        };
        let x = (rect.x * scale).round() as i32;
        let y = (rect.y * scale).round() as i32;
        let w = (rect.width * scale).round().max(1.0) as i32;
        let h = (rect.height * scale).round().max(1.0) as i32;
        unsafe {
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    pub fn current_monitor(hwnd: HWND) -> Option<MonitorGeometry> {
        super::super::display::monitor_for_window(hwnd)
    }

    /// Persistable snapshot of where the window currently is relative to its
    /// monitor's work area.
    pub fn snapshot_placement(hwnd: HWND) -> Option<(String, SavedPlacement)> {
        let monitor = current_monitor(hwnd)?;
        let rect_px = get_window_rect_px(hwnd)?;
        let scale = if monitor.scale > 0.0 {
            monitor.scale
        } else {
            1.0
        };
        let rect_dip = RectD::new(
            rect_px.x / scale,
            rect_px.y / scale,
            rect_px.width / scale,
            rect_px.height / scale,
        );
        Some((
            monitor.key.clone(),
            placement_from_rect(monitor.work, rect_dip),
        ))
    }

    /// Choose target monitor (foreground anchor), resolve saved placement and
    /// return the DIP rectangle to apply. Kept here so view/main share the
    /// exact same rule.
    pub fn resolve_show_rect(
        foreground_anchor_point: Option<(f32, f32)>,
        preferred_key: Option<&str>,
        saved: Option<SavedPlacement>,
    ) -> Option<(MonitorGeometry, RectD)> {
        let monitors = enumerate_monitors();
        let monitor = super::super::display::select_monitor(
            &monitors,
            foreground_anchor_point,
            preferred_key,
        )?;
        let rect = resolve_window_rect(
            monitor.work,
            saved,
            (
                super::super::display::WINDOW_DEFAULT_WIDTH,
                super::super::display::WINDOW_DEFAULT_HEIGHT,
            ),
        );
        Some((monitor.clone(), rect))
    }

    /// Foreground monitor description (used on wake to choose the display the
    /// user is currently looking at).
    pub fn foreground_monitor() -> Option<MonitorGeometry> {
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.0.is_null()
                && let Some(monitor) = super::super::display::monitor_for_window(fg)
            {
                return Some(monitor);
            }
        }
        super::super::display::primary_monitor()
    }

    /// Keep the window on a connected monitor after display topology changes.
    /// Returns true when the window had to be moved/clamped.
    pub fn ensure_window_visible(hwnd: HWND, preferred_key: Option<&str>) -> bool {
        let Some(rect_px) = get_window_rect_px(hwnd) else {
            return false;
        };
        let Some(monitor) = current_monitor(hwnd) else {
            return false;
        };
        let scale = if monitor.scale > 0.0 {
            monitor.scale
        } else {
            1.0
        };
        let rect_dip = RectD::new(
            rect_px.x / scale,
            rect_px.y / scale,
            rect_px.width / scale,
            rect_px.height / scale,
        );
        let monitors = enumerate_monitors();
        if rect_visible_on_monitor(rect_dip, &monitor) {
            // Still visible on its current monitor, just honor margins.
            let clamped = resolve_window_rect(
                monitor.work,
                Some(placement_from_rect(monitor.work, rect_dip)),
                (rect_dip.width, rect_dip.height),
            );
            if (clamped.x - rect_dip.x).abs() > 1.0
                || (clamped.y - rect_dip.y).abs() > 1.0
                || (clamped.width - rect_dip.width).abs() > 1.0
                || (clamped.height - rect_dip.height).abs() > 1.0
            {
                apply_dip_rect(hwnd, &monitor, clamped);
                return true;
            }
            return false;
        }
        let (clamped, key) = clamp_rect_to_monitors(rect_dip, &monitors, preferred_key);
        if let Some(target) = monitors.iter().find(|m| m.key == key) {
            apply_dip_rect(hwnd, target, clamped);
            return true;
        }
        false
    }

    /// Apply a placement while hidden and show/activate the window.
    pub fn place_show_focus(
        hwnd: HWND,
        window: &gpui::Window,
        monitor: &MonitorGeometry,
        rect: RectD,
    ) {
        apply_dip_rect(hwnd, monitor, rect);
        // Re-apply once after Windows finishes any WM_DPICHANGED handling on
        // the target monitor; GPUI processes the message synchronously, so
        // the DPI for the window is now the target monitor's DPI.
        let current_scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0;
        if current_scale > 0.0 && (current_scale - monitor.scale).abs() > 0.01 {
            let corrected = RectD::new(
                rect.x * monitor.scale / current_scale,
                rect.y * monitor.scale / current_scale,
                rect.width,
                rect.height,
            );
            apply_dip_rect(hwnd, &monitor_for_window_or(hwnd, monitor), corrected);
        }
        show_and_focus(hwnd, window);
    }

    fn monitor_for_window_or(hwnd: HWND, fallback: &MonitorGeometry) -> MonitorGeometry {
        current_monitor(hwnd).unwrap_or_else(|| fallback.clone())
    }

    /// Open an http(s) URL with the system default browser. Returns false for
    /// disallowed schemes or ShellExecute failures.
    pub fn open_external_url(url: &str) -> bool {
        if !is_external_url_allowed(url) {
            return false;
        }
        let verb = HSTRING::from("open");
        let target = HSTRING::from(url);
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        result.0 as isize > 32
    }

    /// Open a local file or directory with the system default handler.
    pub fn open_local_path(path: &std::path::Path) -> Result<(), String> {
        let verb = HSTRING::from("open");
        let target = HSTRING::from(path.to_string_lossy().as_ref());
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize > 32 {
            Ok(())
        } else {
            Err(format!("无法打开路径：{}", path.display()))
        }
    }

    /// Milliseconds elapsed since this process was created (the portion of
    /// cold start spent in OS loader / runtime bootstrap before `main`).
    pub fn process_loading_ms() -> f64 {
        unsafe {
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            if GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .is_err()
            {
                return 0.0;
            }
            let now = GetSystemTimeAsFileTime();
            let ft = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
            let created = ft(creation) as i128;
            let current = ft(now) as i128;
            ((current - created).max(0) as f64) / 10_000.0
        }
    }
}

#[cfg(target_os = "windows")]
pub use win32::{
    apply_dip_rect, apply_dwm_window_chrome, capture_foreground_target, configure_floating_window,
    current_monitor, ensure_window_visible, foreground_monitor, get_window_rect_px, hide_window,
    hwnd_from_raw, hwnd_from_window, is_window_visible, open_external_url, open_local_path,
    own_process_id, place_show_focus, prepare_hidden_window, process_loading_ms, resolve_show_rect,
    restore_foreground, should_hide_now, show_and_focus, snapshot_placement,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_focus_only_for_valid_foreign_window() {
        assert!(should_restore_foreground(100, 42, 7, true, true, 42));
        // Destroyed window: silently ignore.
        assert!(!should_restore_foreground(100, 42, 7, false, true, 42));
        // Hidden/minimized-to-hidden window.
        assert!(!should_restore_foreground(100, 42, 7, true, false, 42));
        // HWND was reused by another process.
        assert!(!should_restore_foreground(100, 42, 7, true, true, 99));
        // Target disappeared / belongs to ourselves / null handle.
        assert!(!should_restore_foreground(100, 42, 7, true, true, 0));
        assert!(!should_restore_foreground(0, 42, 7, true, true, 42));
        assert!(!should_restore_foreground(100, 7, 7, true, true, 7));
    }

    #[test]
    fn auto_hide_respects_pin_own_process_ime_and_click_away() {
        let self_pid = 7;
        // Clicked into another app: hide.
        assert!(should_auto_hide_on_blur(
            false,
            true,
            555,
            Some(42),
            self_pid,
            Some("EXCEL.EXE")
        ));
        // Pinned: never hide.
        assert!(!should_auto_hide_on_blur(
            true,
            true,
            555,
            Some(42),
            self_pid,
            Some("EXCEL.EXE")
        ));
        // Already hidden.
        assert!(!should_auto_hide_on_blur(
            false,
            false,
            555,
            Some(42),
            self_pid,
            Some("EXCEL.EXE")
        ));
        // Own process (tray menu / in-window popup).
        assert!(!should_auto_hide_on_blur(
            false,
            true,
            555,
            Some(self_pid),
            self_pid,
            Some("metis-desktop.exe")
        ));
        // IME candidate window / input host.
        assert!(!should_auto_hide_on_blur(
            false,
            true,
            555,
            Some(99),
            self_pid,
            Some("TextInputHost.exe")
        ));
        assert!(!should_auto_hide_on_blur(
            false,
            true,
            555,
            Some(99),
            self_pid,
            Some("ChsIME.exe")
        ));
        // Null foreground / unknown process: don't hide.
        assert!(!should_auto_hide_on_blur(
            false,
            true,
            0,
            Some(42),
            self_pid,
            Some("EXCEL.EXE")
        ));
        assert!(!should_auto_hide_on_blur(
            false, true, 555, None, self_pid, None
        ));
    }

    #[test]
    fn ime_process_detection_handles_paths_and_case() {
        assert!(is_ime_or_input_process(
            "C:\\Windows\\System32\\TextInputHost.exe"
        ));
        assert!(is_ime_or_input_process("ctfmon.exe"));
        assert!(is_ime_or_input_process("ChsIME.EXE"));
        assert!(!is_ime_or_input_process("EXCEL.EXE"));
        assert!(!is_ime_or_input_process("chrome.exe"));
    }

    #[test]
    fn external_urls_are_limited_to_http_and_https() {
        assert!(is_external_url_allowed("https://example.com/fof-survey"));
        assert!(is_external_url_allowed("http://example.com"));
        assert!(!is_external_url_allowed(
            "file:///C:/Windows/System32/calc.exe"
        ));
        assert!(!is_external_url_allowed("javascript:alert(1)"));
        assert!(!is_external_url_allowed("https://example.com/a b"));
        assert!(!is_external_url_allowed(""));
    }
}
