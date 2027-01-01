#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Windows desktop shell for metis (GPUI + Windows API).
//!
//! Startup order:
//! 1. parse benchmark / demo flags and record process load time
//! 2. claim the single-instance mutex (a second launch only wakes the primary)
//! 3. create the Tokio runtime bridge and platform event channel
//! 4. open one hidden GPUI window, convert it into a floating tool window,
//!    place it on the original foreground display and show/focus it

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Application, Bounds, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, px, size,
};
use metis_desktop::metrics::{BenchRecorder, bench_enabled_from_args};
use metis_desktop::platform::PlatformEvent;
use metis_desktop::platform::windows::hotkey::{HotkeyController, spawn_hotkey_pump};
use metis_desktop::platform::windows::single_instance::{SingleInstanceMode, acquire};
use metis_desktop::platform::windows::tray::{
    TrayController, init_com, spawn_menu_pump, spawn_tray_icon_pump,
};
use metis_desktop::platform::windows::window::{
    hwnd_from_window, prepare_hidden_window, process_loading_ms,
};
use metis_desktop::runtime::RuntimeBridge;
use metis_desktop::settings::{DesktopSettings, resolve_app_paths_from_env};
use metis_desktop::state::DemoState;
use metis_desktop::ui::{MetisView, ViewDeps, theme};

fn parse_demo_state(args: &[String]) -> Option<DemoState> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--demo" {
            let state = iter
                .next()
                .and_then(|value| DemoState::from_cli_arg(value))
                .unwrap_or(DemoState::Empty);
            return Some(state);
        } else if let Some(value) = arg.strip_prefix("--demo=") {
            return Some(DemoState::from_cli_arg(value).unwrap_or(DemoState::Empty));
        }
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let bench_enabled =
        bench_enabled_from_args(&args, std::env::var("METIS_BENCH").ok().as_deref());
    #[cfg(all(windows, not(debug_assertions)))]
    if bench_enabled {
        // Re-attach to the launching terminal when running `--bench-startup` or
        // `METIS_BENCH=1` in release mode so stderr benchmark summaries remain
        // visible without spawning a console window on normal launches.
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(
                windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
    let bench = Arc::new(BenchRecorder::new(bench_enabled));
    bench.set_process_loading_ms(process_loading_ms());
    let initial_demo = parse_demo_state(&args);

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<PlatformEvent>();
    // Claim single-instance ownership before any heavy initialisation. A second
    // launch only notifies the primary through the named pipe and exits.
    let mut instance_guard = match acquire() {
        SingleInstanceMode::Primary(guard) => guard,
        SingleInstanceMode::Secondary => {
            eprintln!("[metis] 已有实例在运行，已请求其显示窗口。");
            return;
        }
    };
    instance_guard.start_listener(event_tx.clone());

    let paths = resolve_app_paths_from_env();
    let settings = DesktopSettings::load(&paths).sanitized();
    let runtime = RuntimeBridge::start(event_tx.clone());
    if let Some(error) = runtime.startup_error() {
        eprintln!("[metis] 后端启动失败：{error}");
    }
    let initial_hotkey = runtime.snapshot().hotkey.primary.clone();

    Application::new().run(move |cx: &mut App| {
        init_com();
        let hotkey = Rc::new(RefCell::new(HotkeyController::new(&initial_hotkey)));
        spawn_hotkey_pump(event_tx.clone());

        let tray = match TrayController::new("Metis") {
            Ok(controller) => {
                controller.set_pinned(settings.pinned);
                controller.set_window_visible(false);
                let controller = Rc::new(RefCell::new(controller));
                spawn_menu_pump(event_tx.clone());
                spawn_tray_icon_pump(event_tx.clone());
                Some(controller)
            }
            Err(error) => {
                eprintln!("[metis] 托盘图标初始化失败（窗口与热键继续可用）：{error}");
                None
            }
        };

        let bounds = Bounds::centered(
            None,
            size(
                px(theme::WINDOW_DEFAULT_WIDTH),
                px(theme::WINDOW_DEFAULT_HEIGHT),
            ),
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Metis".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            focus: true,
            // Created hidden; the first show applies the per-display placement
            // through raw Win32 before making the window visible.
            show: false,
            kind: WindowKind::Normal,
            is_movable: true,
            is_resizable: true,
            is_minimizable: false,
            window_min_size: Some(size(
                px(theme::WINDOW_MIN_WIDTH),
                px(theme::WINDOW_MIN_HEIGHT),
            )),
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        };

        let deps = ViewDeps {
            paths,
            settings,
            runtime,
            bench: bench.clone(),
            hotkey,
            tray,
            initial_demo,
            bench_mode: bench_enabled,
        };
        let window_handle = match cx.open_window(options, |window, cx| {
            cx.new(|cx| MetisView::new(window, cx, deps))
        }) {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("[metis] 创建窗口失败：{error}");
                cx.quit();
                return;
            }
        };
        bench.mark_window_created();

        let handle_for_close = window_handle;
        let setup = window_handle.update(cx, |view, window, cx| {
            let raw_hwnd = hwnd_from_window(window)
                .map(|hwnd| hwnd.0 as isize)
                .unwrap_or(0);
            view.set_hwnd(raw_hwnd);
            prepare_hidden_window(raw_hwnd, theme::active_theme().is_dark());
            view.install(window, cx);
            window.on_window_should_close(cx, move |_window, cx| {
                // Native window close / Alt+F4 only hides to the tray; real quit
                // happens exclusively via the system tray menu.
                let _ = handle_for_close.update(cx, |view, window, cx| {
                    view.hide_with_restore(window, cx);
                });
                false
            });
            view.initial_show(window, cx);
        });
        if let Err(error) = setup {
            eprintln!("[metis] 初始化窗口失败：{error}");
            cx.quit();
            return;
        }

        // Single foreground pump for hotkey, tray, second-instance wake and
        // Tokio runtime events (the Phase 2 `AppEvent` contract).
        let handle_for_events = window_handle;
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            let mut receiver = event_rx;
            while let Some(event) = receiver.recv().await {
                if handle_for_events
                    .update(cx, |view, window, cx| {
                        view.handle_platform_event(event, window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    });
}
