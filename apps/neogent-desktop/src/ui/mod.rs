//! GPUI root view for the neogent Windows floating window.
//!
//! One `NeogentView` owns the whole window: top bar, welcome page, conversation
//! stream, composer, command menu, temporary cards and popup menus. The view
//! also implements `EntityInputHandler` so the native Windows IME (Microsoft
//! Pinyin, etc.) composes directly into the composer.

pub mod input;
pub mod markdown_view;
pub mod text_layout;
pub mod theme;

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, EntityInputHandler, FocusHandle,
    Focusable, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Render, ScrollDelta, ScrollHandle, ScrollWheelEvent, SharedString, Subscription, Task,
    UTF16Selection, Window, WindowControlArea, div, linear_color_stop, linear_gradient, point,
    prelude::*, px, rgba,
};
use neogent_core::{AppEvent, AppEventKind, AppPaths, MessageRole, RunStatus, ToolPhase};

use crate::metrics::{BenchRecorder, WakeTrace};
use crate::platform::windows::display::resolve_window_rect;
use crate::platform::windows::hotkey::{
    HOTKEY_PRESETS, HotkeyConfig, HotkeyController, HotkeyDebouncer, HotkeyStatus,
};
use crate::platform::windows::tray::TrayController;
use crate::platform::windows::window::{
    ForegroundSnapshot, capture_foreground_target, ensure_window_visible, foreground_monitor,
    hide_window, hwnd_from_raw, open_external_url, place_show_focus, restore_foreground,
    should_hide_now, show_and_focus, snapshot_placement,
};
use crate::platform::{PlatformEvent, TrayAction};
use crate::runtime::RuntimeBridge;
use crate::settings::{DesktopSettings, PLACEHOLDER_MODEL_NAME};
use crate::state::{
    CommandEntry, DemoState, DisplayMessage, EnterAction, EscContext, EscOutcome,
    FICTIONAL_LONG_DRAFT, QueueModel, ReadingState, ResumeSession, TextSelection,
    apply_stream_delta, command_menu_entries, command_menu_open, fictional_resume_messages,
    fictional_resume_sessions, fictional_running_messages, parse_command_input, resolve_enter,
    resolve_esc, should_show_welcome,
};

use input::{
    InputElement, InputLayout, InputState, build_input_layout, byte_offset_for_mouse,
    input_text_width, utf8_from_utf16, utf16_from_utf8,
};
use markdown_view::{markdown_plain_blocks, render_markdown_blocks};
use theme::{
    MONO_FONT, OUTER_PADDING, TOP_BAR_HEIGHT, UI_FONT, accent, accent_border, accent_soft, bg_top,
    border, danger, divider, gradient_end, gradient_start, popup_bg, popup_border, surface,
    surface_hover, surface_raised, text_muted, text_primary, text_secondary, tooltip, user_bubble,
    warning, warning_bg,
};

const INPUT_PLACEHOLDER: &str = "输入消息，或按 / 查看命令";
const MODEL_CHIP_WIDTH: f32 = 128.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporaryCard {
    Translate,
    Tasks,
    Resume,
    Settings,
}

/// Dependencies handed to the view by `main` once the platform services and
/// Tokio bridge are running.
pub struct ViewDeps {
    pub paths: AppPaths,
    pub settings: DesktopSettings,
    pub runtime: RuntimeBridge,
    pub bench: Arc<BenchRecorder>,
    pub hotkey: Rc<RefCell<HotkeyController>>,
    pub tray: Option<Rc<RefCell<TrayController>>>,
    pub initial_demo: DemoState,
    pub bench_mode: bool,
}

type MoreMenuAction = Box<dyn Fn(&mut NeogentView, &mut Window, &mut Context<NeogentView>)>;

pub struct NeogentView {
    paths: AppPaths,
    settings: DesktopSettings,
    runtime: RuntimeBridge,
    bench: Arc<BenchRecorder>,
    hotkey: Rc<RefCell<HotkeyController>>,
    tray: Option<Rc<RefCell<TrayController>>>,
    bench_mode: bool,
    hwnd: isize,
    window_visible: bool,
    window_focused: bool,
    quit_requested: bool,
    focus_handle: FocusHandle,

    input: InputState,
    input_layout: Option<InputLayout>,
    input_bounds: Option<Bounds<Pixels>>,
    composer_before_edit: Option<String>,

    messages: Vec<DisplayMessage>,
    fictional_sessions: Vec<ResumeSession>,
    demo_state: DemoState,
    session_id: String,
    session_title: Option<String>,
    is_new_session: bool,
    session_counter: u64,
    message_counter: u64,
    run_counter: u64,
    commit_counter: u64,
    busy: bool,
    active_run_id: Option<String>,
    active_assistant_id: Option<String>,
    tool_status: Option<String>,
    queue: QueueModel,
    editing_queue_id: Option<String>,

    selection: Option<TextSelection>,
    copied_code_key: Option<String>,
    reading: ReadingState,
    scroll_handle: ScrollHandle,

    command_dismissed: bool,
    command_selected: usize,
    more_menu_open: bool,
    plus_menu_open: bool,
    temporary_card: Option<TemporaryCard>,
    hotkey_capture: bool,
    hotkey_capture_error: Option<String>,

    original_foreground: Option<ForegroundSnapshot>,
    hotkey_debouncer: HotkeyDebouncer,
    wake_trace: Option<WakeTrace>,
    cold_first_frame_marked: bool,

    sim_generation: u64,
    simulate_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl NeogentView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, deps: ViewDeps) -> Self {
        let hotkey_debouncer = HotkeyDebouncer::default();
        let fictional_sessions = fictional_resume_sessions();
        let mut view = Self {
            paths: deps.paths,
            settings: deps.settings,
            runtime: deps.runtime,
            bench: deps.bench,
            hotkey: deps.hotkey,
            tray: deps.tray,
            bench_mode: deps.bench_mode,
            hwnd: 0,
            window_visible: false,
            window_focused: false,
            quit_requested: false,
            focus_handle: cx.focus_handle(),
            input: InputState::new(),
            input_layout: None,
            input_bounds: None,
            composer_before_edit: None,
            messages: Vec::new(),
            fictional_sessions,
            demo_state: deps.initial_demo,
            session_id: "session-local-1".into(),
            session_title: None,
            is_new_session: true,
            session_counter: 1,
            message_counter: 0,
            run_counter: 0,
            commit_counter: 0,
            busy: false,
            active_run_id: None,
            active_assistant_id: None,
            tool_status: None,
            queue: QueueModel::new(),
            editing_queue_id: None,
            selection: None,
            copied_code_key: None,
            reading: ReadingState::default(),
            scroll_handle: ScrollHandle::new(),
            command_dismissed: false,
            command_selected: 0,
            more_menu_open: false,
            plus_menu_open: false,
            temporary_card: None,
            hotkey_capture: false,
            hotkey_capture_error: None,
            original_foreground: None,
            hotkey_debouncer,
            wake_trace: None,
            cold_first_frame_marked: false,
            sim_generation: 0,
            simulate_task: None,
            _subscriptions: Vec::new(),
        };
        let _ = window;
        // Apply the initial demo state after construction (spawning tasks needs
        // a live context).
        if deps.initial_demo != DemoState::Empty {
            view.apply_demo_state(deps.initial_demo, cx);
        }
        view
    }

    /// Install window observers, the close-to-hide hook and the cold-start
    /// first-frame benchmark. Called from `main` right after `open_window`.
    pub fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.window_focused = active;
            if active {
                this.window_visible = true;
                if !this.focus_handle.is_focused(window) {
                    window.focus(&this.focus_handle);
                }
            } else {
                this.schedule_auto_hide_check(window, cx);
            }
            cx.notify();
        });
        let bounds = cx.observe_window_bounds(window, |this, _window, cx| {
            if this.hwnd != 0
                && ensure_window_visible(
                    hwnd_from_raw(this.hwnd),
                    this.settings.preferred_display.as_deref(),
                )
            {
                cx.notify();
            }
        });
        self._subscriptions.push(activation);
        self._subscriptions.push(bounds);

        let weak = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = weak.update(cx, |view, _cx| {
                if !view.cold_first_frame_marked {
                    view.cold_first_frame_marked = true;
                    view.bench.mark_first_frame();
                }
            });
        });
    }

    pub fn set_hwnd(&mut self, hwnd: isize) {
        self.hwnd = hwnd;
    }

    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    pub fn is_window_visible(&self) -> bool {
        self.window_visible
    }

    /// First show after window creation: open on the display of the window
    /// that was foreground before launch, with saved per-display placement.
    pub fn initial_show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd = hwnd_from_raw(self.hwnd);
        self.original_foreground = capture_foreground_target();
        let target = foreground_monitor();
        if let Some(monitor) = target {
            let saved = self.settings.placement_for(&monitor.key);
            let rect = resolve_window_rect(
                monitor.work,
                saved,
                (theme::WINDOW_DEFAULT_WIDTH, theme::WINDOW_DEFAULT_HEIGHT),
            );
            place_show_focus(hwnd, window, &monitor, rect);
        } else {
            show_and_focus(hwnd, window);
        }
        window.focus(&self.focus_handle);
        self.window_visible = true;
        self.window_focused = true;
        if let Some(tray) = &self.tray {
            tray.borrow().set_window_visible(true);
            tray.borrow().set_pinned(self.settings.pinned);
        }
        self.bench.mark_input_focused();
        if let Some(ms) = self.bench.cold_trace().input_focused_ms() {
            self.bench.record_cold_sample(ms);
        }
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = weak.update(cx, |view, _cx| {
                if !view.cold_first_frame_marked {
                    view.cold_first_frame_marked = true;
                    view.bench.mark_first_frame();
                }
            });
        });
        cx.notify();
    }

    fn schedule_auto_hide_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.pinned || !self.window_visible {
            return;
        }
        cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(40))
                .await;
            let _ = weak.update_in(cx, |view, window, cx| {
                if !view.settings.pinned
                    && view.window_visible
                    && !window.is_window_active()
                    && should_hide_now(false, true)
                {
                    view.hide_window_internal(false, window, cx);
                }
            });
        })
        .detach();
    }

    fn show_window(&mut self, trigger: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_requested || self.hwnd == 0 {
            return;
        }
        let hwnd = hwnd_from_raw(self.hwnd);
        let was_visible = self.window_visible;
        if !was_visible {
            self.original_foreground = capture_foreground_target();
            let monitor = foreground_monitor();
            if let Some(monitor) = monitor {
                let saved = self.settings.placement_for(&monitor.key);
                let rect = resolve_window_rect(
                    monitor.work,
                    saved,
                    (theme::WINDOW_DEFAULT_WIDTH, theme::WINDOW_DEFAULT_HEIGHT),
                );
                place_show_focus(hwnd, window, &monitor, rect);
            } else {
                show_and_focus(hwnd, window);
            }
        } else {
            // Already visible (e.g. tray "hotkey settings" or a second
            // launch): keep the user's current position, just focus it.
            show_and_focus(hwnd, window);
        }
        window.focus(&self.focus_handle);
        self.window_visible = true;
        self.window_focused = true;
        self.input.commit_guard.clear();
        if let Some(tray) = &self.tray {
            tray.borrow().set_window_visible(true);
        }
        if !was_visible && self.bench_mode {
            let mut trace = WakeTrace::new(trigger);
            trace.mark_window_visible();
            trace.mark_input_focused();
            self.wake_trace = Some(trace);
            let weak = cx.entity().downgrade();
            window.on_next_frame(move |_window, cx| {
                let _ = weak.update(cx, |view, _cx| {
                    if let Some(trace) = view.wake_trace.as_mut() {
                        trace.mark_first_frame();
                    }
                });
            });
        }
        cx.notify();
    }

    fn persist_settings(&mut self) {
        if self.window_visible
            && self.hwnd != 0
            && let Some((key, placement)) = snapshot_placement(hwnd_from_raw(self.hwnd))
        {
            self.settings.remember_placement(&key, placement);
        }
        if let Err(error) = self.settings.save(&self.paths) {
            tracing::warn!(%error, "failed to persist desktop settings");
        }
    }

    fn hide_window_internal(
        &mut self,
        restore_focus: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.window_visible {
            return;
        }
        self.persist_settings();
        if self.hwnd != 0 {
            hide_window(hwnd_from_raw(self.hwnd));
        }
        self.window_visible = false;
        self.window_focused = false;
        if let Some(tray) = &self.tray {
            tray.borrow().set_window_visible(false);
        }
        if restore_focus {
            if let Some(snapshot) = self.original_foreground.take() {
                restore_foreground(snapshot);
            }
        } else {
            self.original_foreground = None;
        }
        cx.notify();
    }

    pub fn hide_with_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.hide_window_internal(true, window, cx);
    }

    fn quit_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        self.quit_requested = true;
        self.sim_generation += 1;
        self.simulate_task = None;
        self.persist_settings();
        self.runtime.shutdown();
        self.hotkey.borrow_mut().shutdown();
        self.tray = None;
        self.bench.log_final_summary();
        window.remove_window();
        cx.quit();
    }

    fn toggle_visibility(
        &mut self,
        trigger: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.window_visible {
            self.hide_window_internal(true, window, cx);
        } else {
            self.show_window(trigger, window, cx);
        }
    }

    pub fn handle_platform_event(
        &mut self,
        event: PlatformEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PlatformEvent::HotkeyPressed { at } => {
                if self.hotkey_debouncer.should_trigger(at, true) {
                    self.toggle_visibility("hotkey", window, cx);
                }
            }
            PlatformEvent::Tray(action) => match action {
                TrayAction::ToggleShowHide => {
                    if self.window_visible {
                        self.hide_window_internal(true, window, cx);
                    } else {
                        self.show_window("tray", window, cx);
                    }
                }
                TrayAction::TogglePin => {
                    let pinned = !self.settings.pinned;
                    self.set_pinned(pinned, cx);
                }
                TrayAction::OpenHotkeySettings => {
                    self.more_menu_open = false;
                    self.plus_menu_open = false;
                    self.temporary_card = Some(TemporaryCard::Settings);
                    self.show_window("tray", window, cx);
                    cx.notify();
                }
                TrayAction::Quit => self.quit_app(window, cx),
            },
            PlatformEvent::SecondInstanceWake => {
                self.show_window("second-instance", window, cx);
            }
            PlatformEvent::Runtime(event) => self.handle_app_event(event, cx),
            PlatformEvent::RuntimeError { run_id, message } => {
                if self.active_run_id.as_deref() == Some(run_id.as_str()) {
                    self.finish_active_run();
                    let notice_id = format!("notice-{}", self.next_message_id());
                    self.messages.push(DisplayMessage::notice(
                        notice_id,
                        format!("本地回显失败：{message}"),
                    ));
                    self.tool_status = Some(format!("本地回显失败：{message}"));
                }
                cx.notify();
            }
        }
    }

    fn next_message_id(&mut self) -> u64 {
        self.message_counter += 1;
        self.message_counter
    }

    fn finish_active_run(&mut self) {
        if let Some(id) = self.active_assistant_id.take()
            && let Some(message) = self.messages.iter_mut().find(|m| m.id == id)
        {
            message.streaming = false;
        }
        self.active_run_id = None;
        self.busy = false;
    }

    fn handle_app_event(&mut self, event: AppEvent, cx: &mut Context<Self>) {
        let Some(active_run_id) = self.active_run_id.clone() else {
            return;
        };
        if event.run_id != active_run_id {
            return;
        }
        let assistant_id = self.active_assistant_id.clone();
        match event.kind {
            AppEventKind::RunStarted => {
                self.tool_status = Some("本地回显 · 已开始".into());
            }
            AppEventKind::TextDelta { delta } => {
                if let Some(id) = &assistant_id {
                    let selection = self.selection.clone();
                    apply_stream_delta(&mut self.messages, &selection, id, &delta);
                    if let Some(message) = self.messages.iter_mut().find(|m| &m.id == id) {
                        message.streaming = true;
                    }
                    self.tool_status = Some("本地回显 · 正在生成回复…".into());
                    if self.reading.should_auto_scroll() {
                        self.scroll_handle.scroll_to_bottom();
                    }
                }
            }
            AppEventKind::ToolRequested {
                server_name,
                tool_name,
                ..
            } => {
                self.tool_status = Some(format!("本地回显 · 调用 {server_name}/{tool_name}"));
            }
            AppEventKind::ToolFinished { receipt } => {
                let label = if receipt.phase == ToolPhase::Completed {
                    "工具完成"
                } else {
                    "工具状态更新"
                };
                let summary = receipt
                    .summary
                    .unwrap_or_else(|| "本地回显无网络副作用".to_string());
                self.tool_status = Some(format!("本地回显 · {label}：{summary}"));
            }
            AppEventKind::SourcesAttached { sources } => {
                if let Some(id) = &assistant_id
                    && let Some(message) = self.messages.iter_mut().find(|m| &m.id == id)
                {
                    message.sources = sources;
                }
            }
            AppEventKind::RunTruncated { reason } => {
                self.tool_status = Some(format!("本地回显已截断：{reason}"));
            }
            AppEventKind::RunFinished { status, message } => {
                if let Some(id) = &assistant_id
                    && let Some(entry) = self.messages.iter_mut().find(|m| &m.id == id)
                {
                    entry.streaming = false;
                }
                self.active_assistant_id = None;
                self.active_run_id = None;
                self.busy = false;
                let status_label = match status {
                    RunStatus::Running => "运行中",
                    RunStatus::WaitingApproval => "等待确认",
                    RunStatus::Succeeded => "已完成",
                    RunStatus::Failed => "失败",
                    RunStatus::Cancelled => "已取消",
                    RunStatus::Unverified => "未验证",
                };
                self.tool_status = Some(match message {
                    Some(detail) if !detail.trim().is_empty() => {
                        format!("本地回显 · {status_label}：{detail}")
                    }
                    _ => format!("本地回显 · {status_label}"),
                });
                if let Some(next) = self.queue.pop_front() {
                    self.start_user_submission(next.content, cx);
                }
            }
        }
        cx.notify();
    }

    fn start_user_submission(&mut self, content: String, cx: &mut Context<Self>) {
        self.is_new_session = false;
        self.sim_generation += 1;
        self.simulate_task = None;
        let user_id = format!("user-{}", self.next_message_id());
        self.messages
            .push(DisplayMessage::user(user_id, content.clone()));
        let run_id = format!("local-run-{}", self.run_counter + 1);
        self.run_counter += 1;
        let assistant_id = format!("assistant-{}", self.next_message_id());
        self.messages.push(DisplayMessage {
            id: assistant_id.clone(),
            role: MessageRole::Assistant,
            content: String::new(),
            sources: Vec::new(),
            streaming: true,
        });
        self.active_run_id = Some(run_id.clone());
        self.active_assistant_id = Some(assistant_id);
        self.busy = true;
        self.tool_status = Some("本地回显 · 正在准备…".into());
        self.commit_counter += 1;
        let accepted = self.runtime.submit(
            self.session_id.clone(),
            run_id.clone(),
            content,
            self.commit_counter,
        );
        if !accepted {
            self.finish_active_run();
            let notice_id = format!("notice-{}", self.next_message_id());
            self.messages.push(DisplayMessage::notice(
                notice_id,
                "后台运行时未启动，无法生成回显。",
            ));
            self.tool_status = Some("本地回显不可用".into());
        }
        self.reading.jump_to_bottom();
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn handle_steer(&mut self, cx: &mut Context<Self>) {
        let text = self.input.content.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.input.set_content("");
        self.command_dismissed = false;
        self.command_selected = 0;
        if let Some(run_id) = &self.active_run_id {
            let session_id = self.session_id.clone();
            let _ = self.runtime.steer(session_id, run_id.clone(), text.clone());
        }
        let notice_id = format!("notice-{}", self.next_message_id());
        self.messages.push(DisplayMessage::notice(
            notice_id,
            format!("调整当前任务：{text}"),
        ));
        if self.reading.should_auto_scroll() {
            self.scroll_handle.scroll_to_bottom();
        }
        cx.notify();
    }

    // ----- Demo states -----------------------------------------------------

    fn apply_demo_state(&mut self, state: DemoState, cx: &mut Context<Self>) {
        self.sim_generation += 1;
        self.simulate_task = None;
        self.demo_state = state;
        self.messages.clear();
        self.busy = false;
        self.active_run_id = None;
        self.active_assistant_id = None;
        self.tool_status = None;
        self.queue = QueueModel::new();
        self.editing_queue_id = None;
        self.composer_before_edit = None;
        self.selection = None;
        self.copied_code_key = None;
        self.command_dismissed = false;
        self.command_selected = 0;
        self.more_menu_open = false;
        self.plus_menu_open = false;
        self.temporary_card = None;
        self.hotkey_capture = false;
        self.hotkey_capture_error = None;
        self.input.set_content("");
        match state {
            DemoState::Empty => {
                self.session_counter += 1;
                self.session_id = format!("session-local-{}", self.session_counter);
                self.session_title = None;
                self.is_new_session = true;
            }
            DemoState::Resume => {
                self.session_id = "session-fof".into();
                self.session_title = Some("FOF 绩效评价论文检索".into());
                self.is_new_session = false;
                self.messages = fictional_resume_messages();
            }
            DemoState::LongDraft => {
                self.session_id = "session-fof".into();
                self.session_title = Some("FOF 绩效评价论文检索".into());
                self.is_new_session = false;
                self.messages = fictional_resume_messages();
                self.input.set_content(FICTIONAL_LONG_DRAFT);
            }
            DemoState::Running => {
                self.session_id = "session-run".into();
                self.session_title = Some("FOF 绩效评价论文检索".into());
                self.is_new_session = false;
                self.messages = fictional_running_messages();
                self.busy = true;
                self.tool_status = Some("本地回显 · 正在检索公开来源…".into());
                self.start_simulated_streaming(cx);
            }
        }
        self.reading = ReadingState::default();
        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn start_simulated_streaming(&mut self, cx: &mut Context<Self>) {
        self.sim_generation += 1;
        let generation = self.sim_generation;
        let chunks: Vec<String> = vec![
            "\n\n补充中的**虚构示例**：".into(),
            "\n\n- 样本区间：2021-07 至 2024-12（虚构）。".into(),
            "\n- 指标：年化收益、波动率、最大回撤、Sortino 比率（虚构）。".into(),
            "\n- 下一步：按主题汇总为对照表。".into(),
            "\n\n以上内容由本地演示任务按间隔追加，用于核对流式输出、滚动位置与文本选择；不发起任何网络请求。".into(),
        ];
        let total = chunks.len();
        let target_id = "run-a1".to_string();
        self.simulate_task = Some(cx.spawn(async move |weak, cx| {
            for (index, chunk) in chunks.into_iter().enumerate() {
                cx.background_executor()
                    .timer(Duration::from_millis(650 + index as u64 * 90))
                    .await;
                let updated = weak
                    .update(cx, |view, cx| {
                        if view.sim_generation != generation
                            || !matches!(view.demo_state, DemoState::Running)
                        {
                            return false;
                        }
                        let selection = view.selection.clone();
                        apply_stream_delta(&mut view.messages, &selection, &target_id, &chunk);
                        if let Some(message) = view.messages.iter_mut().find(|m| m.id == target_id)
                        {
                            message.streaming = index + 1 < total;
                        }
                        view.tool_status = Some(format!(
                            "本地回显 · 正在生成回复（{}/{}）",
                            index + 1,
                            total
                        ));
                        if view.reading.should_auto_scroll() {
                            view.scroll_handle.scroll_to_bottom();
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !updated {
                    return;
                }
            }
            let _ = weak.update(cx, |view, cx| {
                if view.sim_generation == generation
                    && matches!(view.demo_state, DemoState::Running)
                {
                    if let Some(message) = view.messages.iter_mut().find(|m| m.id == target_id) {
                        message.streaming = false;
                        message.sources = vec![neogent_core::SourceLink {
                            title: "Phase 1A 本地回显说明（示例链接）".into(),
                            url: "https://example.com/neogent/phase-1a".into(),
                            snippet: Some("本地演示任务生成，不发起网络请求".into()),
                            provider: Some("local-echo".into()),
                        }];
                    }
                    view.busy = false;
                    view.tool_status = Some("本地回显 · 演示任务完成（无网络请求）".into());
                    cx.notify();
                }
            });
        }));
    }

    fn new_session(&mut self, cx: &mut Context<Self>) {
        self.sim_generation += 1;
        self.simulate_task = None;
        self.session_counter += 1;
        self.session_id = format!("session-local-{}", self.session_counter);
        self.session_title = None;
        self.is_new_session = true;
        self.messages.clear();
        self.busy = false;
        self.active_run_id = None;
        self.active_assistant_id = None;
        self.tool_status = None;
        self.queue = QueueModel::new();
        self.editing_queue_id = None;
        self.composer_before_edit = None;
        self.selection = None;
        self.command_dismissed = false;
        self.command_selected = 0;
        self.temporary_card = None;
        self.reading = ReadingState::default();
        self.input.set_content("");
        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        self.demo_state = DemoState::Empty;
        cx.notify();
    }

    fn resume_session(&mut self, session: &ResumeSession, cx: &mut Context<Self>) {
        self.sim_generation += 1;
        self.simulate_task = None;
        self.session_id = session.id.clone();
        self.session_title = Some(session.title.clone());
        self.is_new_session = false;
        self.messages = messages_for_session(&session.id);
        self.busy = false;
        self.active_run_id = None;
        self.active_assistant_id = None;
        self.tool_status = None;
        self.queue = QueueModel::new();
        self.editing_queue_id = None;
        self.composer_before_edit = None;
        self.selection = None;
        self.command_dismissed = false;
        self.command_selected = 0;
        self.temporary_card = None;
        self.input.set_content("");
        self.reading = ReadingState::default();
        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        self.scroll_handle.scroll_to_bottom();
        self.demo_state = DemoState::Resume;
        cx.notify();
    }

    // ----- Commands and send ----------------------------------------------

    fn command_menu_visible(&self) -> bool {
        self.temporary_card.is_none()
            && self.editing_queue_id.is_none()
            && !self.hotkey_capture
            && command_menu_open(&self.input.content, self.command_dismissed)
            && !command_menu_entries(&self.input.content, &self.fictional_sessions).is_empty()
    }

    fn execute_command_entry(
        &mut self,
        entry: CommandEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match entry {
            CommandEntry::Command(spec) => match spec.name {
                "/new" => {
                    self.new_session(cx);
                }
                "/resume" => {
                    self.input.set_content("/resume ");
                    self.command_dismissed = false;
                    self.command_selected = 0;
                    window.focus(&self.focus_handle);
                }
                "/demo" => {
                    let args = parse_command_input(&self.input.content)
                        .map(|cmd| cmd.args)
                        .unwrap_or_default();
                    let next = if args.trim().is_empty() {
                        self.demo_state.next()
                    } else {
                        DemoState::from_cli_arg(&args).unwrap_or_else(|| self.demo_state.next())
                    };
                    self.apply_demo_state(next, cx);
                }
                _ => {}
            },
            CommandEntry::Session(session) => {
                self.resume_session(&session, cx);
                window.focus(&self.focus_handle);
            }
        }
        cx.notify();
    }

    fn activate_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_queue_id.is_some() {
            self.commit_queue_edit(cx);
            return;
        }
        if self.command_menu_visible() {
            let entries = command_menu_entries(&self.input.content, &self.fictional_sessions);
            if let Some(entry) = entries.get(self.command_selected).cloned() {
                self.execute_command_entry(entry, window, cx);
                return;
            }
        }
        let text = self.input.content.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.input.set_content("");
        self.command_dismissed = false;
        self.command_selected = 0;
        self.mark_first_char();
        if self.busy {
            self.queue.enqueue(text);
            cx.notify();
            return;
        }
        self.start_user_submission(text, cx);
    }

    fn commit_queue_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.editing_queue_id.take() {
            let text = self.input.content.trim().to_string();
            if !text.is_empty() {
                self.queue.update_edit(&id, &text);
            }
            self.queue.commit_edit(&id);
        }
        let restored = self.composer_before_edit.take().unwrap_or_default();
        self.input.set_content(restored);
        cx.notify();
    }

    fn cancel_queue_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.editing_queue_id.take() {
            self.queue.cancel_edit(&id);
        }
        let restored = self.composer_before_edit.take().unwrap_or_default();
        self.input.set_content(restored);
        cx.notify();
    }

    fn begin_queue_edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.queue.begin_edit(id) {
            return;
        }
        let draft = self
            .queue
            .items()
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.draft.clone())
            .unwrap_or_default();
        self.composer_before_edit = Some(self.input.content.clone());
        self.editing_queue_id = Some(id.to_string());
        self.input.set_content(draft);
        window.focus(&self.focus_handle);
        cx.notify();
    }

    // ----- Input callbacks -------------------------------------------------

    pub(crate) fn record_input_bounds(&mut self, bounds: Bounds<Pixels>) {
        self.input_bounds = Some(bounds);
    }

    fn mark_first_char(&mut self) {
        self.bench.mark_first_char();
        if let Some(mut trace) = self.wake_trace.take() {
            trace.mark_first_char();
            self.bench.record_wake(&trace);
        }
    }

    fn after_input_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.input.clamp_state();
        let width = input_text_width(window.viewport_size().width);
        let layout = build_input_layout(window, &self.input, INPUT_PLACEHOLDER, width);
        self.input.ensure_cursor_visible(&layout);
        self.input_layout = Some(layout);
        self.command_selected = 0;
        cx.notify();
    }

    fn on_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        self.more_menu_open = false;
        self.plus_menu_open = false;
        window.focus(&self.focus_handle);
        let Some(layout) = self.input_layout.clone() else {
            return;
        };
        let byte = byte_offset_for_mouse(
            &self.input.content,
            &layout,
            self.input_bounds,
            self.input.scroll_offset,
            event.position,
        );
        if event.modifiers.shift {
            self.input.select_to(byte);
        } else {
            self.input.move_to(byte);
            self.input.is_selecting = true;
        }
        cx.notify();
    }

    fn on_input_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.input.is_selecting || !event.dragging() {
            return;
        }
        let Some(layout) = self.input_layout.clone() else {
            return;
        };
        let byte = byte_offset_for_mouse(
            &self.input.content,
            &layout,
            self.input_bounds,
            self.input.scroll_offset,
            event.position,
        );
        self.input.select_to(byte);
        cx.notify();
    }

    fn on_input_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.input.is_selecting {
            self.input.is_selecting = false;
            cx.notify();
        }
    }

    fn on_input_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(layout) = self.input_layout.clone() else {
            return;
        };
        let delta_y = match event.delta {
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
            ScrollDelta::Lines(lines) => lines.y * 22.0,
        };
        self.input.scroll_by(-delta_y, &layout);
        cx.notify();
    }

    fn on_conversation_scroll(
        &mut self,
        _event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = weak.update(cx, |view, cx| {
                let offset = view.scroll_handle.offset();
                let max = view.scroll_handle.max_offset();
                let distance = f32::from(max.height + offset.y).max(0.0);
                let before = view.reading;
                view.reading.on_user_scroll(distance);
                if view.reading != before {
                    cx.notify();
                }
            });
        });
    }

    fn jump_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.reading.jump_to_bottom();
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    // ----- Text selection and clipboard ------------------------------------

    pub(crate) fn on_text_mouse_down(
        &mut self,
        message_id: &str,
        block_index: usize,
        byte: usize,
        shift: bool,
        cx: &mut Context<Self>,
    ) {
        if self.more_menu_open || self.plus_menu_open || self.temporary_card.is_some() {
            return;
        }
        let extend = shift
            && self.selection.as_ref().is_some_and(|selection| {
                selection.message_id == message_id && selection.block_index == block_index
            });
        if extend {
            if let Some(selection) = self.selection.as_mut() {
                selection.focus = byte;
                selection.dragging = true;
            }
        } else {
            self.selection = Some(TextSelection {
                message_id: message_id.to_string(),
                block_index,
                anchor: byte,
                focus: byte,
                dragging: true,
            });
        }
        cx.notify();
    }

    pub(crate) fn on_text_mouse_move(
        &mut self,
        message_id: &str,
        block_index: usize,
        byte: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = self.selection.as_mut()
            && selection.dragging
            && selection.message_id == message_id
            && selection.block_index == block_index
            && selection.focus != byte
        {
            selection.focus = byte;
            cx.notify();
        }
    }

    pub(crate) fn on_text_mouse_up(
        &mut self,
        message_id: &str,
        block_index: usize,
        _byte: usize,
        link: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut clicked_link = None;
        if let Some(selection) = self.selection.as_mut()
            && selection.message_id == message_id
            && selection.block_index == block_index
        {
            let was_dragging = selection.dragging;
            selection.dragging = false;
            if was_dragging && selection.anchor == selection.focus {
                clicked_link = link;
            }
        }
        if let Some(url) = clicked_link {
            let _ = open_external_url(&url);
        }
        cx.notify();
    }

    pub(crate) fn copy_code_block(&mut self, key: String, code: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(code));
        self.copied_code_key = Some(key);
        cx.notify();
    }

    fn selected_message_text(&self) -> Option<String> {
        let selection = self.selection.as_ref()?;
        let range = selection.range();
        if range.start >= range.end {
            return None;
        }
        let message = self
            .messages
            .iter()
            .find(|m| m.id == selection.message_id)?;
        let blocks = markdown_plain_blocks(&message.content);
        let block = blocks.get(selection.block_index)?;
        let start = crate::ui::text_layout::clamp_to_char_boundary(block, range.start);
        let end = crate::ui::text_layout::clamp_to_char_boundary(block, range.end).max(start);
        block.get(start..end).map(|text| text.to_string())
    }

    fn copy_current_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_message_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return;
        }
        if let Some(text) = self.input.selected_text().map(|s| s.to_string()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn cut_input_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.input.selected_text().map(|s| s.to_string()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.input.replace_selection("");
            self.after_input_changed(window, cx);
        }
    }

    fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hotkey_capture || self.temporary_card.is_some() {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        if self.input.is_composing() {
            self.input.marked_range = None;
        }
        self.input.replace_selection(&normalized);
        self.command_dismissed = false;
        self.mark_first_char();
        self.after_input_changed(window, cx);
    }

    fn handle_navigation_key(
        &mut self,
        key: &str,
        shift: bool,
        ctrl: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = self.input.content.clone();
        let cursor = self.input.cursor_offset();
        let target = match key {
            "left" => {
                if !shift && !self.input.selected_range.is_empty() {
                    let start = self.input.selected_range.start;
                    self.input.move_to(start);
                    self.after_input_changed(window, cx);
                    return;
                }
                if ctrl {
                    let before = &content[..cursor];
                    before
                        .split_whitespace()
                        .next_back()
                        .map(|_| {
                            let trimmed = before.trim_end();
                            trimmed
                                .rfind(char::is_whitespace)
                                .map(|index| index + 1)
                                .unwrap_or(0)
                        })
                        .unwrap_or(0)
                } else {
                    self.input.previous_boundary(cursor)
                }
            }
            "right" => {
                if !shift && !self.input.selected_range.is_empty() {
                    let end = self.input.selected_range.end;
                    self.input.move_to(end);
                    self.after_input_changed(window, cx);
                    return;
                }
                if ctrl {
                    let after = &content[cursor..];
                    let trimmed = after.trim_start();
                    let skip = after.len() - trimmed.len();
                    match trimmed.find(char::is_whitespace) {
                        Some(index) => cursor + skip + index,
                        None => content.len(),
                    }
                } else {
                    self.input.next_boundary(cursor)
                }
            }
            "home" => {
                if ctrl {
                    0
                } else {
                    self.input.line_bounds(cursor).0
                }
            }
            "end" => {
                if ctrl {
                    content.len()
                } else {
                    self.input.line_bounds(cursor).1
                }
            }
            "up" | "down" => {
                let Some(layout) = self.input_layout.clone() else {
                    return;
                };
                let down = key == "down";
                layout
                    .layout
                    .byte_on_adjacent_line(cursor, down)
                    .unwrap_or(cursor)
            }
            _ => return,
        };
        if shift {
            self.input.select_to(target);
        } else {
            self.input.move_to(target);
        }
        self.input.is_selecting = false;
        self.after_input_changed(window, cx);
    }

    fn try_capture_hotkey(
        &mut self,
        modifiers: &gpui::Modifiers,
        key: &str,
        cx: &mut Context<Self>,
    ) {
        let lower = key.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "control" | "ctrl" | "alt" | "shift" | "meta" | "super" | "win" | "windows" | ""
        ) {
            return;
        }
        match HotkeyConfig::from_keystroke(
            modifiers.control,
            modifiers.alt,
            modifiers.shift,
            modifiers.platform,
            key,
        ) {
            Ok(config) => {
                let status = self.apply_hotkey_config(config, cx);
                self.hotkey_capture_error = status.warning();
                self.hotkey_capture = false;
            }
            Err(error) => {
                self.hotkey_capture_error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    fn apply_hotkey_config(
        &mut self,
        config: HotkeyConfig,
        cx: &mut Context<Self>,
    ) -> HotkeyStatus {
        let status = self.hotkey.borrow_mut().apply(config);
        if let Some(active) = status.active() {
            self.settings.hotkey = active.as_string();
        } else {
            self.settings.hotkey = config.as_string();
        }
        if let Some(tray) = &self.tray {
            tray.borrow()
                .set_tooltip(&format!("neogent · 快捷键 {}", self.settings.hotkey));
        }
        let _ = self.settings.save(&self.paths);
        cx.notify();
        status
    }

    fn cycle_demo_state(&mut self, cx: &mut Context<Self>) {
        let next = self.demo_state.next();
        self.apply_demo_state(next, cx);
    }

    fn set_pinned(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.settings.pinned = pinned;
        let _ = self.settings.save(&self.paths);
        if let Some(tray) = &self.tray {
            tray.borrow().set_pinned(pinned);
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if self.hotkey_capture {
            cx.stop_propagation();
            if key == "escape" {
                self.hotkey_capture = false;
                self.hotkey_capture_error = None;
                cx.notify();
                return;
            }
            self.try_capture_hotkey(&modifiers, key, cx);
            return;
        }
        let ctrl = modifiers.control;
        let shift = modifiers.shift;
        let alt = modifiers.alt;
        let platform = modifiers.platform;
        let now = Instant::now();
        let composing = self.input.is_composing();
        let guard = self.input.commit_guard.is_active(now);

        if ctrl && shift && !alt && !platform && key.eq_ignore_ascii_case("d") {
            cx.stop_propagation();
            self.cycle_demo_state(cx);
            return;
        }

        if key == "escape" {
            cx.stop_propagation();
            if event.is_held {
                return;
            }
            let outcome = resolve_esc(EscContext {
                ime_composing: composing,
                command_menu_open: self.command_menu_visible(),
                temporary_card_open: self.temporary_card.is_some()
                    || self.editing_queue_id.is_some(),
                ime_commit_guard: guard,
            });
            match outcome {
                EscOutcome::ImeConsumed => {}
                EscOutcome::CloseCommandMenu => {
                    self.command_dismissed = true;
                    cx.notify();
                }
                EscOutcome::CloseTemporaryCard => {
                    if self.editing_queue_id.is_some() {
                        self.cancel_queue_edit(cx);
                    } else {
                        self.temporary_card = None;
                    }
                    cx.notify();
                }
                EscOutcome::HideWindow => {
                    self.hide_window_internal(true, window, cx);
                }
            }
            return;
        }

        if self.temporary_card.is_some() {
            if key == "enter" {
                cx.stop_propagation();
            }
            return;
        }

        if ctrl && !alt && !platform {
            match key.to_ascii_lowercase().as_str() {
                "c" => {
                    cx.stop_propagation();
                    self.copy_current_selection(cx);
                    return;
                }
                "x" => {
                    cx.stop_propagation();
                    self.cut_input_selection(window, cx);
                    return;
                }
                "v" => {
                    cx.stop_propagation();
                    self.paste_clipboard(window, cx);
                    return;
                }
                "a" => {
                    cx.stop_propagation();
                    if !composing {
                        self.input.select_all();
                        self.after_input_changed(window, cx);
                    }
                    return;
                }
                _ => {}
            }
        }

        if key == "enter" {
            cx.stop_propagation();
            if event.is_held {
                return;
            }
            let action = resolve_enter(composing, guard, shift, ctrl, self.busy);
            match action {
                EnterAction::ImeConsumed => {}
                EnterAction::Newline => {
                    self.input.replace_selection("\n");
                    if self.editing_queue_id.is_none() {
                        self.command_dismissed = false;
                    }
                    self.after_input_changed(window, cx);
                }
                EnterAction::Steer => self.handle_steer(cx),
                EnterAction::Send | EnterAction::Queue => self.activate_send(window, cx),
            }
            return;
        }

        if composing || guard {
            return;
        }

        if self.command_menu_visible() && (key == "up" || key == "down") {
            cx.stop_propagation();
            let len = command_menu_entries(&self.input.content, &self.fictional_sessions).len();
            if len > 0 {
                self.command_selected = if key == "down" {
                    (self.command_selected + 1) % len
                } else {
                    (self.command_selected + len - 1) % len
                };
                cx.notify();
            }
            return;
        }

        match key {
            "backspace" => {
                cx.stop_propagation();
                self.input.backspace();
                self.command_dismissed = false;
                self.after_input_changed(window, cx);
            }
            "delete" => {
                cx.stop_propagation();
                self.input.delete_forward();
                self.command_dismissed = false;
                self.after_input_changed(window, cx);
            }
            "left" | "right" | "home" | "end" | "up" | "down" => {
                cx.stop_propagation();
                self.handle_navigation_key(key, shift, ctrl, window, cx);
            }
            "tab" => {
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    // ----- Rendering helpers ----------------------------------------------

    fn top_bar_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        tooltip_text: &'static str,
        active: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let listener = cx.listener(
            move |this: &mut NeogentView,
                  _event: &ClickEvent,
                  window: &mut Window,
                  cx: &mut Context<NeogentView>| {
                action(this, window, cx);
            },
        );
        div()
            .id(id)
            .flex_none()
            .h(px(26.0))
            .px(px(9.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.0))
            .text_size(px(12.0))
            .font_family(UI_FONT)
            .when(active, |el| el.bg(accent_soft()).text_color(accent()))
            .when(!active, |el| el.text_color(text_secondary()))
            .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
            .active(|style| style.opacity(0.8))
            .cursor_pointer()
            .tooltip(tooltip(tooltip_text))
            .on_click(listener)
            .child(label.into())
            .into_any_element()
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let drag_area = {
            let mut area = div()
                .id("titlebar-drag-area")
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .items_center()
                .pl(px(14.0))
                .pr(px(6.0))
                .window_control_area(WindowControlArea::Drag);
            if let Some(title) = &self.session_title {
                area = area.child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(13.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child(title.clone()),
                );
            }
            area.into_any_element()
        };

        let pinned = self.settings.pinned;
        let more_button = self.top_bar_button(
            "top-more",
            "更多",
            "更多操作：新建 / 恢复 / 任务 / 快捷键设置 / 四态演示 / 退出",
            self.more_menu_open,
            cx,
            |this, _window, cx| {
                this.plus_menu_open = false;
                this.more_menu_open = !this.more_menu_open;
                cx.notify();
            },
        );
        let pin_button = self.top_bar_button(
            "top-pin",
            if pinned { "已固定" } else { "固定" },
            if pinned {
                "取消固定（当前失去焦点不隐藏）"
            } else {
                "固定窗口（失去焦点不隐藏）"
            },
            pinned,
            cx,
            |this, _window, cx| {
                let next = !this.settings.pinned;
                this.set_pinned(next, cx);
            },
        );
        let hide_button = self.top_bar_button(
            "top-hide",
            "隐藏",
            "隐藏窗口（Esc），并恢复之前的焦点窗口",
            false,
            cx,
            |this, window, cx| {
                this.hide_window_internal(true, window, cx);
            },
        );

        div()
            .flex_none()
            .w_full()
            .h(px(TOP_BAR_HEIGHT))
            .flex()
            .flex_row()
            .items_center()
            .child(drag_area)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .pr(px(8.0))
                    .child(more_button)
                    .child(pin_button)
                    .child(hide_button),
            )
            .into_any_element()
    }

    fn render_background(&self, window_height: f32, is_conversation: bool) -> AnyElement {
        let opacity = if is_conversation { 0.5 } else { 1.0 };
        let transparent = rgba(0x0F0F0F00);
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(bg_top())
            .child(
                div()
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .right(px(0.0))
                    .bottom(px(0.0))
                    .opacity(opacity)
                    .child(
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(0.0))
                            .right(px(0.0))
                            .h(px(window_height * 0.46))
                            .bg(linear_gradient(
                                180.0,
                                linear_color_stop(transparent, 0.0),
                                linear_color_stop(gradient_start(), 1.0),
                            )),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(window_height * 0.46))
                            .left(px(0.0))
                            .right(px(0.0))
                            .h(px(window_height * 0.36))
                            .bg(linear_gradient(
                                180.0,
                                linear_color_stop(gradient_start(), 0.0),
                                linear_color_stop(gradient_end(), 1.0),
                            )),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(window_height * 0.82))
                            .left(px(0.0))
                            .right(px(0.0))
                            .bottom(px(0.0))
                            .bg(linear_gradient(
                                180.0,
                                linear_color_stop(gradient_end(), 0.0),
                                linear_color_stop(transparent, 1.0),
                            )),
                    ),
            )
            .into_any_element()
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let mark = div()
            .size(px(46.0))
            .rounded(px(14.0))
            .bg(accent_soft())
            .border_1()
            .border_color(accent_border())
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(24.0))
            .font_family(UI_FONT)
            .text_color(accent())
            .child("n");
        let title = div()
            .mt(px(16.0))
            .text_size(px(28.0))
            .line_height(px(36.0))
            .font_family(UI_FONT)
            .text_color(text_primary())
            .child("想聊点什么？");

        let suggestions = ["问个问题", "翻译文本", "联网搜索"];
        let mut suggestion_rows: Vec<AnyElement> = Vec::new();
        for suggestion in suggestions {
            let listener = cx.listener(
                move |this: &mut NeogentView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<NeogentView>| {
                    // Never overwrite an existing draft; suggestions only fill
                    // an empty composer and never auto-send.
                    if this.input.content.is_empty() {
                        this.input.set_content(suggestion);
                        this.command_dismissed = false;
                        this.command_selected = 0;
                    }
                    window.focus(&this.focus_handle);
                    cx.notify();
                },
            );
            suggestion_rows.push(
                div()
                    .id(SharedString::from(format!("suggestion-{suggestion}")))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .text_size(px(13.0))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
                    .active(|style| style.opacity(0.8))
                    .cursor_pointer()
                    .on_click(listener)
                    .child(suggestion)
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .px(px(OUTER_PADDING))
            .pb(px(10.0))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .child(mark)
                    .child(title),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(4.0))
                    .children(suggestion_rows),
            )
            .into_any_element()
    }

    fn render_conversation(&mut self, conv_width: f32, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity();
        let selection = self.selection.clone();
        let copied_key = self.copied_code_key.clone();
        let messages = self.messages.clone();
        let mut rendered: Vec<AnyElement> = Vec::new();
        for message in &messages {
            match message.role {
                MessageRole::System => {
                    rendered.push(
                        div()
                            .flex()
                            .justify_center()
                            .w_full()
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(8.0))
                                    .bg(surface())
                                    .text_size(px(12.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_secondary())
                                    .child(message.content.clone()),
                            )
                            .into_any_element(),
                    );
                }
                MessageRole::User => {
                    let wrap = (conv_width * 0.84 - 24.0).max(80.0);
                    let content = render_markdown_blocks(
                        &view,
                        &message.id,
                        &message.content,
                        wrap,
                        selection.as_ref(),
                        copied_key.as_deref(),
                    );
                    rendered.push(
                        div()
                            .flex()
                            .justify_end()
                            .w_full()
                            .child(
                                div()
                                    .rounded(px(12.0))
                                    .bg(user_bubble())
                                    .border_1()
                                    .border_color(divider())
                                    .px(px(12.0))
                                    .py(px(9.0))
                                    .child(content),
                            )
                            .into_any_element(),
                    );
                }
                MessageRole::Assistant | MessageRole::Tool => {
                    let mut column = div()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(8.0))
                        .w_full()
                        .child(render_markdown_blocks(
                            &view,
                            &message.id,
                            &message.content,
                            conv_width,
                            selection.as_ref(),
                            copied_key.as_deref(),
                        ));
                    if message.streaming {
                        column = column.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().size(px(6.0)).rounded_full().bg(accent()))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_family(UI_FONT)
                                        .text_color(text_secondary())
                                        .child("正在生成…"),
                                ),
                        );
                    }
                    if !message.sources.is_empty() {
                        column =
                            column.child(self.render_sources(&message.sources, conv_width, cx));
                    }
                    rendered.push(column.into_any_element());
                }
            }
        }

        let scroll = self.scroll_handle.clone();
        let conversation = div()
            .id("conversation-scroll")
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .on_scroll_wheel(cx.listener(Self::on_conversation_scroll))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .w_full()
                    .px(px(OUTER_PADDING))
                    .pt(px(8.0))
                    .pb(px(14.0))
                    .children(rendered),
            );

        div()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .flex()
            .flex_col()
            .child(conversation)
            .into_any_element()
    }

    fn render_sources(
        &self,
        sources: &[neogent_core::SourceLink],
        _conv_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut rows: Vec<AnyElement> = Vec::new();
        for source in sources {
            let url = source.url.clone();
            let source_row_id = SharedString::from(format!("source-row-{url}"));
            let listener = cx.listener(
                move |_this: &mut NeogentView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      _cx: &mut Context<NeogentView>| {
                    let _ = open_external_url(&url);
                },
            );
            let mut row = div()
                .id(source_row_id)
                .flex()
                .flex_col()
                .gap(px(2.0))
                .cursor_pointer()
                .on_click(listener)
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_family(UI_FONT)
                        .text_color(accent())
                        .underline()
                        .child(source.title.clone()),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_family(MONO_FONT)
                        .text_color(text_muted())
                        .truncate()
                        .child(source.url.clone()),
                );
            if let Some(snippet) = &source.snippet {
                row = row.child(
                    div()
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child(snippet.clone()),
                );
            }
            rows.push(row.into_any_element());
        }
        div()
            .w_full()
            .pt(px(8.0))
            .border_t_1()
            .border_color(divider())
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("来源（Phase 1A 本地示例，点击用默认浏览器打开）"),
            )
            .children(rows)
            .into_any_element()
    }

    fn render_queue(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.queue.is_empty() {
            return None;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        for item in self.queue.items() {
            let id = item.id.clone();
            let edit_id = id.clone();
            let delete_id = id.clone();
            let edit_listener = cx.listener(
                move |this: &mut NeogentView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<NeogentView>| {
                    this.begin_queue_edit(&edit_id, window, cx);
                },
            );
            let delete_listener = cx.listener(
                move |this: &mut NeogentView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<NeogentView>| {
                    if this.editing_queue_id.as_deref() == Some(delete_id.as_str()) {
                        this.cancel_queue_edit(cx);
                    }
                    this.queue.remove(&delete_id);
                    cx.notify();
                },
            );
            let editing = item.editing;
            rows.push(
                div()
                    .id(SharedString::from(format!("queue-{id}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .border_1()
                    .border_color(if editing { accent_border() } else { divider() })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child(format!(
                                "{}{}",
                                if editing { "编辑中：" } else { "排队：" },
                                item.content
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .flex_row()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .text_size(px(11.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_secondary())
                                    .hover(|style| {
                                        style.bg(surface_hover()).text_color(text_primary())
                                    })
                                    .cursor_pointer()
                                    .id(SharedString::from(format!("queue-edit-{id}")))
                                    .on_click(edit_listener)
                                    .child("编辑"),
                            )
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .text_size(px(11.0))
                                    .font_family(UI_FONT)
                                    .text_color(danger())
                                    .hover(|style| style.bg(surface_hover()))
                                    .cursor_pointer()
                                    .id(SharedString::from(format!("queue-delete-{id}")))
                                    .on_click(delete_listener)
                                    .child("删除"),
                            ),
                    )
                    .into_any_element(),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(6.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(text_muted())
                        .child(format!("待发送（{}）", self.queue.items().len())),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_command_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.command_menu_visible() {
            return None;
        }
        let entries = command_menu_entries(&self.input.content, &self.fictional_sessions);
        if entries.is_empty() {
            return None;
        }
        let selected = self.command_selected.min(entries.len() - 1);
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let is_selected = index == selected;
            let listener = cx.listener(
                move |this: &mut NeogentView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<NeogentView>| {
                    if let Some(entry) =
                        command_menu_entries(&this.input.content, &this.fictional_sessions)
                            .into_iter()
                            .nth(index)
                    {
                        this.execute_command_entry(entry, window, cx);
                    }
                },
            );
            let row_body = match &entry {
                CommandEntry::Command(spec) => div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(MONO_FONT)
                            .text_color(accent())
                            .child(spec.usage),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child(spec.description),
                    ),
                CommandEntry::Session(session) => div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_primary())
                                    .truncate()
                                    .child(session.title.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_muted())
                                    .truncate()
                                    .child(session.summary.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child(format!("{} · {}", session.updated_label, session.status)),
                    ),
            };
            rows.push(
                div()
                    .id(SharedString::from(format!("command-entry-{index}")))
                    .flex()
                    .flex_col()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .when(is_selected, |el| el.bg(accent_soft()))
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(listener)
                    .child(row_body)
                    .into_any_element(),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .w_full()
                        .rounded(px(10.0))
                        .bg(popup_bg())
                        .border_1()
                        .border_color(popup_border())
                        .p(px(4.0))
                        .occlude()
                        .children(rows)
                        .child(
                            div()
                                .px(px(8.0))
                                .pt(px(4.0))
                                .pb(px(2.0))
                                .text_size(px(11.0))
                                .font_family(UI_FONT)
                                .text_color(text_muted())
                                .child("↑↓ 选择 · Enter 确认 · Esc 关闭"),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_composer(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let layout = self.input_layout.clone().unwrap_or_else(|| {
            build_input_layout(
                window,
                &self.input,
                INPUT_PLACEHOLDER,
                input_text_width(window.viewport_size().width),
            )
        });
        let visible_height = layout.visible_height;
        let focused = self.focus_handle.is_focused(window);
        let multi_line = f32::from(visible_height) > 28.0;
        let input_element = InputElement {
            view: cx.entity(),
            focus_handle: self.focus_handle.clone(),
            layout,
            content: self.input.content.clone().into(),
            selected_range: self.input.selected_range.clone(),
            cursor: self.input.cursor_offset(),
            scroll_offset: self.input.scroll_offset,
            is_placeholder: self.input.content.is_empty(),
            focused,
        };

        let input_wrap = div()
            .id("composer-input")
            .flex_none()
            .w(px(f32::from(input_text_width(
                window.viewport_size().width,
            ))))
            .cursor_text()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_input_mouse_down))
            .on_mouse_move(cx.listener(Self::on_input_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_input_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_input_mouse_up))
            .on_scroll_wheel(cx.listener(Self::on_input_scroll))
            .child(input_element);

        let plus_button = div()
            .id("composer-plus")
            .flex_none()
            .size(px(26.0))
            .rounded(px(8.0))
            .bg(surface_raised())
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(18.0))
            .line_height(px(20.0))
            .font_family(UI_FONT)
            .text_color(text_secondary())
            .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
            .active(|style| style.opacity(0.8))
            .cursor_pointer()
            .tooltip(tooltip("更多输入方式（独立翻译占位）"))
            .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                this.more_menu_open = false;
                this.plus_menu_open = !this.plus_menu_open;
                cx.notify();
            }))
            .child("+");

        let model_name = if self.settings.model_name.trim().is_empty() {
            PLACEHOLDER_MODEL_NAME.to_string()
        } else {
            self.settings.model_name.clone()
        };
        let model_button = div()
            .id("composer-model")
            .flex_none()
            .w(px(MODEL_CHIP_WIDTH))
            .h(px(26.0))
            .px(px(8.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.0))
            .font_family(UI_FONT)
            .text_color(text_secondary())
            .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
            .cursor_pointer()
            .tooltip(tooltip("模型设置（Phase 1A 为本地回显占位）"))
            .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                this.more_menu_open = false;
                this.plus_menu_open = false;
                this.temporary_card = Some(TemporaryCard::Settings);
                cx.notify();
            }))
            .child(div().min_w(px(0.0)).truncate().child(model_name));

        let has_text = !self.input.content.trim().is_empty();
        let editing_queue = self.editing_queue_id.is_some();
        let send_enabled = has_text || editing_queue;
        let send_button = div()
            .id("composer-send")
            .flex_none()
            .size(px(28.0))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(15.0))
            .font_family(UI_FONT)
            .when(send_enabled, |el| el.bg(accent()).text_color(bg_top()))
            .when(!send_enabled, |el| {
                el.bg(surface_raised()).text_color(text_muted())
            })
            .when(send_enabled, |el| el.hover(|style| style.opacity(0.85)))
            .when(send_enabled, |el| el.cursor_pointer())
            .when(send_enabled, |el| {
                el.tooltip(tooltip(if editing_queue {
                    "保存排队消息（Enter）"
                } else if self.busy {
                    "加入待发送队列（Enter）"
                } else {
                    "发送（Enter）"
                }))
            })
            .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                if this.editing_queue_id.is_some()
                    || !this.input.content.trim().is_empty()
                    || this.command_menu_visible()
                {
                    this.activate_send(window, cx);
                }
            }))
            .child(if editing_queue { "✓" } else { "↑" });

        let capsule = div()
            .flex()
            .flex_row()
            .when(multi_line, |el| el.items_end())
            .when(!multi_line, |el| el.items_center())
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(12.0))
            .bg(surface())
            .border_1()
            .border_color(if focused { accent_border() } else { divider() })
            .child(plus_button)
            .child(input_wrap)
            .child(model_button)
            .child(send_button);

        let edit_hint = if self.editing_queue_id.is_some() {
            Some(
                div()
                    .px(px(OUTER_PADDING))
                    .pb(px(4.0))
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(accent())
                    .child("正在编辑排队消息：Enter 保存 · Esc 取消"),
            )
        } else {
            None
        };

        div()
            .flex_none()
            .flex()
            .flex_col()
            .w_full()
            .px(px(OUTER_PADDING))
            .pb(px(12.0))
            .pt(px(2.0))
            .children(edit_hint)
            .child(capsule)
            .into_any_element()
    }

    fn render_tool_status(&self) -> Option<AnyElement> {
        let status = self.tool_status.as_ref()?;
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(6.0))
                .child(
                    div()
                        .flex_none()
                        .size(px(6.0))
                        .rounded_full()
                        .bg(if self.busy { accent() } else { text_muted() }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child(status.clone()),
                )
                .into_any_element(),
        )
    }

    fn render_more_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let menu_width = 224.0;
        let item = |id: &str, label: String, hint: Option<&'static str>, action: MoreMenuAction| {
            let listener = cx.listener(
                move |this: &mut NeogentView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<NeogentView>| {
                    action(this, window, cx);
                },
            );
            let mut row = div()
                .id(SharedString::from(format!("more-menu-{id}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(7.0))
                .text_size(px(13.0))
                .font_family(UI_FONT)
                .text_color(text_primary())
                .hover(|style| style.bg(surface_hover()))
                .cursor_pointer()
                .on_click(listener)
                .child(label);
            if let Some(hint) = hint {
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(text_muted())
                        .child(hint),
                );
            }
            row.into_any_element()
        };

        let next_demo = self.demo_state.next();
        let rows = vec![
            item(
                "new",
                "新建".to_string(),
                Some("/new"),
                Box::new(|this, _window, cx| {
                    this.more_menu_open = false;
                    this.new_session(cx);
                }),
            ),
            item(
                "resume",
                "恢复".to_string(),
                Some("/resume"),
                Box::new(|this, _window, cx| {
                    this.more_menu_open = false;
                    this.temporary_card = Some(TemporaryCard::Resume);
                    cx.notify();
                }),
            ),
            item(
                "tasks",
                "任务".to_string(),
                None,
                Box::new(|this, _window, cx| {
                    this.more_menu_open = false;
                    this.temporary_card = Some(TemporaryCard::Tasks);
                    cx.notify();
                }),
            ),
            item(
                "hotkey",
                "快捷键设置".to_string(),
                None,
                Box::new(|this, _window, cx| {
                    this.more_menu_open = false;
                    this.temporary_card = Some(TemporaryCard::Settings);
                    cx.notify();
                }),
            ),
            item(
                "demo",
                format!("四态演示切换（{}）", self.demo_state.label()),
                Some("Ctrl+Shift+D"),
                Box::new(move |this, _window, cx| {
                    this.more_menu_open = false;
                    this.apply_demo_state(next_demo, cx);
                }),
            ),
        ];

        let quit_listener = cx.listener(|this, _event: &ClickEvent, window, cx| {
            this.more_menu_open = false;
            this.quit_app(window, cx);
        });

        div()
            .id("more-menu")
            .absolute()
            .top(px(TOP_BAR_HEIGHT - 4.0))
            .right(px(8.0))
            .w(px(menu_width))
            .rounded(px(10.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .occlude()
            .shadow(vec![gpui::BoxShadow {
                color: rgba(0x00000080).into(),
                blur_radius: px(18.0),
                spread_radius: px(0.0),
                offset: point(px(0.0), px(6.0)),
            }])
            .flex()
            .flex_col()
            .gap(px(1.0))
            .children(rows)
            .child(div().mx(px(6.0)).my(px(4.0)).h(px(1.0)).bg(divider()))
            .child(
                div()
                    .id("more-menu-quit")
                    .flex()
                    .items_center()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .text_size(px(13.0))
                    .font_family(UI_FONT)
                    .text_color(danger())
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(quit_listener)
                    .child("退出"),
            )
            .into_any_element()
    }

    fn render_plus_menu(&self, composer_height: f32, cx: &mut Context<Self>) -> AnyElement {
        let listener = cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.plus_menu_open = false;
            this.temporary_card = Some(TemporaryCard::Translate);
            cx.notify();
        });
        div()
            .id("plus-menu")
            .absolute()
            .left(px(OUTER_PADDING))
            .bottom(px(composer_height + 8.0))
            .w(px(230.0))
            .rounded(px(10.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .occlude()
            .shadow(vec![gpui::BoxShadow {
                color: rgba(0x00000080).into(),
                blur_radius: px(18.0),
                spread_radius: px(0.0),
                offset: point(px(0.0), px(6.0)),
            }])
            .child(
                div()
                    .id("plus-menu-translate")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(listener)
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child("独立翻译"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child("占位入口，后续阶段接入翻译能力"),
                    ),
            )
            .into_any_element()
    }

    fn render_temporary_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let card = self.temporary_card?;
        let close_listener = cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.temporary_card = None;
            this.hotkey_capture = false;
            this.hotkey_capture_error = None;
            cx.notify();
        });

        let body: AnyElement = match card {
            TemporaryCard::Translate => div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child("独立翻译"),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child("Phase 1A 仅提供独立翻译入口占位；选中文本后的独立翻译会在后续阶段接入。"),
                )
                .into_any_element(),
            TemporaryCard::Tasks => div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child("任务"),
                )
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .bg(surface())
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child(
                            self.tool_status
                                .clone()
                                .unwrap_or_else(|| "当前没有运行中的任务。".to_string()),
                        ),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_muted())
                        .child("Phase 2 将在此接入真实任务列表与取消/重试；Phase 1A 只展示本地回显状态。"),
                )
                .into_any_element(),
            TemporaryCard::Resume => {
                let mut rows: Vec<AnyElement> = Vec::new();
                for session in &self.fictional_sessions {
                    let owned = session.clone();
                    let listener = cx.listener(
                        move |this: &mut NeogentView,
                              _event: &ClickEvent,
                              window: &mut Window,
                              cx: &mut Context<NeogentView>| {
                            this.resume_session(&owned, cx);
                            window.focus(&this.focus_handle);
                        },
                    );
                    rows.push(
                        div()
                            .id(SharedString::from(format!("resume-{}", session.id)))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .w_full()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .hover(|style| style.bg(surface_hover()))
                            .cursor_pointer()
                            .on_click(listener)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_family(UI_FONT)
                                            .text_color(text_primary())
                                            .child(session.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.0))
                                            .font_family(UI_FONT)
                                            .text_color(text_muted())
                                            .child(format!(
                                                "{} · {}",
                                                session.updated_label, session.status
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_secondary())
                                    .child(session.summary.clone()),
                            )
                            .into_any_element(),
                    );
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child("恢复会话"),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child("Phase 1A 展示本地虚构会话；也可以在输入框键入 /resume 搜索。"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .children(rows),
                    )
                    .into_any_element()
            }
            TemporaryCard::Settings => {
                let status = self.hotkey.borrow().status().clone();
                let active_label = status
                    .active()
                    .map(|config| config.as_string())
                    .unwrap_or_else(|| "未注册".to_string());
                let warning_text = status.warning();
                let mut children: Vec<AnyElement> = Vec::new();
                children.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_family(UI_FONT)
                                .text_color(text_primary())
                                .child("快捷键设置"),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_family(MONO_FONT)
                                .text_color(accent())
                                .child(format!("当前生效：{active_label}")),
                        )
                        .into_any_element(),
                );
                if let Some(warning_text) = warning_text.or_else(|| self.hotkey_capture_error.clone()) {
                    children.push(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .bg(warning_bg())
                            .border_1()
                            .border_color(warning().opacity(0.5))
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(warning())
                            .child(warning_text)
                            .into_any_element(),
                    );
                }
                children.push(
                    div()
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_muted())
                        .child("预设组合")
                        .into_any_element(),
                );
                for (label, combo) in HOTKEY_PRESETS {
                    let parsed = HotkeyConfig::parse(combo).ok();
                    let is_active = parsed == status.active();
                    let config = parsed;
                    let listener = cx.listener(
                        move |this: &mut NeogentView,
                              _event: &ClickEvent,
                              _window: &mut Window,
                              cx: &mut Context<NeogentView>| {
                            if let Some(config) = config {
                                let result = this.apply_hotkey_config(config, cx);
                                this.hotkey_capture_error = result.warning();
                            }
                        },
                    );
                    children.push(
                        div()
                            .id(SharedString::from(format!("hotkey-preset-{combo}")))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(8.0))
                            .bg(if is_active { accent_soft() } else { surface() })
                            .border_1()
                            .border_color(if is_active { accent_border() } else { divider() })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_family(UI_FONT)
                                            .text_color(text_secondary())
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_family(MONO_FONT)
                                            .text_color(text_primary())
                                            .child(combo),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .bg(if is_active { accent_soft() } else { surface_raised() })
                                    .text_size(px(12.0))
                                    .font_family(UI_FONT)
                                    .text_color(if is_active { accent() } else { text_primary() })
                                    .hover(|style| style.bg(surface_hover()))
                                    .cursor_pointer()
                                    .id(SharedString::from(format!("hotkey-use-{combo}")))
                                    .on_click(listener)
                                    .child(if is_active { "使用中" } else { "使用" }),
                            )
                            .into_any_element(),
                    );
                }
                let capture_button_listener = cx.listener(
                    |this: &mut NeogentView,
                     _event: &ClickEvent,
                     window: &mut Window,
                     cx: &mut Context<NeogentView>| {
                        this.hotkey_capture = !this.hotkey_capture;
                        this.hotkey_capture_error = None;
                        window.focus(&this.focus_handle);
                        cx.notify();
                    },
                );
                children.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .pt(px(2.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_family(UI_FONT)
                                .text_color(text_muted())
                                .child("自定义组合"),
                        )
                        .child(
                            div()
                                .id("hotkey-capture")
                                .flex()
                                .items_center()
                                .justify_center()
                                .w_full()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(if self.hotkey_capture { accent_soft() } else { surface_raised() })
                                .border_1()
                                .border_color(if self.hotkey_capture {
                                    accent_border()
                                } else {
                                    divider()
                                })
                                .text_size(px(13.0))
                                .font_family(UI_FONT)
                                .text_color(if self.hotkey_capture { accent() } else { text_primary() })
                                .hover(|style| style.bg(surface_hover()))
                                .cursor_pointer()
                                .on_click(capture_button_listener)
                                .child(if self.hotkey_capture {
                                    "请按下新的组合键（至少一个修饰键，Esc 取消）"
                                } else {
                                    "录制自定义快捷键"
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_family(UI_FONT)
                                .text_color(text_muted())
                                .child("支持 Ctrl / Alt / Shift / Win + 字母、数字、空格或 F1–F12。若组合键已被占用，会保留当前生效的快捷键并在此提示冲突。"),
                        )
                        .into_any_element(),
                );
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .children(children)
                    .into_any_element()
            }
        };

        let card_box = div()
            .w(px(340.0))
            .max_w(px(320.0))
            .rounded(px(12.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(16.0))
            .shadow(vec![gpui::BoxShadow {
                color: rgba(0x00000099).into(),
                blur_radius: px(24.0),
                spread_radius: px(0.0),
                offset: point(px(0.0), px(8.0)),
            }])
            .flex()
            .flex_col()
            .gap(px(12.0))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                |_event: &MouseDownEvent, _window: &mut Window, _cx: &mut App| {},
            )
            .child(div().flex().flex_col().gap(px(8.0)).child(body))
            .child(
                div().flex().flex_row().justify_end().child(
                    div()
                        .id("temporary-card-close")
                        .px(px(12.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .bg(surface_raised())
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .hover(|style| style.bg(surface_hover()))
                        .cursor_pointer()
                        .tooltip(tooltip("关闭（Esc）"))
                        .on_click(close_listener)
                        .child("关闭"),
                ),
            );

        Some(
            div()
                .id("temporary-card")
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .right(px(0.0))
                .bottom(px(0.0))
                .flex()
                .items_center()
                .justify_center()
                .child(card_box)
                .into_any_element(),
        )
    }

    fn render_overlays(&self, composer_height: f32, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut overlays: Vec<AnyElement> = Vec::new();
        let any_overlay =
            self.more_menu_open || self.plus_menu_open || self.temporary_card.is_some();
        if any_overlay {
            let backdrop = div()
                .id("overlay-backdrop")
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .right(px(0.0))
                .bottom(px(0.0))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event: &MouseDownEvent, _window, cx| {
                        this.more_menu_open = false;
                        this.plus_menu_open = false;
                        this.temporary_card = None;
                        this.hotkey_capture = false;
                        this.hotkey_capture_error = None;
                        cx.notify();
                    }),
                )
                .into_any_element();
            overlays.push(backdrop);
        }
        if self.plus_menu_open {
            overlays.push(self.render_plus_menu(composer_height, cx));
        }
        if self.more_menu_open {
            overlays.push(self.render_more_menu(cx));
        }
        if let Some(card) = self.render_temporary_card(cx) {
            overlays.push(card);
        }
        overlays
    }
}

impl Focusable for NeogentView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for NeogentView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.hotkey_capture || self.temporary_card.is_some() {
            return None;
        }
        let start = utf8_from_utf16(&self.input.content, range_utf16.start);
        let end = utf8_from_utf16(&self.input.content, range_utf16.end).max(start);
        let range = start..end;
        *adjusted_range = Some(
            utf16_from_utf8(&self.input.content, range.start)
                ..utf16_from_utf8(&self.input.content, range.end),
        );
        Some(self.input.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if self.hotkey_capture || self.temporary_card.is_some() {
            return None;
        }
        Some(UTF16Selection {
            range: utf16_from_utf8(&self.input.content, self.input.selected_range.start)
                ..utf16_from_utf8(&self.input.content, self.input.selected_range.end),
            reversed: self.input.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.input.marked_range.as_ref().map(|range| {
            utf16_from_utf8(&self.input.content, range.start)
                ..utf16_from_utf8(&self.input.content, range.end)
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.input.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.hotkey_capture || self.temporary_card.is_some() {
            return;
        }
        let was_composing = self.input.marked_range.is_some();
        let range = match range_utf16 {
            Some(range) => {
                let start = utf8_from_utf16(&self.input.content, range.start);
                let end = utf8_from_utf16(&self.input.content, range.end).max(start);
                start..end
            }
            None => self
                .input
                .marked_range
                .clone()
                .unwrap_or_else(|| self.input.selected_range.clone()),
        };
        self.input.replace_range(range, new_text);
        if !new_text.is_empty() {
            if was_composing {
                self.input.commit_guard.mark_committed(Instant::now());
            }
            self.command_dismissed = false;
            self.mark_first_char();
        }
        self.after_input_changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.hotkey_capture || self.temporary_card.is_some() {
            return;
        }
        let range = match range_utf16 {
            Some(range) => {
                let start = utf8_from_utf16(&self.input.content, range.start);
                let end = utf8_from_utf16(&self.input.content, range.end).max(start);
                start..end
            }
            None => self
                .input
                .marked_range
                .clone()
                .unwrap_or_else(|| self.input.selected_range.clone()),
        };
        let start =
            crate::ui::text_layout::clamp_to_char_boundary(&self.input.content, range.start);
        let end = crate::ui::text_layout::clamp_to_char_boundary(&self.input.content, range.end)
            .max(start);
        self.input.content.replace_range(start..end, new_text);
        if new_text.is_empty() {
            self.input.marked_range = None;
            let cursor = start;
            self.input.selected_range = cursor..cursor;
        } else {
            self.input.marked_range = Some(start..start + new_text.len());
            self.input.selected_range = match new_selected_range_utf16 {
                Some(selected) => {
                    let selected_start =
                        start + utf8_from_utf16(new_text, selected.start.min(new_text.len()));
                    let selected_end = start + utf8_from_utf16(new_text, selected.end);
                    selected_start.min(selected_end)..selected_start.max(selected_end)
                }
                None => {
                    let cursor = start + new_text.len();
                    cursor..cursor
                }
            };
            self.command_dismissed = false;
            self.mark_first_char();
        }
        self.input.selection_reversed = false;
        self.after_input_changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.input_layout.as_ref()?;
        let bounds = self.input_bounds.unwrap_or(element_bounds);
        let content = &self.input.content;
        let start_byte = utf8_from_utf16(content, range_utf16.start);
        let end_byte = utf8_from_utf16(content, range_utf16.end).max(start_byte);
        let origin = point(bounds.left(), bounds.top() - self.input.scroll_offset);
        let start_point = layout
            .layout
            .point_for_byte(start_byte)
            .unwrap_or_else(|| point(px(0.0), px(0.0)));
        let end_point = layout
            .layout
            .point_for_byte(end_byte)
            .unwrap_or(start_point);
        Some(Bounds::from_corners(
            point(origin.x + start_point.x, origin.y + start_point.y),
            point(
                origin.x + end_point.x,
                origin.y + end_point.y + layout.layout.line_height,
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.input_layout.as_ref()?;
        let bounds = self.input_bounds?;
        let local = bounds.localize(&point)?;
        let adjusted = gpui::point(local.x, local.y + self.input.scroll_offset);
        let byte = layout.layout.byte_for_point(adjusted);
        Some(utf16_from_utf8(&self.input.content, byte))
    }
}

impl Render for NeogentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let window_width = f32::from(viewport.width).max(1.0);
        let window_height = f32::from(viewport.height).max(1.0);
        let conv_width = (window_width - OUTER_PADDING * 2.0).max(80.0);
        let text_width = input_text_width(viewport.width);
        let layout = build_input_layout(window, &self.input, INPUT_PLACEHOLDER, text_width);
        let input_height = f32::from(layout.visible_height);
        self.input_layout = Some(layout);
        self.input.ensure_cursor_visible(
            self.input_layout
                .as_ref()
                .expect("input layout was just stored"),
        );

        if self.command_menu_visible() {
            let len = command_menu_entries(&self.input.content, &self.fictional_sessions).len();
            if len > 0 && self.command_selected >= len {
                self.command_selected = len - 1;
            }
        }

        let show_welcome = should_show_welcome(&self.messages, self.is_new_session);
        let is_conversation = !self.messages.is_empty();
        let background = self.render_background(window_height, is_conversation);
        let top_bar = self.render_top_bar(cx);
        let main_content: AnyElement = if show_welcome {
            self.render_welcome(cx)
        } else {
            self.render_conversation(conv_width, cx)
        };
        let command_menu = self.render_command_menu(cx);
        let queue_panel = self.render_queue(cx);
        let tool_status = self.render_tool_status();
        let show_jump = self.reading.show_jump_to_bottom();
        let composer = self.render_composer(window, cx);

        // Composer block height (top padding + capsule padding + input + bottom
        // padding) for anchoring the "+" popup.
        let composer_height = input_height + 12.0 + 16.0 + 2.0;

        let focus_handle = self.focus_handle.clone();
        let jump_listener = cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.jump_to_bottom(cx);
        });

        let jump_pill = if show_jump {
            Some(
                div()
                    .flex()
                    .justify_center()
                    .w_full()
                    .pb(px(6.0))
                    .child(
                        div()
                            .id("jump-to-bottom")
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded_full()
                            .bg(popup_bg())
                            .border_1()
                            .border_color(accent_border())
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(accent())
                            .hover(|style| style.bg(surface_hover()))
                            .cursor_pointer()
                            .on_click(jump_listener)
                            .child("回到底部"),
                    )
                    .into_any_element(),
            )
        } else {
            None
        };

        let overlays = self.render_overlays(composer_height, cx);

        div()
            .id("neogent-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg_top())
            .rounded(px(theme::WINDOW_RADIUS))
            .border_1()
            .border_color(border())
            .overflow_hidden()
            .font_family(UI_FONT)
            .text_color(text_primary())
            .track_focus(&focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(background)
            .child(top_bar)
            .child(main_content)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .w_full()
                    .children(jump_pill)
                    .children(command_menu)
                    .children(queue_panel)
                    .children(tool_status)
                    .child(composer),
            )
            .children(overlays)
    }
}

fn messages_for_session(id: &str) -> Vec<DisplayMessage> {
    match id {
        "session-cargo" => vec![
            DisplayMessage::user(
                "cargo-u1",
                "帮我确认 gpui 0.3.0 为什么在 rustc 1.96 下编译失败。",
            ),
            DisplayMessage::assistant(
                "cargo-a1",
                "本地复现到的原因是 **gpui-macros 0.3.0** 使用了 rustc 1.96 尚未稳定的 `trim_prefix_suffix` 方法（E0658）。\n\n因此 Phase 1A 桌面端固定使用 `gpui 0.2.2`，截图与构建验证都以该版本为准。",
            ),
        ],
        "session-mail" => vec![
            DisplayMessage::user("mail-u1", "把这段项目进度整理成三段式英文邮件。"),
            DisplayMessage::assistant(
                "mail-a1",
                "**Subject: Weekly Project Update**\n\n1. Completed the first pass of the local desktop shell and the Windows focus/hotkey checks.\n2. In progress: refining the Markdown rendering and streaming selection behavior.\n3. Next steps: run the real-machine IME and multi-display validation checklist.\n\n（以上为本地虚构示例，无网络生成。）",
            ),
        ],
        _ => fictional_resume_messages(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_for_known_sessions_are_non_empty() {
        for id in ["session-fof", "session-cargo", "session-mail"] {
            let messages = messages_for_session(id);
            assert!(!messages.is_empty());
            assert!(messages.iter().any(|m| m.role == MessageRole::Assistant));
        }
    }

    #[test]
    fn demo_state_cycle_covers_all_four_states() {
        let mut state = DemoState::Empty;
        for expected in DemoState::ALL {
            assert_eq!(state, expected);
            state = state.next();
        }
        assert_eq!(state, DemoState::Empty);
    }
}
