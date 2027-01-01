//! GPUI root view for the metis Windows floating window.
//!
//! One `MetisView` owns the whole window: top bar, welcome page, conversation
//! stream, composer, command menu, temporary cards and popup menus. The view
//! also implements `EntityInputHandler` so the native Windows IME (Microsoft
//! Pinyin, etc.) composes directly into the composer.

pub mod appearance;
pub mod composer_images;
mod conversation;
pub mod fields;
pub mod icons;
pub mod input;
pub mod markdown_view;
pub mod memory_skills;
pub mod message_actions;
pub mod text_layout;
pub mod theme;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, Corners, EntityInputHandler,
    FocusHandle, Focusable, Hsla, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Render, RenderImage, ScrollDelta, ScrollHandle, ScrollWheelEvent,
    SharedString, Subscription, Task, UTF16Selection, Window, WindowControlArea, canvas, div,
    linear_color_stop, linear_gradient, point, prelude::*, px,
};
use metis_agent::ConnectionErrorKind;
use metis_agent::connection::{ConnectionTestResult, FetchModelsResult};
use metis_core::contracts::{ImageAttachment, ImageReference, MAX_IMAGE_ATTACHMENTS};
use metis_core::{
    AccessMode, AppEvent, AppEventKind, AppPaths, MessageRole, RunStatus, SourceLink, ToolPhase,
};

use crate::backend::{
    BackendEvent, FetchModelsInput, McpSettingsInput, McpStateView, McpTestReport,
    ModelProviderInput, Notice, NoticeAction, NoticeLevel, SessionSummary, SessionView,
    StateSnapshot, SubmitError, SubmitOutcomeView, TestProviderModelInput, TranslationEvent,
    WorkspaceChangeView, parse_model_id_input,
};
use crate::platform::PlatformEvent;
use crate::platform::clipboard::{clipboard_sequence_number, read_clipboard_payload_if_sequence};

use crate::metrics::{BenchRecorder, WakeTrace};
use crate::platform::TrayAction;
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
use crate::runtime::{MemoryActionKind, OperationKind, RuntimeBridge, SettingsApply, UiEvent};
use crate::settings::{DesktopSettings, ThemePreference};
use crate::state::{
    AccessModeToggle, COPY_FEEDBACK_DURATION, ComposerToolbarControl, CopyTarget, DemoState,
    DisplayMessage, EnterAction, EscContext, EscOutcome, FICTIONAL_LONG_DRAFT,
    MODEL_LABEL_MAX_CHARS, MODEL_SETTINGS_COMMAND, MessageActionState, QueueModel, ReadingState,
    ResumeSession, SKILLS_SETTINGS_COMMAND, SlashMenuEntry, TextSelection, ToolbarFocusState,
    WorkspaceMenuAction, apply_stream_delta, command_menu_open, fictional_resume_messages,
    fictional_resume_sessions, fictional_running_messages, filter_model_menu_items,
    is_model_command_input, model_short_name, model_tooltip, parse_command_input, resolve_enter,
    resolve_esc, scroll_offset_for_message_top, should_show_welcome,
    slash_menu_entries_with_models, truncate_single_line, workspace_display_label,
    workspace_tooltip, wrap_workspace_path,
};
use composer_images::{
    ComposerState, DecodedImage, PreparedClipboard, THUMB_SIZE, decode_attachment_preview,
    prepare_clipboard_payload,
};

use crate::markdown::MarkdownCache;
use crate::state::StreamRefresh;
use fields::{
    FieldId, content_byte_for_display, display_byte_for_content, display_text, empty_form_fields,
};
use input::{
    InputElement, InputLayout, InputState, build_field_layout, build_input_layout,
    byte_offset_for_mouse, input_text_width, utf8_from_utf16, utf16_from_utf8,
};
use markdown_view::{plain_blocks_from_ast, render_parsed_blocks};
use memory_skills::{ActionCallback, MemorySkillsAction};
use theme::{
    MONO_FONT, OUTER_PADDING, ResolvedTheme, SLOGAN_EN_FONT, SLOGAN_ZH_FONT, TOP_BAR_HEIGHT,
    UI_FONT, WORDMARK_FONT, accent, accent_border, accent_soft, access_full_bg, access_full_border,
    access_full_text, access_restricted_bg, access_restricted_border, access_restricted_text,
    backdrop_scrim, bg_top, border, border_strong, canvas_transparent, composer_bg,
    composer_border, composer_focus_border, cta_bg, cta_bg_hover, cta_fg, danger, danger_fg,
    divider, gradient_end, popup_bg, popup_border, seg_active_bg, seg_bg, shadow_composer,
    shadow_float, shadow_popup, success, surface, surface_hover, surface_raised, surface_subtle,
    text_muted, text_primary, text_secondary, tile_bg, tile_border, tooltip, tooltip_string,
    ui_font_bold, user_bubble, user_bubble_border, warning, warning_bg, watermark_opacity,
};

const INPUT_PLACEHOLDER: &str = "随心输入";
const MODEL_CHIP_MAX_WIDTH: f32 = 176.0;
const ACCESS_MENU_WIDTH: f32 = 240.0;
const WORKSPACE_MENU_WIDTH: f32 = 300.0;
const MODEL_MENU_WIDTH: f32 = 276.0;
const REMOTE_MODELS_VISIBLE_LIMIT: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporaryCard {
    Translate,
    Tasks,
    Resume,
    Settings,
}

#[derive(Debug, Default)]
struct PasteApplyReport {
    inserted_images: usize,
    inserted_text: bool,
    skipped: usize,
    errors: Vec<String>,
    clipboard_changed: bool,
}

impl PasteApplyReport {
    fn changed_content(&self) -> bool {
        self.inserted_images > 0 || self.inserted_text
    }

    fn is_empty(&self) -> bool {
        !self.changed_content()
            && self.skipped == 0
            && self.errors.is_empty()
            && !self.clipboard_changed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Model,
    MemorySkills,
    Mcp,
}

impl SettingsTab {
    const ALL: [SettingsTab; 4] = [
        SettingsTab::General,
        SettingsTab::Model,
        SettingsTab::MemorySkills,
        SettingsTab::Mcp,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::General => "外观与通用",
            SettingsTab::Model => "模型",
            SettingsTab::MemorySkills => "记忆与技能",
            SettingsTab::Mcp => "MCP",
        }
    }

    fn active_field(self) -> FieldId {
        match self {
            SettingsTab::General => FieldId::Composer,
            SettingsTab::Model => FieldId::ModelBaseUrl,
            SettingsTab::MemorySkills => FieldId::MemoryFactInput,
            SettingsTab::Mcp => FieldId::McpEndpoint,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct TranslationUi {
    id: Option<u64>,
    source: String,
    output: String,
    running: bool,
    error: Option<String>,
    committed: bool,
}

impl TranslationUi {
    fn reset(&mut self) {
        self.id = None;
        self.source.clear();
        self.output.clear();
        self.running = false;
        self.error = None;
        self.committed = false;
    }
}

#[derive(Debug, Default, Clone)]
struct ResumeSearchState {
    request_id: u64,
    query: String,
    pending: bool,
    results: Vec<ResumeSession>,
    session_epoch: u64,
}

impl ResumeSearchState {
    fn active(&self) -> bool {
        !self.query.is_empty()
    }

    fn invalidate(&mut self) {
        self.request_id = self.request_id.wrapping_add(1);
        self.query.clear();
        self.pending = false;
        self.results.clear();
    }

    /// Start a new request only when the query or session epoch changed.
    /// Returns `None` for a stable input so holding a key or clicking inside
    /// the field never re-runs the same SQLite query.
    fn begin(&mut self, query: &str, session_epoch: u64) -> Option<u64> {
        if !self.query.is_empty() && self.query == query && self.session_epoch == session_epoch {
            return None;
        }
        self.request_id = self.request_id.wrapping_add(1);
        self.query = query.to_string();
        self.pending = true;
        self.results.clear();
        self.session_epoch = session_epoch;
        Some(self.request_id)
    }

    fn matches(&self, query: &str, session_epoch: u64) -> bool {
        !self.pending && self.query == query && self.session_epoch == session_epoch
    }

    fn mark_failed(&mut self, request_id: u64) {
        if self.request_id == request_id {
            self.pending = false;
            self.results.clear();
        }
    }

    fn apply_result(
        &mut self,
        request_id: u64,
        query: &str,
        session_epoch: u64,
        results: Vec<ResumeSession>,
    ) -> bool {
        if !self.pending
            || self.request_id != request_id
            || self.query != query
            || self.session_epoch != session_epoch
        {
            return false;
        }
        self.pending = false;
        self.results = results;
        true
    }
}

#[derive(Debug, Clone)]
struct PendingSubmit {
    session_hint: Option<String>,
    session_epoch: u64,
    content: String,
    attachments: Vec<ImageAttachment>,
    next_number: u32,
}

/// Snapshot of a composer draft carrying images, retained for failed submits
/// and async model-run failures so the user never loses attached images.
#[derive(Debug, Clone)]
struct SentImageDraft {
    content: String,
    attachments: Vec<ImageAttachment>,
    next_number: u32,
}

/// Composer state saved while editing a queued text message.
#[derive(Debug, Clone)]
struct ComposerDraftSnapshot {
    content: String,
    attachments: Vec<ImageAttachment>,
    next_number: u32,
}

#[derive(Debug, Clone)]
struct PendingSteer {
    session_id: String,
    session_epoch: u64,
}

#[derive(Debug, Clone)]
struct PendingSwitch {
    origin: Option<String>,
    /// `None` represents a newly created session whose id is not known yet.
    target: Option<String>,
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
    pub initial_demo: Option<DemoState>,
    pub bench_mode: bool,
}

type MoreMenuAction = Box<dyn Fn(&mut MetisView, &mut Window, &mut Context<MetisView>)>;

struct TopBarIconSpec {
    id: &'static str,
    icon: icons::UiIcon,
    icon_size: f32,
    tooltip_text: &'static str,
    active: bool,
    rest_color: Hsla,
}

pub struct MetisView {
    settings: DesktopSettings,
    resolved_theme: ResolvedTheme,
    env_theme_override: Option<String>,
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
    fields: HashMap<FieldId, InputState>,
    field_layouts: HashMap<FieldId, InputLayout>,
    field_bounds: HashMap<FieldId, Bounds<Pixels>>,
    active_field: FieldId,
    composer_before_edit: Option<ComposerDraftSnapshot>,
    composer_images: ComposerState,
    history_image_previews: HashMap<String, Arc<RenderImage>>,
    history_image_pending: HashSet<String>,
    history_image_failed: HashSet<String>,
    history_preview: Option<String>,
    sent_image_drafts: HashMap<String, SentImageDraft>,
    /// Session ids whose image-bearing run reported `RunFinished::Failed`
    /// before the matching `UiEvent::Submit` success was handled.
    failed_image_run_sessions: HashSet<String>,

    snapshot: StateSnapshot,
    demo_mode: bool,
    loaded_session_id: Option<String>,
    last_loaded_draft: String,
    history_start: usize,
    session_epoch: u64,
    request_counter: u64,
    resume_search: ResumeSearchState,
    pending_submits: HashMap<u64, PendingSubmit>,
    pending_steers: HashMap<u64, PendingSteer>,
    pending_switches: VecDeque<PendingSwitch>,

    messages: Vec<DisplayMessage>,
    markdown_cache: MarkdownCache,
    stream_refresh: StreamRefresh,
    fictional_sessions: Vec<ResumeSession>,
    resume_sessions: Vec<ResumeSession>,
    demo_state: DemoState,
    session_id: String,
    session_title: Option<String>,
    is_new_session: bool,
    session_counter: u64,
    message_counter: u64,
    busy: bool,
    active_run_id: Option<String>,
    active_assistant_id: Option<String>,
    tool_status: Option<String>,
    queue: QueueModel,
    editing_queue_id: Option<String>,

    settings_tab: SettingsTab,
    settings_dirty: bool,
    settings_error: Option<String>,
    settings_info: Option<String>,
    mcp_enabled_input: bool,
    editing_provider_id: Option<String>,
    editing_provider_is_new: bool,
    editing_provider_models: Vec<String>,
    editing_provider_active_model: Option<String>,
    model_test_result: Option<ConnectionTestResult>,
    model_test_running: bool,
    remote_models_fetching: bool,
    remote_models_result: Option<FetchModelsResult>,
    mcp_test_result: Option<McpTestReport>,
    mcp_test_running: bool,
    translation: TranslationUi,
    notice: Option<Notice>,
    confirm_clear_history: bool,
    tool_steps_expanded: bool,

    selection: Option<TextSelection>,
    copied_code_key: Option<String>,
    message_actions: MessageActionState,
    message_layout: Rc<RefCell<conversation::MessageLayout>>,
    reading: ReadingState,
    scroll_handle: ScrollHandle,

    command_dismissed: bool,
    command_selected: usize,
    more_menu_open: bool,
    plus_menu_open: bool,
    model_menu_open: bool,
    access_mode_toggle: AccessModeToggle,
    workspace_menu_open: bool,
    workspace_menu_selection: WorkspaceMenuAction,
    toolbar_focus: ToolbarFocusState,
    workspace_pick_pending: Option<u64>,
    workspace_pick_relocate: bool,
    workspace_default_pending: bool,
    pending_workspace_draft_bind: bool,
    plus_menu_selection: usize,
    access_menu_selected: AccessMode,
    model_menu_selection: usize,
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

impl MetisView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, deps: ViewDeps) -> Self {
        let hotkey_debouncer = HotkeyDebouncer::default();
        let fictional_sessions = fictional_resume_sessions();
        let demo_mode = deps.initial_demo.is_some();
        let initial_demo = deps.initial_demo.unwrap_or(DemoState::Empty);
        let env_theme_override = std::env::var("METIS_THEME").ok();
        let resolved_theme = theme::resolve_theme(
            deps.settings.theme,
            window.appearance(),
            env_theme_override.as_deref(),
        );
        theme::set_active_theme(resolved_theme);
        let mut view = Self {
            settings: deps.settings,
            resolved_theme,
            env_theme_override,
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
            fields: empty_form_fields().into_iter().collect(),
            field_layouts: HashMap::new(),
            field_bounds: HashMap::new(),
            active_field: FieldId::Composer,
            composer_before_edit: None,
            composer_images: ComposerState::new(),
            history_image_previews: HashMap::new(),
            history_image_pending: HashSet::new(),
            history_image_failed: HashSet::new(),
            history_preview: None,
            sent_image_drafts: HashMap::new(),
            failed_image_run_sessions: HashSet::new(),
            snapshot: StateSnapshot::empty(),
            demo_mode,
            loaded_session_id: Some("__uninitialized__".into()),
            last_loaded_draft: String::new(),
            history_start: 0,
            session_epoch: 0,
            request_counter: 0,
            resume_search: ResumeSearchState::default(),
            pending_submits: HashMap::new(),
            pending_steers: HashMap::new(),
            pending_switches: VecDeque::new(),
            messages: Vec::new(),
            markdown_cache: MarkdownCache::default(),
            stream_refresh: StreamRefresh::default(),
            fictional_sessions,
            resume_sessions: Vec::new(),
            demo_state: initial_demo,
            session_id: "session-local-1".into(),
            session_title: None,
            is_new_session: true,
            session_counter: 1,
            message_counter: 0,
            busy: false,
            active_run_id: None,
            active_assistant_id: None,
            tool_status: None,
            queue: QueueModel::new(),
            editing_queue_id: None,
            settings_tab: SettingsTab::Model,
            settings_dirty: false,
            settings_error: None,
            settings_info: None,
            mcp_enabled_input: true,
            editing_provider_id: None,
            editing_provider_is_new: false,
            editing_provider_models: Vec::new(),
            editing_provider_active_model: None,
            model_test_result: None,
            model_test_running: false,
            remote_models_fetching: false,
            remote_models_result: None,
            mcp_test_result: None,
            mcp_test_running: false,
            translation: TranslationUi::default(),
            notice: None,
            confirm_clear_history: false,
            tool_steps_expanded: false,
            selection: None,
            copied_code_key: None,
            message_actions: MessageActionState::new(),
            message_layout: Default::default(),
            reading: ReadingState::default(),
            scroll_handle: ScrollHandle::new(),
            command_dismissed: false,
            command_selected: 0,
            more_menu_open: false,
            plus_menu_open: false,
            model_menu_open: false,
            access_mode_toggle: AccessModeToggle::new(AccessMode::Restricted),
            workspace_menu_open: false,
            workspace_menu_selection: WorkspaceMenuAction::PickFolder,
            toolbar_focus: ToolbarFocusState::new(),
            workspace_pick_pending: None,
            workspace_pick_relocate: false,
            workspace_default_pending: false,
            pending_workspace_draft_bind: false,
            plus_menu_selection: 0,
            access_menu_selected: AccessMode::Restricted,
            model_menu_selection: 0,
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
        if demo_mode {
            // Development-only `--demo` entry keeps the Phase 1A fictional
            // visual states available without touching the real backend.
            view.apply_demo_state(initial_demo, cx);
        } else {
            let snapshot = view.runtime.snapshot().clone();
            view.apply_snapshot(snapshot, cx);
            if let Some(notice) = view
                .runtime
                .backend()
                .and_then(|backend| backend.take_startup_notice())
            {
                view.notice = Some(notice);
            }
            if let Some(error) = view.runtime.startup_error().map(str::to_string) {
                view.notice = Some(Notice {
                    level: NoticeLevel::Error,
                    message: format!("后端启动失败：{error}"),
                    action: None,
                });
            }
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
        let appearance = cx.observe_window_appearance(window, |this, window, cx| {
            let resolved = theme::resolve_theme(
                this.settings.theme,
                window.appearance(),
                this.env_theme_override.as_deref(),
            );
            if resolved != this.resolved_theme {
                this.resolved_theme = resolved;
                theme::set_active_theme(resolved);
                cx.notify();
            }
        });
        self._subscriptions.push(activation);
        self._subscriptions.push(bounds);
        self._subscriptions.push(appearance);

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
        if !self.runtime.save_desktop_settings(self.settings.clone()) {
            tracing::warn!("failed to queue desktop settings save");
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
        self.save_current_scroll_anchor();
        self.save_composer_draft();
        self.persist_settings();
        self.runtime.request_flush();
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
        self.save_current_scroll_anchor();
        self.save_composer_draft();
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
                    self.close_composer_menus();
                    self.open_settings_tab(SettingsTab::General);
                    self.show_window("tray", window, cx);
                    cx.notify();
                }
                TrayAction::Quit => self.quit_app(window, cx),
            },
            PlatformEvent::SecondInstanceWake => {
                self.show_window("second-instance", window, cx);
            }
            PlatformEvent::Backend(event) => self.handle_backend_event(event, window, cx),
            PlatformEvent::Ui(event) => self.handle_ui_event(event, window, cx),
        }
    }

    fn next_message_id(&mut self) -> u64 {
        self.message_counter += 1;
        self.message_counter
    }

    fn next_request_id(&mut self) -> u64 {
        self.request_counter = self.request_counter.wrapping_add(1);
        self.request_counter
    }

    fn current_session(&self) -> Option<&SessionView> {
        self.snapshot.current.as_ref()
    }

    fn model_ready(&self) -> bool {
        self.snapshot.model.configured && self.snapshot.model.has_api_key
    }

    fn set_notice(
        &mut self,
        level: NoticeLevel,
        message: impl Into<String>,
        action: Option<NoticeAction>,
    ) {
        self.notice = Some(Notice {
            level,
            message: message.into(),
            action,
        });
    }

    fn open_settings_tab(&mut self, tab: SettingsTab) {
        self.settings_tab = tab;
        self.settings_error = None;
        self.settings_info = None;
        self.settings_dirty = false;
        self.temporary_card = Some(TemporaryCard::Settings);
        self.more_menu_open = false;
        self.close_composer_menus();
        self.toolbar_focus.clear();
        self.remote_models_result = None;
        self.remote_models_fetching = false;
        self.model_test_result = None;
        self.editing_provider_is_new = false;
        self.sync_settings_fields_from_snapshot();
        self.active_field = tab.active_field();
        if tab == SettingsTab::MemorySkills {
            self.set_field_text(FieldId::MemoryFactInput, "");
            self.refresh_memory_skills_state();
        }
    }

    /// Ask the backend to re-scan memory files and skill roots on the ordered
    /// worker; the resulting snapshot arrives through the platform channel.
    fn refresh_memory_skills_state(&mut self) {
        if self.demo_mode {
            return;
        }
        if let Err(error) = self.runtime.refresh_memory_skills() {
            tracing::warn!(%error, "failed to queue memory/skills refresh");
        }
    }

    fn open_memory_skills_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.set_content("");
        self.command_dismissed = false;
        self.command_selected = 0;
        self.sync_resume_search();
        self.open_settings_tab(SettingsTab::MemorySkills);
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Switch the builtin-tool access mode through the ordered worker
    /// (persisted to `config.toml`) or locally in demo mode.
    fn set_access_mode(&mut self, mode: AccessMode, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.access_mode_toggle.select(mode);
            self.snapshot.access_mode = mode;
            cx.notify();
            return;
        }
        match self.runtime.set_access_mode(mode) {
            Ok(()) => {
                // Show the selection immediately; the result event confirms
                // or rolls the toggle back to the last snapshot mode.
                self.access_mode_toggle.select(mode);
            }
            Err(error) => {
                self.access_mode_toggle.close_menu();
                self.set_notice(NoticeLevel::Error, error, None);
            }
        }
        cx.notify();
    }

    fn close_composer_menus(&mut self) {
        self.plus_menu_open = false;
        self.model_menu_open = false;
        self.access_mode_toggle.close_menu();
        self.workspace_menu_open = false;
    }

    fn composer_menu_open(&self) -> bool {
        self.plus_menu_open
            || self.model_menu_open
            || self.access_mode_toggle.menu_open()
            || self.workspace_menu_open
    }

    fn workspace_change_pending(&self) -> bool {
        self.workspace_pick_pending.is_some() || self.workspace_default_pending
    }

    fn session_has_conversation(&self) -> bool {
        self.snapshot.current.as_ref().is_some_and(|session| {
            !session.messages.is_empty()
                || session.active_run.is_some()
                || !session.queue.is_empty()
        })
    }

    fn session_has_active_run(&self) -> bool {
        self.snapshot
            .current
            .as_ref()
            .is_some_and(|session| session.active_run.is_some())
    }

    /// Explicit in-place repair is only offered while the current root is
    /// unavailable, no run is active, and no other workspace change is pending.
    fn workspace_relocate_enabled(&self) -> bool {
        !self.snapshot.workspace.available
            && !self.session_has_active_run()
            && !self.workspace_change_pending()
    }

    fn open_workspace_menu(&mut self) {
        if self.workspace_change_pending() {
            return;
        }
        self.more_menu_open = false;
        self.plus_menu_open = false;
        self.model_menu_open = false;
        self.access_mode_toggle.close_menu();
        self.workspace_menu_open = true;
        self.workspace_menu_selection = if self.workspace_relocate_enabled() {
            WorkspaceMenuAction::Relocate
        } else {
            WorkspaceMenuAction::PickFolder
        };
        self.toolbar_focus.focus(ComposerToolbarControl::Workspace);
    }

    fn toggle_workspace_menu(&mut self) {
        if self.workspace_change_pending() {
            return;
        }
        if self.workspace_menu_open {
            self.workspace_menu_open = false;
        } else {
            self.open_workspace_menu();
        }
    }

    fn activate_toolbar_control(
        &mut self,
        control: ComposerToolbarControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toolbar_focus.focus(control);
        match control {
            ComposerToolbarControl::Plus => {
                self.more_menu_open = false;
                self.model_menu_open = false;
                self.access_mode_toggle.close_menu();
                self.workspace_menu_open = false;
                self.plus_menu_open = !self.plus_menu_open;
                self.plus_menu_selection = 0;
            }
            ComposerToolbarControl::AccessMode => {
                self.more_menu_open = false;
                self.plus_menu_open = false;
                self.model_menu_open = false;
                self.workspace_menu_open = false;
                self.access_mode_toggle.toggle_menu();
                if self.access_mode_toggle.menu_open() {
                    self.access_menu_selected = self.access_mode_toggle.mode();
                }
            }
            ComposerToolbarControl::Workspace => self.toggle_workspace_menu(),
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn activate_plus_menu_action(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.plus_menu_open = false;
        self.plus_menu_selection = 0;
        match index {
            1 => {
                self.active_field = FieldId::Composer;
                self.paste_clipboard(window, cx);
            }
            _ => self.open_translate_card(),
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn activate_workspace_action(
        &mut self,
        action: WorkspaceMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_change_pending() {
            return;
        }
        match action {
            WorkspaceMenuAction::Relocate => {
                if self.workspace_relocate_enabled() {
                    self.dispatch_workspace_relocate(window, cx);
                }
            }
            WorkspaceMenuAction::PickFolder => self.dispatch_workspace_pick(window, cx),
            WorkspaceMenuAction::RestoreDefault => {
                if !self.snapshot.workspace.is_default {
                    self.dispatch_workspace_restore_default(cx);
                }
            }
        }
    }

    fn dispatch_workspace_pick(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace_change_pending() {
            return;
        }
        self.workspace_menu_open = false;
        if self.demo_mode {
            self.set_notice(
                NoticeLevel::Info,
                "演示模式不会打开系统文件夹选择对话框",
                None,
            );
            cx.notify();
            return;
        }
        self.save_composer_draft();
        let request_id = self.next_request_id();
        let session_id = self.snapshot.active_session_id.clone();
        self.pending_workspace_draft_bind =
            session_id.is_none() && self.loaded_session_id.is_none();
        self.workspace_pick_pending = Some(request_id);
        self.workspace_pick_relocate = false;
        let hwnd = self.hwnd;
        if let Err(error) = self
            .runtime
            .pick_workspace_folder(request_id, session_id, hwnd)
        {
            self.workspace_pick_pending = None;
            self.pending_workspace_draft_bind = false;
            self.set_notice(NoticeLevel::Error, error, None);
        }
        cx.notify();
    }

    /// Open the native picker and explicitly repair the unavailable workspace
    /// root in place on the current session (history, draft and queue stay).
    fn dispatch_workspace_relocate(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace_change_pending() {
            return;
        }
        self.workspace_menu_open = false;
        if self.demo_mode {
            self.set_notice(
                NoticeLevel::Info,
                "演示模式不会打开系统文件夹选择对话框",
                None,
            );
            cx.notify();
            return;
        }
        if !self.workspace_relocate_enabled() {
            cx.notify();
            return;
        }
        self.save_composer_draft();
        let request_id = self.next_request_id();
        let session_id = self.snapshot.active_session_id.clone();
        self.pending_workspace_draft_bind = false;
        self.workspace_pick_pending = Some(request_id);
        self.workspace_pick_relocate = true;
        let hwnd = self.hwnd;
        if let Err(error) = self
            .runtime
            .relocate_workspace_folder(request_id, session_id, hwnd)
        {
            self.workspace_pick_pending = None;
            self.workspace_pick_relocate = false;
            self.set_notice(NoticeLevel::Error, error, None);
        }
        cx.notify();
    }

    fn dispatch_workspace_restore_default(&mut self, cx: &mut Context<Self>) {
        if self.workspace_change_pending() {
            return;
        }
        self.workspace_menu_open = false;
        if self.demo_mode {
            self.snapshot.workspace.is_default = true;
            self.snapshot.workspace.available = true;
            cx.notify();
            return;
        }
        self.save_composer_draft();
        let session_id = self.snapshot.active_session_id.clone();
        self.pending_workspace_draft_bind =
            session_id.is_none() && self.loaded_session_id.is_none();
        self.workspace_default_pending = true;
        if let Err(error) = self.runtime.set_workspace(session_id, None) {
            self.workspace_default_pending = false;
            self.pending_workspace_draft_bind = false;
            self.set_notice(NoticeLevel::Error, error, None);
        }
        cx.notify();
    }

    fn apply_workspace_change(
        &mut self,
        result: Result<WorkspaceChangeView, String>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        match result {
            Ok(change) => {
                self.workspace_menu_open = false;
                self.toolbar_focus.focus(ComposerToolbarControl::Workspace);
                let label = workspace_display_label(
                    &change.workspace.root,
                    change.workspace.is_default,
                    change.workspace.available,
                );
                let message = if change.relocated {
                    format!("已重新定位原会话工作区：{label}")
                } else if change.created_new {
                    format!("已新建会话，当前工作区：{label}")
                } else {
                    format!("当前会话工作区：{label}")
                };
                self.set_notice(NoticeLevel::Info, message, None);
                self.active_field = FieldId::Composer;
                window.focus(&self.focus_handle);
            }
            Err(error) => {
                self.pending_workspace_draft_bind = false;
                self.set_notice(NoticeLevel::Error, error, None);
                self.active_field = FieldId::Composer;
                window.focus(&self.focus_handle);
            }
        }
    }

    fn open_translate_card(&mut self) {
        self.more_menu_open = false;
        self.close_composer_menus();
        self.toolbar_focus.clear();
        self.temporary_card = Some(TemporaryCard::Translate);
        self.active_field = FieldId::TranslateInput;
        if let Some(state) = self.fields.get_mut(&FieldId::TranslateInput)
            && state.content.is_empty()
        {
            state.set_content("");
        }
    }

    fn set_field_text(&mut self, field: FieldId, text: &str) {
        if let Some(state) = self.fields.get_mut(&field)
            && state.content != text
        {
            state.set_content(text);
        }
    }

    fn load_provider_into_editor(&mut self, provider_id: &str) {
        let Some(provider) = self
            .snapshot
            .model
            .providers
            .iter()
            .find(|item| item.id.eq_ignore_ascii_case(provider_id))
            .cloned()
        else {
            return;
        };
        let active_under_provider = if self
            .snapshot
            .model
            .active_provider_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(&provider.id))
            && provider
                .models
                .iter()
                .any(|model| model == &self.snapshot.model.model_name)
        {
            Some(self.snapshot.model.model_name.clone())
        } else {
            provider.models.first().cloned()
        };
        self.editing_provider_id = Some(provider.id);
        self.editing_provider_is_new = false;
        self.editing_provider_models = provider.models;
        self.editing_provider_active_model = active_under_provider;
        self.set_field_text(FieldId::ModelProviderName, &provider.name);
        self.set_field_text(FieldId::ModelBaseUrl, &provider.endpoint);
        self.set_field_text(FieldId::ModelName, "");
        self.set_field_text(FieldId::ModelApiKey, "");
        self.set_field_text(FieldId::ModelRemoteFilter, "");
        self.settings_dirty = false;
        self.settings_error = None;
        self.settings_info = None;
        self.model_test_result = None;
        self.remote_models_result = None;
        self.remote_models_fetching = false;
    }

    fn start_new_provider_editor(&mut self) {
        self.editing_provider_id = None;
        self.editing_provider_is_new = true;
        self.editing_provider_models.clear();
        self.editing_provider_active_model = None;
        self.set_field_text(FieldId::ModelProviderName, "");
        self.set_field_text(FieldId::ModelBaseUrl, "");
        self.set_field_text(FieldId::ModelName, "");
        self.set_field_text(FieldId::ModelApiKey, "");
        self.set_field_text(FieldId::ModelRemoteFilter, "");
        self.settings_dirty = false;
        self.settings_error = None;
        self.settings_info = None;
        self.model_test_result = None;
        self.remote_models_result = None;
        self.remote_models_fetching = false;
        self.active_field = FieldId::ModelBaseUrl;
    }

    fn select_model(
        &mut self,
        provider_id: String,
        model_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model_menu_open = false;
        if self.demo_mode {
            if let Some(target) = self
                .snapshot
                .model
                .selectable
                .iter()
                .find(|item| item.provider_id == provider_id && item.model_name == model_name)
                .cloned()
            {
                self.snapshot.model.active_provider_id = Some(target.provider_id.clone());
                self.snapshot.model.active_provider_name = target.provider_name.clone();
                self.snapshot.model.base_url = target.endpoint.clone();
                self.snapshot.model.model_name = target.model_name.clone();
                self.snapshot.model.configured = true;
                for item in &mut self.snapshot.model.selectable {
                    item.active = item.provider_id == target.provider_id
                        && item.model_name == target.model_name;
                }
            }
            window.focus(&self.focus_handle);
            cx.notify();
            return;
        }
        if let Err(error) = self.runtime.select_active_model(provider_id, model_name) {
            self.set_notice(NoticeLevel::Error, error, None);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn add_draft_models_from_input(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let raw = self.state(FieldId::ModelName).content.clone();
        let parsed = parse_model_id_input(&raw);
        if parsed.is_empty() {
            return false;
        }
        let mut added_any = false;
        for model in parsed {
            if !self
                .editing_provider_models
                .iter()
                .any(|existing| existing == &model)
            {
                self.editing_provider_models.push(model.clone());
                if self.editing_provider_active_model.is_none() {
                    self.editing_provider_active_model = Some(model);
                }
                added_any = true;
            }
        }
        self.set_field_text(FieldId::ModelName, "");
        self.after_field_changed(FieldId::ModelName, window, cx);
        if added_any {
            self.settings_dirty = true;
            self.settings_error = None;
            self.settings_info = None;
        }
        added_any
    }

    fn toggle_remote_model(&mut self, model_id: &str) {
        if let Some(pos) = self
            .editing_provider_models
            .iter()
            .position(|existing| existing == model_id)
        {
            self.editing_provider_models.remove(pos);
            if self.editing_provider_active_model.as_deref() == Some(model_id) {
                self.editing_provider_active_model = self.editing_provider_models.first().cloned();
            }
        } else {
            self.editing_provider_models.push(model_id.to_string());
            if self.editing_provider_active_model.is_none() {
                self.editing_provider_active_model = Some(model_id.to_string());
            }
        }
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info = None;
    }

    fn remove_draft_model(&mut self, model_id: &str) {
        if let Some(pos) = self
            .editing_provider_models
            .iter()
            .position(|existing| existing == model_id)
        {
            self.editing_provider_models.remove(pos);
            if self.editing_provider_active_model.as_deref() == Some(model_id) {
                self.editing_provider_active_model = self.editing_provider_models.first().cloned();
            }
            self.settings_dirty = true;
            self.settings_error = None;
            self.settings_info = None;
        }
    }

    fn sync_settings_fields_from_snapshot(&mut self) {
        if self.settings_dirty {
            return;
        }
        let model = self.snapshot.model.clone();
        let mcp = self.snapshot.mcp.clone();
        if !self.editing_provider_is_new {
            let target_provider = self
                .editing_provider_id
                .as_deref()
                .and_then(|id| {
                    model
                        .providers
                        .iter()
                        .find(|provider| provider.id.eq_ignore_ascii_case(id))
                })
                .or_else(|| {
                    model.active_provider_id.as_deref().and_then(|id| {
                        model
                            .providers
                            .iter()
                            .find(|provider| provider.id.eq_ignore_ascii_case(id))
                    })
                })
                .or_else(|| model.providers.first())
                .cloned();
            if let Some(provider) = target_provider {
                let active_under = if model
                    .active_provider_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&provider.id))
                    && provider.models.iter().any(|m| m == &model.model_name)
                {
                    Some(model.model_name.clone())
                } else {
                    provider.models.first().cloned()
                };
                self.editing_provider_id = Some(provider.id);
                self.editing_provider_models = provider.models;
                self.editing_provider_active_model = active_under;
                self.set_field_text(FieldId::ModelProviderName, &provider.name);
                self.set_field_text(FieldId::ModelBaseUrl, &provider.endpoint);
                self.set_field_text(FieldId::ModelName, "");
                self.set_field_text(FieldId::ModelApiKey, "");
            } else {
                self.editing_provider_id = None;
                self.editing_provider_models.clear();
                self.editing_provider_active_model = None;
                self.set_field_text(FieldId::ModelProviderName, "");
                self.set_field_text(FieldId::ModelBaseUrl, &model.base_url);
                self.set_field_text(FieldId::ModelName, &model.model_name);
                self.set_field_text(FieldId::ModelApiKey, "");
            }
        }
        self.set_field_text(FieldId::McpServerName, &mcp.server_name);
        self.set_field_text(FieldId::McpEndpoint, &mcp.endpoint);
        self.set_field_text(FieldId::McpToken, "");
        self.set_field_text(FieldId::McpAllowedTools, &mcp.allowed_tools.join(", "));
        self.mcp_enabled_input = mcp.enabled;
    }

    fn apply_snapshot(&mut self, snapshot: StateSnapshot, cx: &mut Context<Self>) {
        let resume_history_changed = snapshot.sessions != self.snapshot.sessions;
        if resume_history_changed {
            update_resume_rows(
                &mut self.resume_sessions,
                &self.snapshot.sessions,
                &snapshot.sessions,
            );
        }
        let active = snapshot.active_session_id.clone();
        let previous = self.loaded_session_id.clone();
        let session_changed = previous.as_deref() != active.as_deref()
            || previous.as_deref() == Some("__uninitialized__");
        if session_changed
            || snapshot
                .current
                .as_ref()
                .is_some_and(|s| s.messages.len() < self.messages.len())
        {
            self.history_start = 0;
            self.markdown_cache.clear();
            self.stream_refresh = StreamRefresh::default();
        }
        // A first-turn submit creates the backend session behind the user's
        // back. Its snapshot belongs to the pending submit and must not reset
        // the composer or drop text typed after pressing Enter.
        let workspace_draft_bind = session_changed
            && previous.is_none()
            && active.is_some()
            && self.pending_workspace_draft_bind;
        if workspace_draft_bind {
            self.pending_workspace_draft_bind = false;
        }
        let linked_first_turn = workspace_draft_bind
            || (session_changed
                && previous.is_none()
                && active.is_some()
                && snapshot.current.as_ref().is_some_and(|current| {
                    self.pending_submits.values().any(|pending| {
                        pending.session_hint.is_none()
                            && current.messages.iter().any(|message| {
                                message.role == MessageRole::User
                                    && message.content == pending.content
                            })
                    })
                }));
        if let Some(current) = snapshot.current.as_ref() {
            self.session_id = current.id.clone();
            self.session_title = if current.messages.is_empty() && current.title == "新会话" {
                None
            } else {
                Some(current.title.clone())
            };
            self.is_new_session = current.messages.is_empty();
            let active_assistant = current
                .active_run
                .as_ref()
                .map(|run| format!("assistant-{}", run.id));
            self.message_layout.borrow_mut().reconcile(
                &mut self.messages,
                &current.messages,
                active_assistant.as_deref(),
            );
            self.busy = current.active_run.is_some();
            self.active_run_id = current.active_run.as_ref().map(|run| run.id.clone());
            self.active_assistant_id = active_assistant;
            let server_items: Vec<(String, String)> = current
                .queue
                .iter()
                .map(|item| (item.id.clone(), item.content.clone()))
                .collect();
            self.queue.sync_from_server(&server_items);
            if let Some(editing) = self.editing_queue_id.clone()
                && !server_items.iter().any(|(id, _)| id == &editing)
            {
                self.editing_queue_id = None;
                if let Some(restored) = self.composer_before_edit.take() {
                    self.apply_composer_draft(
                        restored.content.clone(),
                        &restored.attachments,
                        restored.next_number,
                        cx,
                    );
                    self.last_loaded_draft = self.input.content.clone();
                }
            }
            if session_changed {
                self.scroll_handle = ScrollHandle::new();
                self.selection = None;
                self.message_actions.clear();
                self.message_layout.borrow_mut().clear();
                self.command_dismissed = false;
                self.command_selected = 0;
                self.tool_steps_expanded = false;
                self.close_composer_menus();
                self.toolbar_focus.clear();
                if linked_first_turn {
                    // Keep the locally owned composer contents and the current
                    // epoch so the pending submit result still belongs here.
                    self.loaded_session_id = active.clone();
                    if let Some(active_id) = active.as_deref() {
                        self.bind_composer_draft_to_session(active_id);
                    }
                    if self.temporary_card.is_none() {
                        self.active_field = FieldId::Composer;
                    }
                    if self.reading.should_auto_scroll() && !current.messages.is_empty() {
                        self.scroll_handle.scroll_to_bottom();
                    }
                } else {
                    self.session_epoch = self.session_epoch.wrapping_add(1);
                    self.failed_image_run_sessions.clear();
                    let (first, offset) =
                        conversation::restore(&self.messages, current.scroll_anchor.as_deref());
                    self.history_start = first;
                    if let Some(y) = offset {
                        self.scroll_handle.set_offset(point(px(0.), px(y)));
                        self.reading = ReadingState {
                            at_bottom: false,
                            user_reading_history: true,
                        };
                    } else {
                        self.scroll_handle.scroll_to_bottom();
                        self.reading = ReadingState::default();
                    }
                    self.last_loaded_draft = current.draft.clone();
                    self.apply_composer_draft(
                        current.draft.clone(),
                        &current.draft_attachments,
                        current.draft_next_number,
                        cx,
                    );
                    self.loaded_session_id = active.clone();
                    if self.temporary_card.is_none() {
                        self.active_field = FieldId::Composer;
                    }
                }
            } else if self.reading.should_auto_scroll() && !current.messages.is_empty() {
                // The local composer is authoritative for an unchanged
                // session: snapshots never overwrite in-progress input and
                // stale snapshots cannot resurrect an already-sent draft.
                self.scroll_handle.scroll_to_bottom();
            }
        } else if session_changed {
            self.session_epoch = self.session_epoch.wrapping_add(1);
            self.loaded_session_id = None;
            self.session_id.clear();
            self.session_title = None;
            self.is_new_session = true;
            self.messages.clear();
            self.history_start = 0;
            self.selection = None;
            self.message_actions.clear();
            self.message_layout.borrow_mut().clear();
            self.busy = false;
            self.active_run_id = None;
            self.active_assistant_id = None;
            self.queue = QueueModel::new();
            self.editing_queue_id = None;
            self.composer_before_edit = None;
            self.input.set_content("");
            self.composer_images.reset();
            self.history_preview = None;
            self.last_loaded_draft.clear();
            self.scroll_handle = ScrollHandle::new();
            self.reading = ReadingState::default();
            if self.temporary_card.is_none() {
                self.active_field = FieldId::Composer;
            }
        }
        self.access_mode_toggle
            .sync_from_backend(snapshot.access_mode);
        if resume_history_changed && self.resume_search.active() {
            // History or draft presence changed while `/resume <query>` is
            // cached: drop the stale result set and let the sync below issue
            // a fresh request for the same input.
            self.resume_search.invalidate();
            self.runtime.cancel_session_search();
        }
        while let Some(front) = self.pending_switches.front() {
            let resolved = match &front.target {
                Some(target) => active.as_deref() == Some(target.as_str()),
                None => active.is_some() && active != front.origin,
            };
            if resolved {
                self.pending_switches.pop_front();
            } else {
                break;
            }
        }
        self.snapshot = snapshot;
        self.sync_settings_fields_from_snapshot();
        self.sync_resume_search();
        cx.notify();
    }

    fn handle_backend_event(
        &mut self,
        event: BackendEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        match event {
            BackendEvent::Snapshot(snapshot) => {
                self.apply_snapshot(*snapshot, cx);
            }
            BackendEvent::App(event) => self.handle_app_event(event, window, cx),
            BackendEvent::Translation(event) => self.handle_translation_event(event, cx),
            BackendEvent::ModelTest(result) => {
                self.model_test_running = false;
                self.model_test_result = Some(result);
                cx.notify();
            }
            BackendEvent::ModelsFetched {
                provider_id,
                result,
            } => {
                let matches_editor = match (&self.editing_provider_id, &provider_id) {
                    (Some(current), Some(incoming)) => current.eq_ignore_ascii_case(incoming),
                    (None, None) => true,
                    _ => false,
                };
                if matches_editor {
                    self.remote_models_fetching = false;
                    self.remote_models_result = Some(result);
                    self.set_field_text(FieldId::ModelRemoteFilter, "");
                    cx.notify();
                }
            }
            BackendEvent::McpTest(report) => {
                self.mcp_test_running = false;
                self.mcp_test_result = Some(report);
                cx.notify();
            }
            BackendEvent::Notice(notice) => {
                self.notice = Some(notice);
                cx.notify();
            }
        }
    }

    fn handle_app_event(&mut self, event: AppEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let AppEventKind::RunFinished { status, .. } = &event.kind {
            if matches!(status, RunStatus::Failed) {
                if let Some(sent) = self.sent_image_drafts.remove(&event.session_id) {
                    if !self.demo_mode {
                        self.restore_failed_image_draft(&event.session_id, sent, window, cx);
                    }
                } else if !self.demo_mode
                    && self.pending_submits.values().any(|pending| {
                        !pending.attachments.is_empty()
                            && (pending.session_hint.as_deref() == Some(event.session_id.as_str())
                                || pending.session_hint.is_none())
                    })
                {
                    // A fast failure can beat `UiEvent::Submit` to the UI
                    // queue; remember it so the pending submit restores its
                    // image draft as soon as the session id is known.
                    self.failed_image_run_sessions
                        .insert(event.session_id.clone());
                }
            } else {
                self.sent_image_drafts.remove(&event.session_id);
                self.failed_image_run_sessions.remove(&event.session_id);
            }
        }
        if self.demo_mode
            || event.session_id != self.session_id
            || self.active_run_id.as_deref() != Some(event.run_id.as_str())
        {
            return;
        }
        if let AppEventKind::TextDelta { delta } = event.kind
            && let Some(id) = self.active_assistant_id.as_deref()
        {
            if self.messages.last().is_some_and(|m| m.id != id) {
                self.message_layout.borrow_mut().clear();
            }
            if self
                .stream_refresh
                .chat_delta(&mut self.messages, id, &delta)
            {
                cx.notify();
            }
        }
    }

    fn handle_translation_event(&mut self, event: TranslationEvent, cx: &mut Context<Self>) {
        match event {
            TranslationEvent::Started { id } => {
                self.translation = TranslationUi {
                    id: Some(id),
                    source: self.state(FieldId::TranslateInput).content.clone(),
                    output: String::new(),
                    running: true,
                    error: None,
                    committed: false,
                };
            }
            TranslationEvent::Delta { id, delta } => {
                if self.translation.id == Some(id) {
                    self.translation.output.push_str(&delta);
                    if self.stream_refresh.request() {
                        cx.notify();
                    }
                }
                return;
            }
            TranslationEvent::Finished {
                id,
                ok,
                cancelled,
                message,
                translated,
            } => {
                if self.translation.id == Some(id) {
                    self.translation.running = false;
                    if !translated.trim().is_empty() {
                        self.translation.output = translated;
                    }
                    if ok {
                        self.translation.error = None;
                    } else {
                        self.translation.error = Some(message.unwrap_or_else(|| {
                            if cancelled {
                                "翻译已取消".to_string()
                            } else {
                                "翻译失败".to_string()
                            }
                        }));
                    }
                }
            }
        }
        cx.notify();
    }

    fn handle_ui_event(&mut self, event: UiEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        match event {
            UiEvent::Submit {
                request_id,
                session_hint: _,
                resolved_session_id,
                content: _,
                attachments: _,
                result,
            } => {
                let pending = self.pending_submits.remove(&request_id);
                let same_session = pending
                    .as_ref()
                    .is_some_and(|entry| entry.session_epoch == self.session_epoch);
                match result {
                    Ok(outcome) => {
                        let outcome_session_id = match &outcome {
                            SubmitOutcomeView::Started { session_id, .. } => session_id.clone(),
                            SubmitOutcomeView::Queued { session_id, .. } => session_id.clone(),
                        };
                        let failed_before_submit =
                            self.failed_image_run_sessions.remove(&outcome_session_id);
                        if let Some(entry) = pending.as_ref()
                            && !entry.attachments.is_empty()
                            && !failed_before_submit
                        {
                            self.sent_image_drafts.insert(
                                outcome_session_id.clone(),
                                SentImageDraft {
                                    content: entry.content.clone(),
                                    attachments: entry.attachments.clone(),
                                    next_number: entry.next_number,
                                },
                            );
                        }
                        if same_session {
                            // For a first-turn send, bind the new backend
                            // session before its snapshot is applied so the
                            // snapshot stays in the same-session path and
                            // never loads an empty draft over newer typing.
                            if let Some(entry) = pending.as_ref()
                                && entry.session_hint.is_none()
                                && self.loaded_session_id.is_none()
                            {
                                let (new_session_id, started) = match outcome {
                                    SubmitOutcomeView::Started { session_id, .. } => {
                                        (session_id, true)
                                    }
                                    SubmitOutcomeView::Queued { session_id, .. } => {
                                        (session_id, false)
                                    }
                                };
                                self.loaded_session_id = Some(new_session_id.clone());
                                self.session_id = new_session_id.clone();
                                // New typing that happened while the first
                                // turn was in flight belongs to this session.
                                self.bind_composer_draft_to_session(&new_session_id);
                                if started {
                                    self.reading.jump_to_bottom();
                                    self.scroll_handle.scroll_to_bottom();
                                }
                            } else if matches!(outcome, SubmitOutcomeView::Started { .. }) {
                                self.reading.jump_to_bottom();
                                self.scroll_handle.scroll_to_bottom();
                            }
                            self.command_dismissed = false;
                            self.command_selected = 0;
                            self.mark_first_char();
                            // The composer was cleared optimistically when
                            // the send was queued. Any text present now was
                            // typed after the send (even if it happens to
                            // equal the sent text) and must be kept.
                        }
                        if failed_before_submit
                            && let Some(entry) = pending.as_ref()
                            && !entry.attachments.is_empty()
                        {
                            self.restore_failed_image_draft(
                                &outcome_session_id,
                                SentImageDraft {
                                    content: entry.content.clone(),
                                    attachments: entry.attachments.clone(),
                                    next_number: entry.next_number,
                                },
                                window,
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        if let Some(session_id) = resolved_session_id.as_ref().or_else(|| {
                            pending
                                .as_ref()
                                .and_then(|entry| entry.session_hint.as_ref())
                        }) {
                            self.failed_image_run_sessions.remove(session_id);
                        }
                        if let Some(entry) = pending.as_ref().filter(|_| same_session) {
                            // A first-turn failure may still have created a
                            // backend session before failing. Adopt its id so
                            // restored/new text stays bound to that session and
                            // the matching snapshot cannot overwrite it.
                            if entry.session_hint.is_none()
                                && self.loaded_session_id.is_none()
                                && let Some(session_id) = resolved_session_id.as_ref()
                            {
                                self.loaded_session_id = Some(session_id.clone());
                                self.session_id = session_id.clone();
                            }
                            if self.editing_queue_id.is_none() {
                                let restored =
                                    merged_failed_submit_text(&entry.content, &self.input.content);
                                if !entry.attachments.is_empty()
                                    && self.composer_images.items.is_empty()
                                {
                                    self.apply_composer_draft(
                                        restored,
                                        &entry.attachments,
                                        entry.next_number,
                                        cx,
                                    );
                                } else {
                                    self.input.set_content(restored);
                                }
                                self.last_loaded_draft = self.input.content.clone();
                                self.command_dismissed = false;
                                self.command_selected = 0;
                                self.after_field_changed(FieldId::Composer, window, cx);
                            }
                        } else if let Some(entry) = pending.as_ref() {
                            // Switched away while the submit failed: retain
                            // the unsent message as the old session's draft
                            // (or the session the backend created for it).
                            if let Some(session_id) =
                                entry.session_hint.as_ref().or(resolved_session_id.as_ref())
                            {
                                if entry.attachments.is_empty() {
                                    let _ = self
                                        .runtime
                                        .queue_draft(session_id.clone(), entry.content.clone());
                                } else {
                                    let _ = self.runtime.queue_draft_with_attachments(
                                        session_id.clone(),
                                        entry.content.clone(),
                                        entry.attachments.clone(),
                                        entry.next_number,
                                    );
                                }
                            }
                        }
                        match error {
                            SubmitError::Empty => {}
                            SubmitError::ModelNotConfigured(message)
                            | SubmitError::VisionUnsupported(message) => {
                                self.set_notice(
                                    NoticeLevel::Warning,
                                    message,
                                    Some(NoticeAction::OpenModelSettings),
                                );
                            }
                            SubmitError::WorkspaceUnavailable(message) => {
                                self.set_notice(
                                    NoticeLevel::Error,
                                    message,
                                    Some(NoticeAction::ChooseWorkspace),
                                );
                            }
                            SubmitError::Internal(message) => {
                                self.set_notice(NoticeLevel::Error, message, None);
                            }
                        }
                    }
                }
            }
            UiEvent::Steer {
                request_id,
                session_id,
                content,
                result,
            } => {
                let pending = self.pending_steers.remove(&request_id);
                let same_session = pending.as_ref().is_some_and(|entry| {
                    entry.session_epoch == self.session_epoch && entry.session_id == session_id
                });
                if same_session {
                    match result {
                        Ok(()) => {
                            if self.input.content.trim() == content {
                                self.input.set_content("");
                                self.command_dismissed = false;
                                self.command_selected = 0;
                                self.after_field_changed(FieldId::Composer, window, cx);
                            }
                        }
                        Err(error) => {
                            self.set_notice(NoticeLevel::Warning, error, None);
                        }
                    }
                }
            }
            UiEvent::Operation { kind, result } => match kind {
                OperationKind::AccessMode(mode) => match result {
                    Ok(()) => {
                        self.access_mode_toggle.select(mode);
                        self.snapshot.access_mode = mode;
                        self.notice = None;
                    }
                    Err(error) => {
                        self.access_mode_toggle.close_menu();
                        self.access_mode_toggle
                            .sync_from_backend(self.snapshot.access_mode);
                        self.set_notice(NoticeLevel::Error, error, None);
                    }
                },
                OperationKind::NewSession | OperationKind::SwitchSession => match result {
                    Ok(()) => {
                        self.temporary_card = None;
                        self.active_field = FieldId::Composer;
                        window.focus(&self.focus_handle);
                    }
                    Err(error) => {
                        self.pending_switches.pop_front();
                        self.set_notice(NoticeLevel::Error, error, None);
                    }
                },
                OperationKind::ResumeQueue
                | OperationKind::RetryLast
                | OperationKind::ResolveApproval => match result {
                    Ok(()) => self.notice = None,
                    Err(error) => {
                        let action = if error.contains("工作区不可用") {
                            Some(NoticeAction::ChooseWorkspace)
                        } else {
                            None
                        };
                        self.set_notice(NoticeLevel::Error, error, action);
                    }
                },
                OperationKind::CancelActive => {
                    if let Err(error) = result {
                        self.set_notice(NoticeLevel::Warning, error, None);
                    }
                }
                OperationKind::EditQueued | OperationKind::DeleteQueued => {
                    if let Err(error) = result {
                        self.set_notice(NoticeLevel::Error, error, None);
                    }
                }
                OperationKind::SelectModel => {
                    if let Err(error) = result {
                        self.set_notice(NoticeLevel::Error, error, None);
                    }
                }
                OperationKind::ClearHistory => match result {
                    Ok(()) => {
                        self.messages.clear();
                        self.history_start = 0;
                        self.markdown_cache.clear();
                        self.message_actions.clear();
                        self.message_layout.borrow_mut().clear();
                        self.queue = QueueModel::new();
                        self.session_title = None;
                        self.is_new_session = true;
                        self.busy = false;
                        self.active_run_id = None;
                        self.active_assistant_id = None;
                        self.editing_queue_id = None;
                        self.composer_before_edit = None;
                        self.translation.reset();
                        self.confirm_clear_history = false;
                        self.set_notice(NoticeLevel::Info, "已清除本地历史", None);
                    }
                    Err(error) => {
                        self.confirm_clear_history = false;
                        self.set_notice(NoticeLevel::Error, error, None);
                    }
                },
            },
            UiEvent::ModelProviderSaved { result } => match result {
                Ok(saved_id) => {
                    self.settings_dirty = false;
                    self.editing_provider_is_new = false;
                    self.editing_provider_id = Some(saved_id);
                    self.set_field_text(FieldId::ModelApiKey, "");
                    self.set_field_text(FieldId::ModelName, "");
                    self.settings_error = None;
                    self.settings_info = Some("模型配置已保存".to_string());
                    self.sync_settings_fields_from_snapshot();
                }
                Err(error) => {
                    self.settings_error = Some(error);
                    self.settings_info = None;
                }
            },
            UiEvent::Settings { action, result } => match action {
                SettingsApply::SaveModel => match result {
                    Ok(()) => {
                        self.settings_dirty = false;
                        self.set_field_text(FieldId::ModelApiKey, "");
                        self.settings_error = None;
                        self.settings_info = Some("模型配置已保存".to_string());
                    }
                    Err(error) => {
                        self.settings_error = Some(error);
                        self.settings_info = None;
                    }
                },
                SettingsApply::DeleteModelProvider => match result {
                    Ok(()) => {
                        self.settings_dirty = false;
                        self.editing_provider_id = None;
                        self.editing_provider_is_new = false;
                        self.model_test_result = None;
                        self.remote_models_result = None;
                        self.settings_error = None;
                        self.settings_info = Some("服务商已删除".to_string());
                        self.sync_settings_fields_from_snapshot();
                    }
                    Err(error) => {
                        self.settings_error = Some(error);
                        self.settings_info = None;
                    }
                },
                SettingsApply::ClearModelKey => match result {
                    Ok(()) => {
                        self.set_field_text(FieldId::ModelApiKey, "");
                        self.model_test_result = None;
                        self.settings_error = None;
                        self.settings_info = Some("模型 API Key 已清除".to_string());
                    }
                    Err(error) => {
                        self.settings_error = Some(error);
                        self.settings_info = None;
                    }
                },
                SettingsApply::SaveMcp => match result {
                    Ok(()) => {
                        self.settings_dirty = false;
                        self.set_field_text(FieldId::McpToken, "");
                        self.mcp_test_result = None;
                        self.settings_error = None;
                        self.settings_info = Some("MCP 配置已保存".to_string());
                    }
                    Err(error) => {
                        self.settings_error = Some(error);
                        self.settings_info = None;
                    }
                },
                SettingsApply::ClearMcpToken => match result {
                    Ok(()) => {
                        self.set_field_text(FieldId::McpToken, "");
                        self.mcp_test_result = None;
                        self.settings_error = None;
                        self.settings_info = Some("MCP Bearer Token 已清除".to_string());
                    }
                    Err(error) => {
                        self.settings_error = Some(error);
                        self.settings_info = None;
                    }
                },
                SettingsApply::SaveHotkey => {
                    if let Err(error) = result {
                        self.settings_error = Some(format!("保存快捷键到统一配置失败：{error}"));
                        self.settings_info = None;
                    }
                }
            },
            UiEvent::Memory { action, result } => match (action, result) {
                (MemoryActionKind::AddFact, Ok(message)) => {
                    self.set_field_text(FieldId::MemoryFactInput, "");
                    self.settings_error = None;
                    self.settings_info = Some(message);
                    self.after_field_changed(FieldId::MemoryFactInput, window, cx);
                }
                (MemoryActionKind::AddFact, Err(error)) => {
                    self.settings_info = None;
                    self.settings_error = Some(error);
                    self.after_field_changed(FieldId::MemoryFactInput, window, cx);
                }
                (MemoryActionKind::OpenPath | MemoryActionKind::Refresh, Ok(_)) => {
                    self.settings_error = None;
                }
                (_, Ok(message)) => {
                    self.settings_error = None;
                    self.settings_info = Some(message);
                }
                (_, Err(error)) => {
                    self.settings_info = None;
                    self.settings_error = Some(error);
                }
            },
            UiEvent::TranslationStart {
                request_id: _,
                source,
                result,
            } => {
                if let Err(error) = result
                    && self.translation.source == source
                {
                    self.translation.error = Some(error);
                    self.translation.running = false;
                }
            }
            UiEvent::TranslationCommit {
                request_id: _,
                result,
            } => match result {
                Ok(()) => {
                    self.translation.committed = true;
                    self.translation.error = None;
                    self.set_notice(NoticeLevel::Info, "译文已加入当前对话", None);
                    self.close_temporary_card();
                }
                Err(error) => {
                    self.translation.error = Some(error);
                }
            },
            UiEvent::WorkspaceChanged { result } => {
                self.workspace_default_pending = false;
                self.workspace_pick_relocate = false;
                self.apply_workspace_change(result, window, cx);
            }
            UiEvent::WorkspacePick { request_id, result } => {
                if self.workspace_pick_pending == Some(request_id) {
                    self.workspace_pick_pending = None;
                    self.workspace_pick_relocate = false;
                    match result {
                        Ok(Some(change)) => {
                            self.apply_workspace_change(Ok(change), window, cx);
                        }
                        Ok(None) => {
                            self.pending_workspace_draft_bind = false;
                            self.workspace_menu_open = false;
                            self.active_field = FieldId::Composer;
                            window.focus(&self.focus_handle);
                        }
                        Err(error) => {
                            self.pending_workspace_draft_bind = false;
                            self.apply_workspace_change(Err(error), window, cx);
                        }
                    }
                }
            }
            UiEvent::SessionSearch {
                request_id,
                query,
                result,
            } => {
                let hits = match result {
                    Ok(hits) => hits,
                    Err(error) => {
                        tracing::warn!(%error, "session search failed");
                        Vec::new()
                    }
                };
                let results = hits.iter().map(summary_to_resume).collect();
                if self
                    .resume_search
                    .apply_result(request_id, &query, self.session_epoch, results)
                {
                    self.command_selected = 0;
                }
            }
        }
        cx.notify();
    }

    // ----- Field state helpers --------------------------------------------

    fn state(&self, field: FieldId) -> &InputState {
        match field {
            FieldId::Composer => &self.input,
            _ => self
                .fields
                .get(&field)
                .expect("form field state initialized"),
        }
    }

    fn state_mut(&mut self, field: FieldId) -> &mut InputState {
        match field {
            FieldId::Composer => &mut self.input,
            _ => self
                .fields
                .get_mut(&field)
                .expect("form field state initialized"),
        }
    }

    fn field_accepts_input(&self, field: FieldId) -> bool {
        if self.hotkey_capture {
            return false;
        }
        match field {
            FieldId::Composer => self.temporary_card.is_none(),
            FieldId::ModelProviderName
            | FieldId::ModelBaseUrl
            | FieldId::ModelName
            | FieldId::ModelApiKey
            | FieldId::ModelRemoteFilter
            | FieldId::McpServerName
            | FieldId::McpEndpoint
            | FieldId::McpToken
            | FieldId::McpAllowedTools
            | FieldId::MemoryFactInput => self.temporary_card == Some(TemporaryCard::Settings),
            FieldId::TranslateInput => self.temporary_card == Some(TemporaryCard::Translate),
        }
    }

    fn layout_for(&self, field: FieldId) -> Option<InputLayout> {
        match field {
            FieldId::Composer => self.input_layout.clone(),
            _ => self.field_layouts.get(&field).cloned(),
        }
    }

    pub(crate) fn record_field_bounds(&mut self, field: FieldId, bounds: Bounds<Pixels>) {
        if field == FieldId::Composer {
            self.input_bounds = Some(bounds);
        }
        self.field_bounds.insert(field, bounds);
    }

    fn composer_text_width(&self, window_width: Pixels) -> Pixels {
        f32::from(input_text_width(window_width)).max(60.0).into()
    }

    fn prepare_layouts(&mut self, window: &Window) {
        let viewport = window.viewport_size();
        self.input.clamp_state();
        let width = self.composer_text_width(viewport.width);
        let layout = build_input_layout(window, &self.input, INPUT_PLACEHOLDER, width);
        self.input.ensure_cursor_visible(&layout);
        self.input_layout = Some(layout);
        let form_width = form_field_text_width(f32::from(viewport.width));
        for field in FieldId::FORM_FIELDS {
            let masked = field.is_masked();
            let Some(state) = self.fields.get_mut(&field) else {
                continue;
            };
            state.clamp_state();
            let layout = build_field_layout(
                window,
                state,
                field.placeholder(),
                masked,
                field.max_lines(),
                form_width,
            );
            let cursor = display_byte_for_content(&state.content, state.cursor_offset(), masked);
            state.ensure_cursor_visible_at(&layout, cursor);
            self.field_layouts.insert(field, layout);
        }
    }

    fn composer_token_ranges(&self) -> HashMap<String, Range<usize>> {
        self.input
            .atomic_tokens
            .iter()
            .map(|token| (token.id.clone(), token.range.clone()))
            .collect()
    }

    fn composer_attachments(&self) -> Vec<ImageAttachment> {
        self.composer_images
            .attachments_with_ranges(&self.composer_token_ranges())
    }

    fn composer_attachments_for_content(&self, content: &str) -> Vec<ImageAttachment> {
        let ranges = shifted_token_ranges(content, &self.input.content, &self.input.atomic_tokens);
        self.composer_images.attachments_with_ranges(&ranges)
    }

    fn sync_composer_token_images(&mut self) {
        let ids: HashSet<String> = self
            .input
            .atomic_tokens
            .iter()
            .map(|token| token.id.clone())
            .collect();
        self.composer_images.retain_tokens(&ids);
    }

    /// Restore the composer content, atomic references and image thumbnails
    /// from a persisted or failed draft. Previews decode asynchronously.
    fn apply_composer_draft(
        &mut self,
        content: String,
        attachments: &[ImageAttachment],
        next_number: u32,
        cx: &mut Context<Self>,
    ) {
        restore_composer_draft_state(
            &mut self.input,
            &mut self.composer_images,
            content,
            attachments,
            next_number,
        );
        self.input_layout = None;
        self.history_preview = None;
        self.spawn_composer_previews(cx);
    }

    fn spawn_composer_previews(&mut self, cx: &mut Context<Self>) {
        let generation = self.composer_images.generation;
        let missing: Vec<(String, Vec<u8>)> = self
            .composer_images
            .items
            .iter()
            .filter(|item| item.preview.is_none())
            .map(|item| (item.id.clone(), item.bytes.clone()))
            .collect();
        if missing.is_empty() {
            return;
        }
        let executor = cx.background_executor().clone();
        for (id, bytes) in missing {
            let executor = executor.clone();
            cx.spawn(async move |weak, cx| {
                let decoded = executor
                    .spawn(async move { decode_attachment_preview(&bytes) })
                    .await;
                let _ = weak.update(cx, |view, cx| {
                    if view.composer_images.generation != generation {
                        return;
                    }
                    let Ok(decoded) = decoded else {
                        return;
                    };
                    let Some(preview) = composer_images::render_image_from_bgra(
                        decoded.preview_width,
                        decoded.preview_height,
                        decoded.preview_bgra,
                    ) else {
                        return;
                    };
                    let Some(item) = view
                        .composer_images
                        .items
                        .iter_mut()
                        .find(|item| item.id == id)
                    else {
                        return;
                    };
                    if item.preview.is_some() {
                        return;
                    }
                    item.preview = Some(preview.clone());
                    view.composer_images.previews.insert(id.clone(), preview);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn ensure_history_image_previews(&mut self, cx: &mut Context<Self>) {
        let mut missing: Vec<(String, Vec<u8>)> = Vec::new();
        for message in &self.messages {
            for attachment in &message.attachments {
                if attachment.id.is_empty() || attachment.bytes.is_empty() {
                    continue;
                }
                if self.history_image_previews.contains_key(&attachment.id)
                    || self.history_image_pending.contains(&attachment.id)
                    || self.history_image_failed.contains(&attachment.id)
                {
                    continue;
                }
                self.history_image_pending.insert(attachment.id.clone());
                missing.push((attachment.id.clone(), attachment.bytes.clone()));
            }
        }
        if missing.is_empty() {
            return;
        }
        let executor = cx.background_executor().clone();
        for (id, bytes) in missing {
            let executor = executor.clone();
            cx.spawn(async move |weak, cx| {
                let decoded = executor
                    .spawn(async move { decode_attachment_preview(&bytes) })
                    .await;
                let _ = weak.update(cx, |view, cx| {
                    view.history_image_pending.remove(&id);
                    match decoded {
                        Ok(decoded) => {
                            if let Some(preview) = composer_images::render_image_from_bgra(
                                decoded.preview_width,
                                decoded.preview_height,
                                decoded.preview_bgra,
                            ) {
                                view.history_image_previews.insert(id.clone(), preview);
                                cx.notify();
                            } else {
                                view.history_image_failed.insert(id.clone());
                            }
                        }
                        Err(_) => {
                            view.history_image_failed.insert(id.clone());
                        }
                    }
                });
            })
            .detach();
        }
    }

    fn restore_failed_image_draft(
        &mut self,
        session_id: &str,
        sent: SentImageDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let same_session = session_id == self.session_id;
        if same_session && self.editing_queue_id.is_none() && self.composer_images.items.is_empty()
        {
            let restored = merged_failed_submit_text(&sent.content, &self.input.content);
            self.apply_composer_draft(restored, &sent.attachments, sent.next_number, cx);
            self.last_loaded_draft = self.input.content.clone();
            self.command_dismissed = false;
            self.command_selected = 0;
            self.after_field_changed(FieldId::Composer, window, cx);
            self.set_notice(
                NoticeLevel::Warning,
                "本轮发送失败，已恢复含图片的草稿；若当前模型不支持图片输入，请更换支持视觉的模型后重试。",
                Some(NoticeAction::OpenModelSettings),
            );
        } else {
            if !self.demo_mode {
                let _ = self.runtime.queue_draft_with_attachments(
                    session_id.to_string(),
                    sent.content.clone(),
                    sent.attachments.clone(),
                    sent.next_number,
                );
            }
            if same_session {
                self.set_notice(
                    NoticeLevel::Warning,
                    "本轮发送失败；当前输入已保留，含图片的草稿已保存到会话草稿。",
                    None,
                );
            }
        }
        cx.notify();
    }

    fn save_composer_draft(&mut self) {
        if self.demo_mode || self.editing_queue_id.is_some() {
            return;
        }
        self.last_loaded_draft = self.input.content.clone();
        let session_id = self
            .snapshot
            .active_session_id
            .clone()
            .or_else(|| (!self.session_id.is_empty()).then(|| self.session_id.clone()));
        if let Some(session_id) = session_id {
            let attachments = self.composer_attachments();
            let next_number = self.composer_images.next_number;
            let _ = self.runtime.queue_draft_with_attachments(
                session_id,
                self.input.content.clone(),
                attachments,
                next_number,
            );
        }
    }

    /// Attach text and images typed while a first-turn submit was creating
    /// its session to the newly created session so they are not left without
    /// a draft target.
    fn bind_composer_draft_to_session(&mut self, session_id: &str) {
        if self.demo_mode
            || self.editing_queue_id.is_some()
            || (self.input.content.is_empty() && self.composer_images.items.is_empty())
        {
            return;
        }
        self.last_loaded_draft = self.input.content.clone();
        let attachments = self.composer_attachments();
        let next_number = self.composer_images.next_number;
        let _ = self.runtime.queue_draft_with_attachments(
            session_id.to_string(),
            self.input.content.clone(),
            attachments,
            next_number,
        );
    }

    fn resume_search_query(&self) -> Option<String> {
        if self.demo_mode {
            return None;
        }
        let cmd = parse_command_input(&self.input.content)?;
        if cmd.name.eq_ignore_ascii_case("resume") && !cmd.args.is_empty() {
            Some(cmd.args)
        } else {
            None
        }
    }

    fn sync_resume_search(&mut self) {
        let epoch = self.session_epoch;
        match self.resume_search_query() {
            Some(query) => {
                if let Some(request_id) = self.resume_search.begin(&query, epoch)
                    && !self.runtime.request_session_search(request_id, query)
                {
                    self.resume_search.mark_failed(request_id);
                }
            }
            None => {
                if self.resume_search.active() {
                    self.resume_search.invalidate();
                    self.runtime.cancel_session_search();
                }
            }
        }
    }

    fn after_field_changed(&mut self, field: FieldId, window: &Window, cx: &mut Context<Self>) {
        if field == FieldId::Composer {
            self.prune_pending_paste_anchors();
            let report = self.drain_ready_pending_pastes();
            if report.changed_content() {
                self.command_dismissed = false;
                self.mark_first_char();
            }
            self.report_paste_feedback(&report);
        }
        let masked = field.is_masked();
        let composer_width = self.composer_text_width(window.viewport_size().width);
        let form_width = form_field_text_width(f32::from(window.viewport_size().width));
        let layout = {
            let state = self.state_mut(field);
            state.clamp_state();
            let layout = if field == FieldId::Composer {
                build_input_layout(window, state, INPUT_PLACEHOLDER, composer_width)
            } else {
                build_field_layout(
                    window,
                    state,
                    field.placeholder(),
                    masked,
                    field.max_lines(),
                    form_width,
                )
            };
            let cursor = display_byte_for_content(&state.content, state.cursor_offset(), masked);
            state.ensure_cursor_visible_at(&layout, cursor);
            layout
        };
        if field == FieldId::Composer {
            self.input_layout = Some(layout);
            self.command_selected = 0;
            self.sync_composer_token_images();
            self.save_composer_draft();
            self.sync_resume_search();
        } else {
            self.field_layouts.insert(field, layout);
            if field != FieldId::TranslateInput
                && field != FieldId::MemoryFactInput
                && field != FieldId::ModelRemoteFilter
            {
                self.settings_dirty = true;
                self.settings_error = None;
                self.settings_info = None;
            }
        }
        cx.notify();
    }

    fn input_element_for(
        &self,
        field: FieldId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> InputElement {
        let viewport = window.viewport_size();
        let layout = self.layout_for(field).unwrap_or_else(|| {
            let state = self.state(field);
            if field == FieldId::Composer {
                build_input_layout(
                    window,
                    state,
                    INPUT_PLACEHOLDER,
                    self.composer_text_width(viewport.width),
                )
            } else {
                build_field_layout(
                    window,
                    state,
                    field.placeholder(),
                    field.is_masked(),
                    field.max_lines(),
                    form_field_text_width(f32::from(viewport.width)),
                )
            }
        });
        let state = self.state(field);
        let masked = layout.masked;
        let display = display_text(&state.content, masked);
        let start = display_byte_for_content(&state.content, state.selected_range.start, masked);
        let end = display_byte_for_content(&state.content, state.selected_range.end, masked);
        let cursor = display_byte_for_content(&state.content, state.cursor_offset(), masked);
        let editable = self.active_field == field && self.field_accepts_input(field);
        InputElement {
            view: cx.entity(),
            focus_handle: self.focus_handle.clone(),
            field,
            active: editable,
            layout,
            content: display.into(),
            selected_range: start..end,
            cursor,
            scroll_offset: state.scroll_offset,
            is_placeholder: state.content.is_empty(),
            focused: editable && self.focus_handle.is_focused(window),
        }
    }

    fn render_field(
        &mut self,
        field: FieldId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let element = self.input_element_for(field, window, cx);
        let focused = self.active_field == field && self.field_accepts_input(field);
        div()
            .id(field.element_id())
            .w_full()
            .flex()
            .flex_col()
            .rounded(px(8.0))
            .bg(surface_raised())
            .border_1()
            .border_color(if focused { accent_border() } else { divider() })
            .px(px(10.0))
            .py(px(6.0))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event, window, cx| {
                    this.on_field_mouse_down(field, event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(move |this, event, window, cx| {
                this.on_field_mouse_move(field, event, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, event, window, cx| {
                    this.on_field_mouse_up(field, event, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |this, event, window, cx| {
                    this.on_field_mouse_up(field, event, window, cx);
                }),
            )
            .on_scroll_wheel(cx.listener(move |this, event, _window, cx| {
                this.on_field_scroll(field, event, cx);
            }))
            .child(element)
            .into_any_element()
    }

    fn on_field_mouse_down(
        &mut self,
        field: FieldId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || !self.field_accepts_input(field) {
            return;
        }
        if field == FieldId::Composer {
            self.more_menu_open = false;
            self.close_composer_menus();
            self.toolbar_focus.clear();
        }
        self.active_field = field;
        window.focus(&self.focus_handle);
        let Some(layout) = self.layout_for(field) else {
            return;
        };
        let Some(bounds) = self.field_bounds.get(&field).copied() else {
            return;
        };
        let (display, scroll, content) = {
            let state = self.state(field);
            (
                display_text(&state.content, layout.masked),
                state.scroll_offset,
                state.content.clone(),
            )
        };
        let display_byte =
            byte_offset_for_mouse(&display, &layout, Some(bounds), scroll, event.position);
        let byte = content_byte_for_display(&content, display_byte, layout.masked);
        let shift = event.modifiers.shift;
        let state = self.state_mut(field);
        if shift {
            state.select_to(byte);
        } else {
            state.move_to(byte);
            state.is_selecting = true;
        }
        cx.notify();
    }

    fn on_field_mouse_move(
        &mut self,
        field: FieldId,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_field != field || !event.dragging() || !self.field_accepts_input(field) {
            return;
        }
        let selecting = self.state(field).is_selecting;
        if !selecting {
            return;
        }
        let Some(layout) = self.layout_for(field) else {
            return;
        };
        let Some(bounds) = self.field_bounds.get(&field).copied() else {
            return;
        };
        let (display, scroll, content) = {
            let state = self.state(field);
            (
                display_text(&state.content, layout.masked),
                state.scroll_offset,
                state.content.clone(),
            )
        };
        let display_byte =
            byte_offset_for_mouse(&display, &layout, Some(bounds), scroll, event.position);
        let byte = content_byte_for_display(&content, display_byte, layout.masked);
        self.state_mut(field).select_to(byte);
        cx.notify();
    }

    fn on_field_mouse_up(
        &mut self,
        field: FieldId,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_field == field && self.state(field).is_selecting {
            self.state_mut(field).is_selecting = false;
            cx.notify();
        }
    }

    fn on_field_scroll(
        &mut self,
        field: FieldId,
        event: &ScrollWheelEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(layout) = self.layout_for(field) else {
            return;
        };
        let delta_y = match event.delta {
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
            ScrollDelta::Lines(lines) => lines.y * 22.0,
        };
        self.state_mut(field).scroll_by(-delta_y, &layout);
        cx.notify();
    }

    fn handle_steer(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.content.trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.demo_mode {
            self.input.set_content("");
            self.command_dismissed = false;
            self.command_selected = 0;
            let notice_id = format!("notice-{}", self.next_message_id());
            self.messages.push(DisplayMessage::notice(
                notice_id,
                format!("调整当前任务：{text}"),
            ));
            cx.notify();
            return;
        }
        if self.busy && !self.session_id.is_empty() {
            if !self.pending_switches.is_empty() {
                cx.notify();
                return;
            }
            let request_id = self.next_request_id();
            let session_id = self.session_id.clone();
            self.pending_steers.insert(
                request_id,
                PendingSteer {
                    session_id: session_id.clone(),
                    session_epoch: self.session_epoch,
                },
            );
            if let Err(error) = self.runtime.steer(request_id, session_id, text) {
                self.pending_steers.remove(&request_id);
                self.set_notice(NoticeLevel::Error, error, None);
            }
            cx.notify();
        } else {
            self.set_notice(NoticeLevel::Info, "当前没有运行中的任务可以调整", None);
            cx.notify();
        }
    }

    fn demo_message_mut(&mut self, id: &str) -> Option<&mut DisplayMessage> {
        // Multiple local echoes can overlap while the user submits again.
        if self.messages.last().is_some_and(|m| m.id != id) {
            self.message_layout.borrow_mut().clear();
        }
        self.messages.iter_mut().find(|m| m.id == id)
    }

    fn stop_active_run(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.sim_generation += 1;
            self.simulate_task = None;
            self.busy = false;
            self.tool_status = Some("本地演示 · 已停止生成".into());
            if let Some(id) = self.active_assistant_id.take()
                && let Some(message) = self.demo_message_mut(&id)
            {
                message.streaming = false;
            }
            cx.notify();
            return;
        }
        let session_id = if !self.session_id.is_empty() {
            self.session_id.clone()
        } else {
            self.snapshot.active_session_id.clone().unwrap_or_default()
        };
        if session_id.is_empty() {
            return;
        }
        if let Err(error) = self.runtime.cancel_active(session_id) {
            self.set_notice(NoticeLevel::Error, error, None);
        }
        cx.notify();
    }

    // ----- Demo states (development-only `--demo`) ------------------------

    fn apply_demo_state(&mut self, state: DemoState, cx: &mut Context<Self>) {
        self.sim_generation += 1;
        self.simulate_task = None;
        self.demo_state = state;
        self.resume_sessions = self.fictional_sessions.clone();
        self.messages.clear();
        self.history_start = 0;
        self.markdown_cache.clear();
        self.message_actions.clear();
        self.message_layout.borrow_mut().clear();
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
        self.close_composer_menus();
        self.toolbar_focus.clear();
        self.workspace_pick_pending = None;
        self.workspace_pick_relocate = false;
        self.workspace_default_pending = false;
        self.pending_workspace_draft_bind = false;
        self.temporary_card = None;
        self.hotkey_capture = false;
        self.hotkey_capture_error = None;
        self.input.set_content("");
        self.composer_images.reset();
        self.history_preview = None;
        self.sent_image_drafts.clear();
        let demo_home = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("C:/Users/demo"));
        self.snapshot.workspace = crate::backend::WorkspaceView {
            root: demo_home.join(".metis").join("workspace"),
            is_default: true,
            available: true,
        };
        self.snapshot.model = crate::backend::ModelView {
            configured: true,
            active_provider_id: Some("local".into()),
            active_provider_name: "本地代理".into(),
            base_url: "http://127.0.0.1:3425/v1".into(),
            model_name: "opencode-go/deepseek-v4.1-flash".into(),
            credential_ref: Some("metis/model/api_key".into()),
            has_api_key: true,
            providers: vec![
                crate::backend::ModelProviderView {
                    id: "local".into(),
                    name: "本地代理".into(),
                    endpoint: "http://127.0.0.1:3425/v1".into(),
                    credential_ref: Some("metis/model/api_key".into()),
                    has_api_key: true,
                    models: vec![
                        "opencode-go/deepseek-v4.1-flash".into(),
                        "opencode-go/claude-sonnet-4".into(),
                    ],
                },
                crate::backend::ModelProviderView {
                    id: "openai".into(),
                    name: "OpenAI".into(),
                    endpoint: "https://api.openai.com/v1".into(),
                    credential_ref: Some("metis/model/openai/api_key".into()),
                    has_api_key: true,
                    models: vec!["gpt-4.1".into(), "gpt-4.1-mini".into()],
                },
            ],
            selectable: vec![
                crate::state::ModelMenuItem {
                    provider_id: "local".into(),
                    provider_name: "本地代理".into(),
                    endpoint: "http://127.0.0.1:3425/v1".into(),
                    model_name: "opencode-go/deepseek-v4.1-flash".into(),
                    has_api_key: true,
                    active: true,
                },
                crate::state::ModelMenuItem {
                    provider_id: "local".into(),
                    provider_name: "本地代理".into(),
                    endpoint: "http://127.0.0.1:3425/v1".into(),
                    model_name: "opencode-go/claude-sonnet-4".into(),
                    has_api_key: true,
                    active: false,
                },
                crate::state::ModelMenuItem {
                    provider_id: "openai".into(),
                    provider_name: "OpenAI".into(),
                    endpoint: "https://api.openai.com/v1".into(),
                    model_name: "gpt-4.1".into(),
                    has_api_key: true,
                    active: false,
                },
                crate::state::ModelMenuItem {
                    provider_id: "openai".into(),
                    provider_name: "OpenAI".into(),
                    endpoint: "https://api.openai.com/v1".into(),
                    model_name: "gpt-4.1-mini".into(),
                    has_api_key: true,
                    active: false,
                },
            ],
        };
        self.sync_settings_fields_from_snapshot();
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
            DemoState::Images => {
                self.session_id = "session-images".into();
                self.session_title = Some("图片附件演示".into());
                self.is_new_session = false;
                let (bytes1, _) = demo_attachment_image(240, 140, [206, 122, 92]);
                let (bytes2, _) = demo_attachment_image(240, 140, [112, 150, 208]);
                let first_label = "#图片1";
                let second_label = "#图片2";
                let first_range = 0..first_label.len();
                let second_start = first_range.end + 1;
                let second_range = second_start..second_start + second_label.len();
                let mut user_message = DisplayMessage::user("user-demo-images-1", "#图片1 #图片2");
                user_message.attachments = vec![
                    ImageAttachment {
                        id: "demo-msg-img-1".into(),
                        number: 1,
                        mime_type: "image/png".into(),
                        width: 240,
                        height: 140,
                        bytes: bytes1,
                        reference: Some(ImageReference {
                            start: first_range.start,
                            end: first_range.end,
                        }),
                    },
                    ImageAttachment {
                        id: "demo-msg-img-2".into(),
                        number: 2,
                        mime_type: "image/png".into(),
                        width: 240,
                        height: 140,
                        bytes: bytes2,
                        reference: Some(ImageReference {
                            start: second_range.start,
                            end: second_range.end,
                        }),
                    },
                ];
                self.messages.push(user_message);
                self.messages.push(DisplayMessage::assistant(
                    "assistant-demo-images-1",
                    "已收到 2 张图片（#图片1、#图片2）。演示图片由本地生成，不会发送给任何模型。",
                ));
                // Composer draft: insert three images at the cursor, then
                // delete the middle reference so the third keeps #图片3 and
                // the removed #图片2 is never reused within the draft.
                self.input.set_content("请对比 ");
                let palette = [[206, 122, 92], [112, 150, 208], [116, 184, 138]];
                let mut ids = Vec::new();
                for (index, color) in palette.into_iter().enumerate() {
                    let (_, decoded) = demo_attachment_image(240, 140, color);
                    let id = format!("demo-draft-img-{}", index + 1);
                    if let Some(number) = self.composer_images.insert_decoded(id.clone(), decoded) {
                        if index > 0 {
                            self.input.replace_selection(" ");
                        }
                        self.input
                            .insert_token(id.clone(), format!("#图片{number}"));
                        ids.push(id);
                    }
                }
                self.input.replace_selection(" 的差异");
                if let Some(second) = ids.get(1) {
                    self.input.remove_token(second);
                }
                if let Some(double_space) = self.input.content.find("  ") {
                    self.input
                        .replace_range(double_space..double_space + 2, " ");
                }
                self.sync_composer_token_images();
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
                        if let Some(message) = view.demo_message_mut(&target_id) {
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
                    if let Some(message) = view.demo_message_mut(&target_id) {
                        message.streaming = false;
                        message.sources = vec![SourceLink {
                            title: "Phase 1A 本地回显说明（示例链接）".into(),
                            url: "https://example.com/metis/phase-1a".into(),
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

    fn save_current_scroll_anchor(&mut self) {
        if self.demo_mode {
            return;
        }
        let session_id = self.session_id.clone();
        if session_id.is_empty() {
            return;
        }
        let y = f32::from(self.scroll_handle.offset().y);
        let anchor = if self.reading.should_auto_scroll()
            && (f32::from(self.scroll_handle.max_offset().height) + y).abs() <= 1.0
        {
            None
        } else if self.history_start == 0 && self.messages.len() <= conversation::PAGE {
            Some(format!("{y:.2}"))
        } else {
            let Some(anchor) = self
                .message_layout
                .borrow()
                .anchor(&self.messages[self.history_start..], y)
            else {
                return;
            };
            Some(anchor)
        };
        let _ = self.runtime.queue_scroll_anchor(session_id, anchor);
    }

    fn new_session(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.close_composer_menus();
        self.toolbar_focus.clear();
        self.pending_workspace_draft_bind = false;
        if self.demo_mode {
            self.sim_generation += 1;
            self.simulate_task = None;
            self.session_counter += 1;
            self.session_id = format!("session-local-{}", self.session_counter);
            self.session_title = None;
            self.is_new_session = true;
            self.messages.clear();
            self.history_start = 0;
            self.markdown_cache.clear();
            self.message_actions.clear();
            self.message_layout.borrow_mut().clear();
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
            return;
        }
        self.save_current_scroll_anchor();
        self.save_composer_draft();
        let origin = self.snapshot.active_session_id.clone();
        if let Err(error) = self.runtime.new_session() {
            self.set_notice(NoticeLevel::Error, error, None);
        } else {
            self.pending_switches.push_back(PendingSwitch {
                origin,
                target: None,
            });
        }
        cx.notify();
    }

    fn resume_session(
        &mut self,
        session: &ResumeSession,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_composer_menus();
        self.toolbar_focus.clear();
        self.pending_workspace_draft_bind = false;
        if self.demo_mode {
            self.sim_generation += 1;
            self.simulate_task = None;
            self.session_id = session.id.clone();
            self.session_title = Some(session.title.clone());
            self.is_new_session = false;
            self.messages = messages_for_session(&session.id);
            self.markdown_cache.clear();
            self.message_actions.clear();
            self.message_layout.borrow_mut().clear();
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
            return;
        }
        self.save_current_scroll_anchor();
        self.save_composer_draft();
        let origin = self.snapshot.active_session_id.clone();
        if let Err(error) = self.runtime.switch_session(session.id.clone()) {
            self.set_notice(NoticeLevel::Error, error, None);
        } else {
            self.pending_switches.push_back(PendingSwitch {
                origin,
                target: Some(session.id.clone()),
            });
        }
        cx.notify();
    }

    // ----- Commands and send ----------------------------------------------

    fn command_sessions(&self) -> &[ResumeSession] {
        let Some(cmd) = parse_command_input(&self.input.content) else {
            return &self.resume_sessions;
        };
        if cmd.name.eq_ignore_ascii_case("resume") && !cmd.args.is_empty() && !self.demo_mode {
            if self.resume_search.matches(&cmd.args, self.session_epoch) {
                return &self.resume_search.results;
            }
            return &[];
        }
        &self.resume_sessions
    }

    fn slash_entries(&self) -> Vec<SlashMenuEntry> {
        slash_menu_entries_with_models(
            &self.input.content,
            self.command_sessions(),
            &self.snapshot.memory_skills.skills,
            &self.snapshot.model.selectable,
        )
    }

    fn command_menu_visible(&self) -> bool {
        self.temporary_card.is_none()
            && self.editing_queue_id.is_none()
            && !self.hotkey_capture
            && command_menu_open(&self.input.content, self.command_dismissed)
            && !self.slash_entries().is_empty()
    }

    fn execute_command_entry(
        &mut self,
        entry: SlashMenuEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match entry {
            SlashMenuEntry::Command(spec) => match spec.name {
                "/new" => {
                    self.new_session(window, cx);
                }
                "/resume" => {
                    self.input.set_content("/resume ");
                    self.command_dismissed = false;
                    self.command_selected = 0;
                    self.after_field_changed(FieldId::Composer, window, cx);
                    window.focus(&self.focus_handle);
                }
                "/model" => {
                    self.input.set_content("/model ");
                    self.command_dismissed = false;
                    self.command_selected = 0;
                    self.after_field_changed(FieldId::Composer, window, cx);
                    window.focus(&self.focus_handle);
                }
                "/skills" => {
                    self.input.set_content("/skills ");
                    self.command_dismissed = false;
                    self.command_selected = 0;
                    self.after_field_changed(FieldId::Composer, window, cx);
                    window.focus(&self.focus_handle);
                }
                "/memory" => {
                    self.open_memory_skills_tab(window, cx);
                }
                _ => {}
            },
            SlashMenuEntry::Session(session) => {
                self.resume_session(&session, window, cx);
                window.focus(&self.focus_handle);
            }
            SlashMenuEntry::Model(item) => {
                self.input.set_content("");
                self.command_dismissed = false;
                self.command_selected = 0;
                self.after_field_changed(FieldId::Composer, window, cx);
                self.select_model(item.provider_id, item.model_name, window, cx);
            }
            SlashMenuEntry::OpenModelSettings => {
                self.input.set_content("");
                self.command_dismissed = false;
                self.command_selected = 0;
                self.after_field_changed(FieldId::Composer, window, cx);
                self.open_settings_tab(SettingsTab::Model);
                window.focus(&self.focus_handle);
            }
            SlashMenuEntry::Skill(skill) => {
                self.input.set_content(format!("/{} ", skill.name));
                self.command_dismissed = false;
                self.command_selected = 0;
                self.after_field_changed(FieldId::Composer, window, cx);
                window.focus(&self.focus_handle);
            }
            SlashMenuEntry::OpenSkillsSettings => {
                self.open_memory_skills_tab(window, cx);
            }
        }
        cx.notify();
    }

    fn start_demo_echo(
        &mut self,
        content: String,
        attachments: Vec<ImageAttachment>,
        cx: &mut Context<Self>,
    ) {
        self.is_new_session = false;
        let user_id = format!("user-{}", self.next_message_id());
        let mut user_message = DisplayMessage::user(user_id, content.clone());
        user_message.attachments = attachments;
        self.messages.push(user_message);
        let assistant_id = format!("assistant-{}", self.next_message_id());
        self.messages.push(DisplayMessage {
            id: assistant_id.clone(),
            role: MessageRole::Assistant,
            content: String::new(),
            sources: Vec::new(),
            attachments: Vec::new(),
            streaming: true,
            created_at: Utc::now(),
        });
        let generation = self.sim_generation;
        cx.spawn(async move |weak, cx| {
            let chunks = vec![
                "（--demo 开发模式）收到：".to_string(),
                content.chars().take(80).collect::<String>(),
                "\n\n这不是真实模型回复；默认启动不启用本地回显。".to_string(),
            ];
            for chunk in chunks {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let updated = weak.update(cx, |view, cx| {
                    if view.sim_generation != generation {
                        return false;
                    }
                    if let Some(message) = view.demo_message_mut(&assistant_id) {
                        message.content.push_str(&chunk);
                    }
                    cx.notify();
                    true
                });
                if !updated.unwrap_or(false) {
                    return;
                }
            }
            let _ = weak.update(cx, |view, cx| {
                if let Some(message) = view.demo_message_mut(&assistant_id) {
                    message.streaming = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn activate_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_queue_id.is_some() {
            self.commit_queue_edit(cx);
            return;
        }
        if !self.pending_switches.is_empty() {
            // A queued session switch/new-session will change the active
            // session before any submit enqueued after it, so sending now
            // could deliver the visible draft to the wrong session.
            cx.notify();
            return;
        }
        if self.command_menu_visible() {
            let entries = self.slash_entries();
            if let Some(entry) = entries.get(self.command_selected).cloned() {
                self.execute_command_entry(entry, window, cx);
                return;
            }
        }
        if self.resume_search_query().is_some() {
            // `/resume <keyword>` is a local command: while its background
            // search is pending (or when it has no selectable hit) Enter must
            // never fall through and send the command text to the model.
            self.sync_resume_search();
            cx.notify();
            return;
        }
        if self
            .pending_submits
            .values()
            .any(|pending| pending.session_hint.is_none())
        {
            // The first-turn submit has not told us its session id yet.
            // Wait for it so a follow-up send cannot target the wrong
            // session or let a queue commit clear newly typed text.
            cx.notify();
            return;
        }
        if self.composer_images.pending_loads() > 0 {
            self.set_notice(NoticeLevel::Info, "粘贴内容正在处理中，请稍候…", None);
            cx.notify();
            return;
        }
        let text = self.input.content.trim().to_string();
        let attachments = self.composer_attachments_for_content(&text);
        let has_images = !attachments.is_empty();
        if text.is_empty() && !has_images {
            return;
        }
        if !has_images
            && (text.eq_ignore_ascii_case("/memory") || text.eq_ignore_ascii_case("/skills"))
        {
            self.open_memory_skills_tab(window, cx);
            return;
        }
        if !has_images && is_model_command_input(&text) {
            let query = text.get(6..).unwrap_or("").trim().to_string();
            self.input.set_content("");
            self.command_dismissed = false;
            self.command_selected = 0;
            self.after_field_changed(FieldId::Composer, window, cx);
            if query.is_empty() {
                self.open_settings_tab(SettingsTab::Model);
                window.focus(&self.focus_handle);
                cx.notify();
            } else if let Some(first) =
                filter_model_menu_items(&self.snapshot.model.selectable, &query)
                    .into_iter()
                    .next()
            {
                self.select_model(first.provider_id, first.model_name, window, cx);
            } else {
                self.set_notice(
                    NoticeLevel::Warning,
                    format!("未找到匹配「{query}」的已配置模型"),
                    Some(NoticeAction::OpenModelSettings),
                );
                cx.notify();
            }
            return;
        }
        if self.demo_mode {
            let mut demo_content = text;
            let mut demo_attachments = attachments;
            if demo_content.is_empty() && !demo_attachments.is_empty() {
                demo_content = synthesize_image_only_content(&mut demo_attachments);
            }
            self.input.set_content("");
            self.composer_images.reset();
            self.input_layout = None;
            self.command_dismissed = false;
            self.command_selected = 0;
            self.mark_first_char();
            self.start_demo_echo(demo_content, demo_attachments, cx);
            cx.notify();
            return;
        }
        if !self.runtime.is_running() {
            let message = self
                .runtime
                .startup_error()
                .map(str::to_string)
                .unwrap_or_else(|| "后台运行时未启动".to_string());
            self.set_notice(NoticeLevel::Error, message, None);
            cx.notify();
            return;
        }
        let request_id = self.next_request_id();
        let session_hint = self
            .snapshot
            .active_session_id
            .clone()
            .or_else(|| (!self.session_id.is_empty()).then(|| self.session_id.clone()));
        let submitted = text.clone();
        if !self.runtime.submit_message_with_attachments(
            request_id,
            session_hint.clone(),
            submitted.clone(),
            attachments.clone(),
        ) {
            self.set_notice(NoticeLevel::Error, "后台运行时未启动", None);
            cx.notify();
            return;
        }
        let next_number = self.composer_images.next_number;
        self.pending_submits.insert(
            request_id,
            PendingSubmit {
                session_hint,
                session_epoch: self.session_epoch,
                content: submitted,
                attachments,
                next_number,
            },
        );
        // Clear the composer optimistically; a failed submit restores the
        // text and images if the user has not attached something newer.
        self.input.set_content("");
        self.composer_images.reset();
        self.input_layout = None;
        self.command_dismissed = false;
        self.command_selected = 0;
        self.selection = None;
        self.last_loaded_draft.clear();
        self.mark_first_char();
        self.sync_resume_search();
        cx.notify();
    }

    fn commit_queue_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.editing_queue_id.take() {
            let text = self.input.content.trim().to_string();
            if !text.is_empty() {
                if !self.demo_mode && !self.session_id.is_empty() && self.runtime.is_running() {
                    let _ =
                        self.runtime
                            .edit_queued(self.session_id.clone(), id.clone(), text.clone());
                }
                self.queue.update_edit(&id, &text);
            }
            self.queue.commit_edit(&id);
        }
        match self.composer_before_edit.take() {
            Some(snapshot) => {
                self.apply_composer_draft(
                    snapshot.content,
                    &snapshot.attachments,
                    snapshot.next_number,
                    cx,
                );
            }
            None => {
                self.input.set_content("");
                self.composer_images.reset();
                self.input_layout = None;
            }
        }
        self.last_loaded_draft = self.input.content.clone();
        self.save_composer_draft();
        self.sync_resume_search();
        cx.notify();
    }

    fn cancel_queue_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.editing_queue_id.take() {
            self.queue.cancel_edit(&id);
        }
        match self.composer_before_edit.take() {
            Some(snapshot) => {
                self.apply_composer_draft(
                    snapshot.content,
                    &snapshot.attachments,
                    snapshot.next_number,
                    cx,
                );
            }
            None => {
                self.input.set_content("");
                self.composer_images.reset();
                self.input_layout = None;
            }
        }
        self.last_loaded_draft = self.input.content.clone();
        self.sync_resume_search();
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
        self.composer_before_edit = Some(ComposerDraftSnapshot {
            content: self.input.content.clone(),
            attachments: self.composer_attachments(),
            next_number: self.composer_images.next_number,
        });
        self.editing_queue_id = Some(id.to_string());
        self.input.set_content(draft);
        self.composer_images.reset();
        self.input_layout = None;
        self.active_field = FieldId::Composer;
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn delete_queue_item(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.editing_queue_id.as_deref() == Some(id) {
            self.cancel_queue_edit(cx);
        }
        if !self.demo_mode && !self.session_id.is_empty() && self.runtime.is_running() {
            let _ = self
                .runtime
                .delete_queued(self.session_id.clone(), id.to_string());
        }
        self.queue.remove(id);
        cx.notify();
    }

    // ----- Input callbacks -------------------------------------------------

    fn mark_first_char(&mut self) {
        self.bench.mark_first_char();
        if let Some(mut trace) = self.wake_trace.take() {
            trace.mark_first_char();
            self.bench.record_wake(&trace);
        }
    }

    fn paste_into_field(
        &mut self,
        field: FieldId,
        text: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.field_accepts_input(field) {
            return;
        }
        let normalized = if field.is_single_line() {
            text.replace("\r\n", " ").replace(['\r', '\n'], " ")
        } else {
            text.replace("\r\n", "\n").replace('\r', "\n")
        };
        if normalized.is_empty() {
            return;
        }
        {
            let state = self.state_mut(field);
            if state.is_composing() {
                state.marked_range = None;
            }
            state.replace_selection(&normalized);
        }
        if field == FieldId::Composer {
            self.command_dismissed = false;
            self.mark_first_char();
        }
        self.after_field_changed(field, window, cx);
    }

    fn delete_field_selection(&mut self, field: FieldId) -> Option<String> {
        let text = self.state(field).selected_text().map(|s| s.to_string())?;
        self.state_mut(field).replace_selection("");
        Some(text)
    }

    fn on_conversation_scroll(
        &mut self,
        _event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let epoch = self.session_epoch;
        window.on_next_frame(move |_window, cx| {
            let _ = weak.update(cx, |view, cx| {
                if view.session_epoch != epoch {
                    return;
                }
                let offset = view.scroll_handle.offset();
                let max = view.scroll_handle.max_offset();
                let distance = f32::from(max.height + offset.y).max(0.0);
                let before = view.reading;
                view.reading.on_user_scroll(distance);
                view.save_current_scroll_anchor();
                if view.reading != before
                    || (view.history_start > 0
                        && -offset.y <= view.scroll_handle.bounds().size.height)
                {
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

    // ----- Message actions -------------------------------------------------

    /// Regenerate an assistant reply through the ordered background lane.
    fn trigger_regenerate_message(&mut self, message_id: String, cx: &mut Context<Self>) {
        let session_id = self.session_id.clone();
        if self.runtime.regenerate(session_id, message_id) {
            self.notice = None;
            self.selection = None;
            self.reading = ReadingState::default();
        }
        cx.notify();
    }

    /// Copy a message's raw content to the clipboard and show the 1.5s
    /// `已复制` check-mark feedback.
    fn copy_message_content(
        &mut self,
        message_id: &str,
        content: &str,
        target: CopyTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if content.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(content.to_string()));
        self.message_actions
            .mark_copied(message_id, target, Instant::now());
        cx.notify();
        cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor().timer(COPY_FEEDBACK_DURATION).await;
            let _ = weak.update_in(cx, |view, _window, cx| {
                if view.message_actions.expire(Instant::now()) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Align a message's top edge with the top of the conversation viewport,
    /// updating the reading state so auto-scroll does not pull the view back
    /// down.
    fn scroll_message_to_top(&mut self, message_id: &str, cx: &mut Context<Self>) {
        let Some(index) = self
            .messages
            .iter()
            .position(|message| message.id == message_id)
        else {
            return;
        };
        let container = self.scroll_handle.bounds();
        let viewport_height = f32::from(container.size.height).max(0.0);
        let max_scroll = f32::from(self.scroll_handle.max_offset().height).max(0.0);
        let content_height = viewport_height + max_scroll;
        let Some(message_top) = index
            .checked_sub(self.history_start)
            .and_then(|i| self.message_layout.borrow().top(i))
        else {
            return;
        };
        let offset = scroll_offset_for_message_top(message_top, content_height, viewport_height);
        self.scroll_handle.set_offset(point(px(0.0), px(offset)));
        self.reading.on_user_scroll((max_scroll + offset).max(0.0));
        self.save_current_scroll_anchor();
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
        if self.more_menu_open
            || self.plus_menu_open
            || self.model_menu_open
            || self.access_mode_toggle.menu_open()
            || self.workspace_menu_open
            || self.temporary_card.is_some()
        {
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

    fn selected_message_text(&mut self) -> Option<String> {
        let selection = self.selection.as_ref()?;
        let range = selection.range();
        if range.start >= range.end {
            return None;
        }
        let message = self
            .messages
            .iter()
            .find(|m| m.id == selection.message_id)?;
        let blocks =
            plain_blocks_from_ast(&self.markdown_cache.blocks(&message.id, &message.content));
        let block = blocks.get(selection.block_index)?;
        let start = crate::ui::text_layout::clamp_to_char_boundary(block, range.start);
        let end = crate::ui::text_layout::clamp_to_char_boundary(block, range.end).max(start);
        block.get(start..end).map(|text| text.to_string())
    }

    fn copy_current_selection(&mut self, cx: &mut Context<Self>) {
        let field = self.active_field;
        if self.field_accepts_input(field)
            && let Some(text) = self.state(field).selected_text().map(|s| s.to_string())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            return;
        }
        if self.temporary_card.is_none()
            && let Some(text) = self.selected_message_text()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn cut_input_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = self.active_field;
        if !self.field_accepts_input(field) {
            return;
        }
        if let Some(text) = self.delete_field_selection(field) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            if field == FieldId::Composer {
                self.command_dismissed = false;
            }
            self.after_field_changed(field, window, cx);
        }
    }

    fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = self.active_field;
        if !self.field_accepts_input(field) {
            return;
        }
        #[cfg(target_os = "windows")]
        if field == FieldId::Composer
            && !self.demo_mode
            && self.temporary_card.is_none()
            && self.editing_queue_id.is_none()
        {
            // Capture the clipboard sequence number on the UI thread and take
            // a stable anchor at the current caret; the clipboard copy and
            // image decoding run on the background executor.
            self.begin_clipboard_paste(window, cx);
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.paste_into_field(field, &text, window, cx);
    }

    #[cfg(target_os = "windows")]
    fn begin_clipboard_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sequence = clipboard_sequence_number();
        let slots = self.composer_images.slots_available();
        let paste_id = format!("paste-{}", uuid::Uuid::new_v4());
        let anchor_offset = self.input.selected_range.start;
        self.input.add_anchor(paste_id.clone(), anchor_offset);
        self.composer_images.queue_pending_paste(paste_id.clone());
        let epoch = self.session_epoch;
        let generation = self.composer_images.generation;
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            let prepared = executor
                .spawn(async move {
                    let payload = read_clipboard_payload_if_sequence(Some(sequence));
                    prepare_clipboard_payload(payload, slots)
                })
                .await;
            let _ = weak.update_in(cx, |view, window, cx| {
                view.complete_clipboard_paste(paste_id, prepared, epoch, generation, window, cx);
            });
        })
        .detach();
    }

    #[cfg(target_os = "windows")]
    fn complete_clipboard_paste(
        &mut self,
        paste_id: String,
        prepared: PreparedClipboard,
        epoch: u64,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session_epoch != epoch
            || self.composer_images.generation != generation
            || self.editing_queue_id.is_some()
            || self.demo_mode
            || self.temporary_card.is_some()
        {
            self.composer_images.drop_pending_paste(&paste_id);
            self.input.remove_anchor(&paste_id);
            cx.notify();
            return;
        }
        if !self
            .composer_images
            .complete_pending_paste(&paste_id, prepared)
        {
            self.input.remove_anchor(&paste_id);
            cx.notify();
            return;
        }
        self.after_field_changed(FieldId::Composer, window, cx);
    }

    fn prune_pending_paste_anchors(&mut self) {
        let live_anchors: HashSet<String> = self
            .input
            .anchors
            .iter()
            .map(|anchor| anchor.id.clone())
            .collect();
        self.composer_images.retain_pending_anchors(&live_anchors);
    }

    fn drain_ready_pending_pastes(&mut self) -> PasteApplyReport {
        let mut report = PasteApplyReport::default();
        while let Some((paste_id, prepared)) = self.composer_images.take_next_ready_paste() {
            let Some(mut anchor_offset) = self.input.anchor_offset(&paste_id) else {
                continue;
            };
            let PreparedClipboard {
                images,
                text,
                skipped,
                errors,
                clipboard_changed,
            } = prepared;
            report.skipped += skipped;
            report.errors.extend(errors);
            report.clipboard_changed |= clipboard_changed;
            if self.input.is_composing() {
                self.input.marked_range = None;
            }
            let mut inserted_here = 0usize;
            for decoded in images {
                let image_id = format!("img-{}", uuid::Uuid::new_v4());
                let Some(number) = self
                    .composer_images
                    .insert_decoded(image_id.clone(), decoded)
                else {
                    report.skipped += 1;
                    continue;
                };
                if inserted_here > 0 {
                    self.input.insert_text_at(anchor_offset, " ");
                    anchor_offset = self.input.anchor_offset(&paste_id).unwrap_or(anchor_offset);
                }
                self.input
                    .insert_token_at(anchor_offset, image_id, format!("#图片{number}"));
                anchor_offset = self.input.anchor_offset(&paste_id).unwrap_or(anchor_offset);
                inserted_here += 1;
                report.inserted_images += 1;
            }
            self.input.remove_anchor(&paste_id);
            if inserted_here == 0
                && let Some(text) = text.as_deref()
            {
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                if !normalized.is_empty() {
                    self.input.insert_text_at(anchor_offset, &normalized);
                    report.inserted_text = true;
                }
            }
        }
        report
    }

    fn report_paste_feedback(&mut self, report: &PasteApplyReport) {
        if report.is_empty() {
            return;
        }
        if !report.errors.is_empty() {
            let message = if report.inserted_images > 0 {
                format!(
                    "已添加 {} 张图片，另有图片无法读取：{}",
                    report.inserted_images, report.errors[0]
                )
            } else if report.inserted_text {
                format!("已粘贴文本，另有内容无法读取：{}", report.errors[0])
            } else {
                format!("无法读取图片：{}", report.errors[0])
            };
            self.set_notice(
                if report.changed_content() {
                    NoticeLevel::Warning
                } else {
                    NoticeLevel::Error
                },
                message,
                None,
            );
        } else if report.skipped > 0 {
            self.set_notice(
                NoticeLevel::Warning,
                format!(
                    "单条消息最多附带 {MAX_IMAGE_ATTACHMENTS} 张图片，已忽略 {} 张。",
                    report.skipped
                ),
                None,
            );
        } else if report.clipboard_changed && !report.changed_content() {
            self.set_notice(
                NoticeLevel::Warning,
                "剪贴板内容已变化，未粘贴旧内容。",
                None,
            );
        }
    }

    fn handle_navigation_key(
        &mut self,
        field: FieldId,
        key: &str,
        shift: bool,
        ctrl: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = {
            let state = self.state(field);
            let content = state.content.clone();
            let cursor = state.cursor_offset();
            match key {
                "left" => {
                    if !shift && !state.selected_range.is_empty() {
                        state.selected_range.start
                    } else if ctrl {
                        let before = &content[..cursor];
                        before
                            .trim_end()
                            .rfind(char::is_whitespace)
                            .map(|index| index + 1)
                            .unwrap_or(0)
                    } else {
                        state.previous_boundary(cursor)
                    }
                }
                "right" => {
                    if !shift && !state.selected_range.is_empty() {
                        state.selected_range.end
                    } else if ctrl {
                        let after = &content[cursor..];
                        let trimmed = after.trim_start();
                        let skip = after.len() - trimmed.len();
                        match trimmed.find(char::is_whitespace) {
                            Some(index) => cursor + skip + index,
                            None => content.len(),
                        }
                    } else {
                        state.next_boundary(cursor)
                    }
                }
                "home" => {
                    if ctrl {
                        0
                    } else {
                        state.line_bounds(cursor).0
                    }
                }
                "end" => {
                    if ctrl {
                        content.len()
                    } else {
                        state.line_bounds(cursor).1
                    }
                }
                "up" | "down" => {
                    let down = key == "down";
                    if field.is_single_line() {
                        if down { content.len() } else { 0 }
                    } else {
                        let Some(layout) = self.layout_for(field) else {
                            return;
                        };
                        let cursor_display =
                            display_byte_for_content(&state.content, cursor, layout.masked);
                        let target_display = layout
                            .layout
                            .byte_on_adjacent_line(cursor_display, down)
                            .unwrap_or(cursor_display);
                        content_byte_for_display(&state.content, target_display, layout.masked)
                    }
                }
                _ => return,
            }
        };
        let state = self.state_mut(field);
        if shift {
            state.select_to(target);
        } else {
            state.move_to(target);
        }
        state.is_selecting = false;
        self.after_field_changed(field, window, cx);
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
                .set_tooltip(&format!("Metis · 快捷键 {}", self.settings.hotkey));
        }
        let _ = self.runtime.save_desktop_settings(self.settings.clone());
        if !self.demo_mode
            && self.runtime.is_running()
            && let Err(error) = self
                .runtime
                .save_hotkey_config(self.settings.hotkey.clone(), Vec::new())
        {
            self.settings_error = Some(format!("保存快捷键到统一配置失败：{error}"));
        }
        cx.notify();
        status
    }

    fn close_temporary_card(&mut self) {
        if self.temporary_card == Some(TemporaryCard::Translate) && self.translation.running {
            if !self.demo_mode {
                let _ = self.runtime.cancel_translation();
            }
            self.translation.running = false;
        }
        self.temporary_card = None;
        self.hotkey_capture = false;
        self.hotkey_capture_error = None;
        self.settings_error = None;
        self.settings_info = None;
        if !self.demo_mode {
            self.active_field = FieldId::Composer;
        }
    }

    fn cycle_demo_state(&mut self, cx: &mut Context<Self>) {
        let next = self.demo_state.next();
        self.apply_demo_state(next, cx);
    }

    fn set_pinned(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.settings.pinned = pinned;
        let _ = self.runtime.save_desktop_settings(self.settings.clone());
        if let Some(tray) = &self.tray {
            tray.borrow().set_pinned(pinned);
        }
        cx.notify();
    }

    fn set_theme_preference(
        &mut self,
        pref: ThemePreference,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // An explicit user click always wins over the startup `METIS_THEME`
        // preview override so live switching stays interactive.
        self.env_theme_override = None;
        self.settings.theme = pref;
        let _ = self.runtime.save_desktop_settings(self.settings.clone());
        let resolved = theme::resolve_theme(pref, window.appearance(), None);
        self.resolved_theme = resolved;
        theme::set_active_theme(resolved);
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
        let field = self.active_field;
        let editable = self.field_accepts_input(field);
        let now = Instant::now();
        let (composing, guard) = if editable {
            let state = self.state(field);
            (state.is_composing(), state.commit_guard.is_active(now))
        } else {
            (false, false)
        };

        if self.demo_mode && ctrl && shift && !alt && !platform && key.eq_ignore_ascii_case("d") {
            cx.stop_propagation();
            if self.temporary_card.is_none() {
                self.cycle_demo_state(cx);
            }
            return;
        }

        if key == "escape" {
            cx.stop_propagation();
            if event.is_held {
                return;
            }
            if self.confirm_clear_history {
                self.confirm_clear_history = false;
                cx.notify();
                return;
            }
            // IME owns Escape while composing or right after a commit; menus
            // and the hide shortcut must not steal it.
            if composing || guard || self.state(self.active_field).is_composing() {
                return;
            }
            if self.workspace_menu_open {
                self.workspace_menu_open = false;
                cx.notify();
                return;
            }
            if self.access_mode_toggle.menu_open() {
                self.access_mode_toggle.close_menu();
                cx.notify();
                return;
            }
            if self.model_menu_open {
                self.model_menu_open = false;
                cx.notify();
                return;
            }
            if self.plus_menu_open {
                self.plus_menu_open = false;
                cx.notify();
                return;
            }
            let outcome = resolve_esc(EscContext {
                ime_composing: false,
                command_menu_open: self.command_menu_visible(),
                image_preview_open: self.composer_images.preview_open.is_some()
                    || self.history_preview.is_some(),
                temporary_card_open: self.temporary_card.is_some()
                    || self.editing_queue_id.is_some(),
                ime_commit_guard: false,
            });
            match outcome {
                EscOutcome::ImeConsumed => {}
                EscOutcome::CloseCommandMenu => {
                    self.command_dismissed = true;
                    cx.notify();
                }
                EscOutcome::CloseImagePreview => {
                    self.composer_images.clear_preview();
                    self.history_preview = None;
                    cx.notify();
                }
                EscOutcome::CloseTemporaryCard => {
                    if self.editing_queue_id.is_some() {
                        self.cancel_queue_edit(cx);
                    } else {
                        self.close_temporary_card();
                    }
                    cx.notify();
                }
                EscOutcome::HideWindow => {
                    self.hide_window_internal(true, window, cx);
                }
            }
            return;
        }

        if !editable {
            if self.temporary_card.is_some() && key == "enter" {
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
                        self.state_mut(field).select_all();
                        self.after_field_changed(field, window, cx);
                    }
                    return;
                }
                _ => {}
            }
        }

        if field == FieldId::Composer && !composing && !guard && self.temporary_card.is_none() {
            if self.workspace_menu_open {
                match key {
                    "up" | "down" => {
                        cx.stop_propagation();
                        let relocate_enabled = self.workspace_relocate_enabled();
                        let restore_enabled = !self.snapshot.workspace.is_default;
                        self.workspace_menu_selection = if key == "down" {
                            self.workspace_menu_selection
                                .next(relocate_enabled, restore_enabled)
                        } else {
                            self.workspace_menu_selection
                                .previous(relocate_enabled, restore_enabled)
                        };
                        cx.notify();
                        return;
                    }
                    "enter" | "space" => {
                        cx.stop_propagation();
                        if !event.is_held {
                            let action = self.workspace_menu_selection;
                            self.activate_workspace_action(action, window, cx);
                        }
                        return;
                    }
                    _ => {}
                }
            } else if self.access_mode_toggle.menu_open() {
                match key {
                    "up" | "down" | "left" | "right" => {
                        cx.stop_propagation();
                        self.access_menu_selected = if self.access_menu_selected.is_full_access() {
                            AccessMode::Restricted
                        } else {
                            AccessMode::FullAccess
                        };
                        cx.notify();
                        return;
                    }
                    "enter" | "space" => {
                        cx.stop_propagation();
                        if !event.is_held {
                            let mode = self.access_menu_selected;
                            self.access_mode_toggle.select(mode);
                            self.set_access_mode(mode, cx);
                        }
                        return;
                    }
                    _ => {}
                }
            } else if self.plus_menu_open {
                match key {
                    "up" | "down" | "left" | "right" => {
                        cx.stop_propagation();
                        self.plus_menu_selection =
                            if self.plus_menu_selection == 0 { 1 } else { 0 };
                        cx.notify();
                        return;
                    }
                    "enter" | "space" => {
                        cx.stop_propagation();
                        if !event.is_held {
                            let index = self.plus_menu_selection.min(1);
                            self.activate_plus_menu_action(index, window, cx);
                        }
                        return;
                    }
                    _ => {}
                }
            } else if self.model_menu_open {
                let len = self.snapshot.model.selectable.len();
                match key {
                    "up" | "down" if len > 0 => {
                        cx.stop_propagation();
                        self.model_menu_selection = if key == "down" {
                            (self.model_menu_selection + 1) % len
                        } else {
                            (self.model_menu_selection + len - 1) % len
                        };
                        cx.notify();
                        return;
                    }
                    "enter" | "space" if len > 0 => {
                        cx.stop_propagation();
                        if !event.is_held {
                            let index = self.model_menu_selection.min(len - 1);
                            if let Some(item) = self.snapshot.model.selectable.get(index).cloned() {
                                self.select_model(item.provider_id, item.model_name, window, cx);
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }

            if key == "tab" && !self.command_menu_visible() {
                cx.stop_propagation();
                self.close_composer_menus();
                if shift {
                    self.toolbar_focus.focus_previous();
                } else {
                    self.toolbar_focus.focus_next();
                }
                cx.notify();
                return;
            }

            if self.toolbar_focus.focused().is_some()
                && !self.composer_menu_open()
                && !self.command_menu_visible()
            {
                let control = self.toolbar_focus.focused().expect("checked toolbar focus");
                match key {
                    "left" => {
                        cx.stop_propagation();
                        self.toolbar_focus.focus(control.previous());
                        cx.notify();
                        return;
                    }
                    "right" => {
                        cx.stop_propagation();
                        self.toolbar_focus.focus(control.next());
                        cx.notify();
                        return;
                    }
                    "enter" | "space" => {
                        cx.stop_propagation();
                        if !event.is_held {
                            self.activate_toolbar_control(control, window, cx);
                        }
                        return;
                    }
                    _ => {}
                }
            }
        }

        if field == FieldId::Composer && self.toolbar_focus.focused().is_some() {
            self.toolbar_focus.clear();
            cx.notify();
        }

        if key == "enter" {
            cx.stop_propagation();
            if event.is_held {
                return;
            }
            if field != FieldId::Composer {
                if composing || guard {
                    return;
                }
                if field == FieldId::MemoryFactInput {
                    self.submit_memory_fact(window, cx);
                    return;
                }
                if field == FieldId::ModelName {
                    self.add_draft_models_from_input(window, cx);
                    return;
                }
                if field.multiline() {
                    self.state_mut(field).replace_selection("\n");
                    self.after_field_changed(field, window, cx);
                }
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
                    self.after_field_changed(FieldId::Composer, window, cx);
                }
                EnterAction::Steer => self.handle_steer(window, cx),
                EnterAction::Send | EnterAction::Queue => self.activate_send(window, cx),
            }
            return;
        }

        if composing || guard {
            return;
        }

        if field == FieldId::Composer
            && self.command_menu_visible()
            && (key == "up" || key == "down")
        {
            cx.stop_propagation();
            let len = self.slash_entries().len();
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
                self.state_mut(field).backspace();
                if field == FieldId::Composer {
                    self.command_dismissed = false;
                }
                self.after_field_changed(field, window, cx);
            }
            "delete" => {
                cx.stop_propagation();
                self.state_mut(field).delete_forward();
                if field == FieldId::Composer {
                    self.command_dismissed = false;
                }
                self.after_field_changed(field, window, cx);
            }
            "left" | "right" | "home" | "end" | "up" | "down" => {
                cx.stop_propagation();
                self.handle_navigation_key(field, key, shift, ctrl, window, cx);
            }
            "tab" => {
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    // ----- Rendering helpers ----------------------------------------------

    fn top_bar_icon_button(
        spec: TopBarIconSpec,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let listener = cx.listener(
            move |this: &mut MetisView,
                  _event: &ClickEvent,
                  window: &mut Window,
                  cx: &mut Context<MetisView>| {
                action(this, window, cx);
            },
        );
        div()
            .id(spec.id)
            .flex_none()
            .size(px(28.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.0))
            .when(spec.active, |el| el.bg(surface_subtle()))
            .hover(|style| style.bg(surface_hover()))
            .active(|style| style.opacity(0.8))
            .cursor_pointer()
            .tooltip(tooltip(spec.tooltip_text))
            .on_click(listener)
            .child(icons::render_hover_ui_icon(
                spec.icon,
                28.0,
                spec.icon_size,
                spec.rest_color,
                text_primary(),
            ))
            .into_any_element()
    }

    fn render_top_bar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let show_welcome = should_show_welcome(&self.messages, self.is_new_session);
        let title_budget =
            ((f32::from(window.viewport_size().width) - 208.0) / 13.5).clamp(4.0, 40.0) as usize;
        let title_node: AnyElement = if show_welcome {
            div()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(15.5))
                        .font_family(WORDMARK_FONT)
                        .text_color(text_primary())
                        .child("Metis"),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(1.0))
                        .h(px(11.0))
                        .mt(px(1.0))
                        .bg(border()),
                )
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .pt(px(1.0))
                        .text_size(px(12.0))
                        .font_family(SLOGAN_EN_FONT)
                        .italic()
                        .text_color(text_muted())
                        .child("a freehand agent"),
                )
                .into_any_element()
        } else {
            let title = self.session_title.as_deref().unwrap_or("Metis");
            let elided = truncate_chars(title, title_budget);
            div()
                .min_w(px(0.0))
                .truncate()
                .text_size(px(13.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child(elided)
                .into_any_element()
        };
        let drag_area = div()
            .id("titlebar-drag-area")
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .flex()
            .items_center()
            .gap(px(9.0))
            .pl(px(16.0))
            .pr(px(6.0))
            .window_control_area(WindowControlArea::Drag)
            .child(Self::brand_medallion(
                self.resolved_theme,
                24.0,
                15.0,
                false,
            ))
            .child(title_node)
            .into_any_element();

        let pinned = self.settings.pinned;
        let new_button = Self::top_bar_icon_button(
            TopBarIconSpec {
                id: "top-new",
                icon: icons::UiIcon::Plus,
                icon_size: 14.0,
                tooltip_text: "新建对话",
                active: false,
                rest_color: text_muted(),
            },
            cx,
            |this, window, cx| {
                this.new_session(window, cx);
            },
        );
        let more_button = Self::top_bar_icon_button(
            TopBarIconSpec {
                id: "top-more",
                icon: icons::UiIcon::More,
                icon_size: 15.0,
                tooltip_text: "更多操作：新建 / 恢复 / 任务 / 快捷键设置 / 四态演示 / 退出",
                active: self.more_menu_open,
                rest_color: if self.more_menu_open {
                    text_primary()
                } else {
                    text_muted()
                },
            },
            cx,
            |this, _window, cx| {
                this.close_composer_menus();
                this.more_menu_open = !this.more_menu_open;
                cx.notify();
            },
        );
        let pin_button = Self::top_bar_icon_button(
            TopBarIconSpec {
                id: "top-pin",
                icon: if pinned {
                    icons::UiIcon::PinFilled
                } else {
                    icons::UiIcon::Pin
                },
                icon_size: 14.0,
                tooltip_text: if pinned {
                    "取消固定（当前失去焦点不隐藏）"
                } else {
                    "固定窗口（失去焦点不隐藏）"
                },
                active: pinned,
                rest_color: if pinned { text_primary() } else { text_muted() },
            },
            cx,
            |this, _window, cx| {
                let next = !this.settings.pinned;
                this.set_pinned(next, cx);
            },
        );
        let hide_button = Self::top_bar_icon_button(
            TopBarIconSpec {
                id: "top-hide",
                icon: icons::UiIcon::Minimize,
                icon_size: 14.0,
                tooltip_text: "隐藏窗口（Esc），并恢复之前的焦点窗口",
                active: false,
                rest_color: text_muted(),
            },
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
            .border_b_1()
            .border_color(divider())
            .child(drag_area)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .pr(px(10.0))
                    .child(new_button)
                    .child(pin_button)
                    .child(more_button)
                    .child(hide_button),
            )
            .into_any_element()
    }

    fn render_background(&self, _window_height: f32, is_conversation: bool) -> AnyElement {
        let mut root = div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0));
        if is_conversation {
            root = root.bg(bg_top());
        } else {
            root = root.bg(linear_gradient(
                180.0,
                linear_color_stop(gradient_end(), 0.0),
                linear_color_stop(bg_top(), 0.45),
            ));
        }
        root.into_any_element()
    }

    fn decode_png_render_image(bytes: &[u8]) -> Arc<RenderImage> {
        let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(bytes))
            .expect("embedded brand mark must be valid PNG");
        let mut rgba = image::DynamicImage::from_decoder(decoder)
            .expect("embedded brand mark PNG must decode")
            .into_rgba8();
        // GPUI RenderImage expects BGRA pixel order.
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]))
    }

    fn brand_mark(theme: ResolvedTheme) -> Arc<RenderImage> {
        static CERAMIC_MARK: OnceLock<Arc<RenderImage>> = OnceLock::new();
        static OBSIDIAN_MARK: OnceLock<Arc<RenderImage>> = OnceLock::new();
        match theme {
            ResolvedTheme::Ceramic => CERAMIC_MARK
                .get_or_init(|| {
                    const MARK_PNG: &[u8] =
                        include_bytes!("../../../../assets/branding/metis-mark-512.png");
                    Self::decode_png_render_image(MARK_PNG)
                })
                .clone(),
            ResolvedTheme::Obsidian => OBSIDIAN_MARK
                .get_or_init(|| {
                    const MARK_PNG: &[u8] =
                        include_bytes!("../../../../assets/branding/metis-mark-dark-512.png");
                    Self::decode_png_render_image(MARK_PNG)
                })
                .clone(),
        }
    }

    fn render_brand_mark(theme: ResolvedTheme, size: f32) -> AnyElement {
        let image = Self::brand_mark(theme);
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _cx| {
                let _ = window.paint_image(bounds, Corners::default(), image, 0, false);
            },
        )
        .size(px(size))
        .into_any_element()
    }

    fn brand_medallion(
        theme: ResolvedTheme,
        diameter: f32,
        mark_size: f32,
        elevated: bool,
    ) -> AnyElement {
        let optical_top = (diameter * 0.03).round();
        let mut badge = div()
            .flex_none()
            .size(px(diameter))
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded_full()
            .bg(tile_bg())
            .border_1()
            .border_color(tile_border())
            .pt(px(optical_top))
            .child(Self::render_brand_mark(theme, mark_size));
        if elevated {
            badge = badge.shadow(shadow_composer());
        }
        badge.into_any_element()
    }

    fn render_brand_watermark(&self, is_conversation: bool) -> AnyElement {
        let opacity = watermark_opacity(self.resolved_theme, is_conversation);
        div()
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .flex()
            .items_center()
            .justify_center()
            .pb(px(18.0))
            .child(
                div()
                    .flex_none()
                    .opacity(opacity)
                    .child(Self::render_brand_mark(self.resolved_theme, 240.0)),
            )
            .into_any_element()
    }

    fn render_welcome(&self, _cx: &mut Context<Self>) -> AnyElement {
        let zh_slogan = div()
            .text_size(px(24.0))
            .line_height(px(34.0))
            .font_family(SLOGAN_ZH_FONT)
            .text_color(text_primary())
            .child("以简驭繁  随心而动");
        let en_slogan = div()
            .mt(px(8.0))
            .text_size(px(13.0))
            .line_height(px(19.0))
            .font_family(SLOGAN_EN_FONT)
            .italic()
            .text_color(text_muted())
            .child("Minimal harness   Practical wisdom");

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(OUTER_PADDING))
            .pb(px(18.0))
            .child(zh_slogan)
            .child(en_slogan)
            .into_any_element()
    }

    fn render_conversation(
        &mut self,
        conv_width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_history_image_previews(cx);
        let view = cx.entity();
        let selection = self.selection.clone();
        let copied_key = self.copied_code_key.clone();
        let now_local = Local::now();
        let now_instant = Instant::now();
        let mut rendered: Vec<AnyElement> = Vec::new();
        let geometry = conversation::Geometry {
            width: conv_width,
            scale: window.scale_factor(),
        };
        let height = f32::from(window.viewport_size().height);
        let scroll_y = -f32::from(self.scroll_handle.offset().y);
        // Re-pin when the hidden startup window changes to its final size.
        // A wheel already moved the offset before the next-frame callback.
        let pinned = self.reading.should_auto_scroll()
            && (f32::from(self.scroll_handle.max_offset().height) - scroll_y).abs() <= 1.;
        if pinned {
            self.scroll_handle.scroll_to_bottom();
            // Even empty rows are separated by GAP. Cover tall windows too.
            let minimum = (height / conversation::GAP).ceil() as usize + 2;
            self.history_start = self
                .history_start
                .min(self.messages.len().saturating_sub(minimum));
        }
        let first = self
            .history_start
            .min(self.messages.len().saturating_sub(1));
        // Request older messages before reaching the edge. The current first
        // row stays in the plan even when it would normally be virtualized.
        let added = if !self.reading.should_auto_scroll() && scroll_y <= height {
            first.min(conversation::PAGE)
        } else {
            0
        };
        self.history_start = first - added;
        let plan = self.message_layout.borrow().plan(
            geometry,
            self.messages.len() - first,
            if added > 0 { 0. } else { scroll_y },
            if added > 0 {
                height + scroll_y.max(0.)
            } else {
                height
            },
            selection.as_ref().is_some_and(|s| s.dragging),
        );
        let indices = (self.history_start..first).chain(plan.indices().map(|i| i + first));
        for index in indices {
            if index == plan.tail.start + first
                && let Some(height) = plan.spacer
            {
                rendered.push(div().flex_none().h(px(height)).into_any_element());
            }
            let message = &self.messages[index];
            let group_name = SharedString::from(format!("msg-{}", message.id));
            let timestamp =
                message_actions::format_message_timestamp(message.created_at, now_local);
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
                    let wrap = (conv_width * 0.84 - 28.0).max(80.0);
                    let attachment_strip = if !message.attachments.is_empty() {
                        Some(self.render_history_attachments(&message.attachments, wrap, cx))
                    } else {
                        None
                    };
                    let has_text = !message.content.trim().is_empty() || attachment_strip.is_none();
                    let content = render_parsed_blocks(
                        &view,
                        &message.id,
                        &self.markdown_cache.blocks(&message.id, &message.content),
                        wrap,
                        selection.as_ref(),
                        copied_key.as_deref(),
                    );
                    let copied = self.message_actions.is_copied(
                        &message.id,
                        CopyTarget::Question,
                        now_instant,
                    );
                    let copy_id = SharedString::from(format!("msg-copy-question-{}", message.id));
                    let copy_message_id = message.id.clone();
                    let copy_content = message.content.clone();
                    let copy_listener = cx.listener(
                        move |this: &mut MetisView,
                              _event: &ClickEvent,
                              window: &mut Window,
                              cx: &mut Context<MetisView>| {
                            this.copy_message_content(
                                &copy_message_id,
                                &copy_content,
                                CopyTarget::Question,
                                window,
                                cx,
                            );
                        },
                    );
                    let action_row = div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(message_actions::hover_timestamp(
                            group_name.clone(),
                            timestamp,
                            false,
                        ))
                        .child(message_actions::icon_button(
                            copy_id,
                            if copied {
                                message_actions::IconKind::Check
                            } else {
                                message_actions::IconKind::Copy
                            },
                            message_actions::copy_tooltip(copied, CopyTarget::Question),
                            copied,
                            copy_listener,
                        ));
                    rendered.push(
                        div()
                            .id(SharedString::from(format!("msg-user-{}", message.id)))
                            .group(group_name)
                            .flex()
                            .justify_end()
                            .w_full()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .gap(px(4.0))
                                    .child({
                                        let mut bubble = div()
                                            .rounded_tl(px(16.0))
                                            .rounded_tr(px(16.0))
                                            .rounded_bl(px(16.0))
                                            .rounded_br(px(5.0))
                                            .bg(user_bubble())
                                            .border_1()
                                            .border_color(user_bubble_border())
                                            .px(px(14.0))
                                            .py(px(10.0));
                                        if attachment_strip.is_some() {
                                            bubble = bubble.flex().flex_col().gap(px(6.0));
                                        }
                                        if let Some(strip) = attachment_strip {
                                            bubble = bubble.child(strip);
                                        }
                                        if has_text {
                                            bubble = bubble.child(content);
                                        }
                                        bubble
                                    })
                                    .child(action_row),
                            )
                            .into_any_element(),
                    );
                }
                MessageRole::Assistant | MessageRole::Tool => {
                    let mut column = div()
                        .id(SharedString::from(format!("msg-assistant-{}", message.id)))
                        .group(group_name.clone())
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(8.0))
                        .w_full()
                        .child(render_parsed_blocks(
                            &view,
                            &message.id,
                            &self.markdown_cache.blocks(&message.id, &message.content),
                            conv_width,
                            selection.as_ref(),
                            copied_key.as_deref(),
                        ));
                    if message.role == MessageRole::Assistant {
                        if !message.streaming
                            && (!message.content.trim().is_empty() || !message.sources.is_empty())
                        {
                            column = column.child(self.render_ai_action_bar(
                                message,
                                &group_name,
                                &timestamp,
                                now_instant,
                                cx,
                            ));
                        }
                        if !message.sources.is_empty()
                            && self.message_actions.sources_expanded(&message.id)
                        {
                            column = column.child(self.render_sources(
                                &message.id,
                                &message.sources,
                                cx,
                            ));
                        }
                    } else if !message.sources.is_empty() {
                        column =
                            column.child(self.render_sources(&message.id, &message.sources, cx));
                    }
                    rendered.push(column.into_any_element());
                }
            }
        }

        let scroll = self.scroll_handle.clone();
        let layout = self.message_layout.clone();
        let pin = (added > 0)
            .then(|| conversation::pin_previous_first(&mut rendered, added, scroll.clone()));
        let measured_scroll = scroll.clone();
        // A legacy pixel offset can resolve to the bottom. Check against the
        // first layout, before the startup window changes to its final size.
        let restoring = (!self.reading.should_auto_scroll()
            && scroll.bounds().size.height == px(0.))
        .then(|| (cx.entity().downgrade(), self.session_epoch));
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
                    .gap(px(conversation::GAP))
                    .w_full()
                    .px(px(OUTER_PADDING))
                    .pt(px(plan.padding))
                    .pb(px(32.0))
                    .on_children_prepainted(move |children, _window, cx| {
                        if let Some((weak, epoch)) = restoring.clone()
                            && measured_scroll.bounds().size.height > px(0.)
                            && measured_scroll.max_offset().height + measured_scroll.offset().y
                                <= px(1.)
                        {
                            cx.defer(move |cx| {
                                let _ = weak.update(cx, |view, cx| {
                                    if view.session_epoch == epoch {
                                        view.jump_to_bottom(cx);
                                    }
                                });
                            });
                        }
                        let origin = measured_scroll.bounds().top() + measured_scroll.offset().y;
                        let tops = children.iter().map(|b| f32::from(b.top() - origin));
                        if plan.full {
                            layout.borrow_mut().measure(geometry, tops);
                        } else if added > 0 {
                            layout.borrow_mut().prepend(tops.take(added + 1).collect());
                        }
                    })
                    .children(rendered),
            );

        let fade_mask = div()
            .absolute()
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .h(px(28.0))
            .bg(linear_gradient(
                180.0,
                linear_color_stop(canvas_transparent(), 0.0),
                linear_color_stop(bg_top(), 1.0),
            ));

        let mut shell = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .children(pin)
            .child(conversation)
            .child(fade_mask);

        if self.reading.show_jump_to_bottom() {
            let jump_listener = cx.listener(
                |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                    this.jump_to_bottom(cx);
                },
            );
            shell = shell.child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .right(px(0.0))
                    .bottom(px(10.0))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("jump-to-bottom")
                            .flex_none()
                            .size(px(30.0))
                            .rounded_full()
                            .bg(surface())
                            .border_1()
                            .border_color(border_strong())
                            .shadow(shadow_float())
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|style| style.bg(surface_hover()))
                            .tooltip(tooltip("回到底部"))
                            .on_click(jump_listener)
                            .child(icons::render_hover_ui_icon(
                                icons::UiIcon::ArrowDown,
                                30.0,
                                14.0,
                                text_secondary(),
                                text_primary(),
                            )),
                    ),
            );
        }

        shell.into_any_element()
    }

    fn render_ai_action_bar(
        &self,
        message: &DisplayMessage,
        group_name: &SharedString,
        timestamp: &str,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut row = div().flex().items_center().gap(px(2.0)).w_full();

        let regenerate_id = SharedString::from(format!("msg-regenerate-{}", message.id));
        let regenerate_message_id = message.id.clone();
        let regenerate_listener = cx.listener(
            move |this: &mut MetisView,
                  _event: &ClickEvent,
                  _window: &mut Window,
                  cx: &mut Context<MetisView>| {
                this.trigger_regenerate_message(regenerate_message_id.clone(), cx);
            },
        );
        row = row.child(message_actions::icon_button(
            regenerate_id,
            message_actions::IconKind::Regenerate,
            "重做",
            false,
            regenerate_listener,
        ));

        let answer_copied = self
            .message_actions
            .is_copied(&message.id, CopyTarget::Answer, now);
        let copy_id = SharedString::from(format!("msg-copy-answer-{}", message.id));
        let copy_message_id = message.id.clone();
        let copy_content = message.content.clone();
        let copy_listener = cx.listener(
            move |this: &mut MetisView,
                  _event: &ClickEvent,
                  window: &mut Window,
                  cx: &mut Context<MetisView>| {
                this.copy_message_content(
                    &copy_message_id,
                    &copy_content,
                    CopyTarget::Answer,
                    window,
                    cx,
                );
            },
        );
        row = row.child(message_actions::icon_button(
            copy_id,
            if answer_copied {
                message_actions::IconKind::Check
            } else {
                message_actions::IconKind::Copy
            },
            message_actions::copy_tooltip(answer_copied, CopyTarget::Answer),
            answer_copied,
            copy_listener,
        ));

        let scroll_id = SharedString::from(format!("msg-scroll-top-{}", message.id));
        let scroll_message_id = message.id.clone();
        let scroll_listener = cx.listener(
            move |this: &mut MetisView,
                  _event: &ClickEvent,
                  _window: &mut Window,
                  cx: &mut Context<MetisView>| {
                this.scroll_message_to_top(&scroll_message_id, cx);
            },
        );
        row = row.child(message_actions::icon_button(
            scroll_id,
            message_actions::IconKind::ArrowUp,
            "将此消息滚动到顶部",
            false,
            scroll_listener,
        ));

        if !message.sources.is_empty() {
            let expanded = self.message_actions.sources_expanded(&message.id);
            let capsule_id = SharedString::from(format!("msg-sources-{}", message.id));
            let sources_message_id = message.id.clone();
            let toggle_listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.message_actions.toggle_sources(&sources_message_id);
                    this.message_layout.borrow_mut().clear();
                    cx.notify();
                },
            );
            let mut capsule = div()
                .id(capsule_id)
                .flex_none()
                .flex()
                .items_center()
                .h(px(24.0))
                .px(px(9.0))
                .ml(px(4.0))
                .rounded_full()
                .border_1()
                .border_color(if expanded { accent_border() } else { divider() })
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(if expanded { accent() } else { text_secondary() })
                .cursor_pointer()
                .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
                .on_click(toggle_listener)
                .child(message_actions::sources_capsule_label(
                    message.sources.len(),
                ));
            capsule = if expanded {
                capsule.bg(accent_soft())
            } else {
                capsule.bg(surface())
            };
            row = row.child(capsule);
        }

        row = row.child(message_actions::hover_timestamp(
            group_name.clone(),
            timestamp.to_string(),
            true,
        ));
        row.into_any_element()
    }

    fn render_sources(
        &self,
        message_id: &str,
        sources: &[metis_core::SourceLink],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, source) in sources.iter().enumerate() {
            let url = source.url.clone();
            let tooltip_url = source.url.clone();
            let source_row_id = SharedString::from(format!("source-row-{message_id}-{index}"));
            let listener = cx.listener(
                move |_this: &mut MetisView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      _cx: &mut Context<MetisView>| {
                    let _ = open_external_url(&url);
                },
            );
            let domain = message_actions::url_domain(&source.url);
            let mut title_row = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .min_w(px(0.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .truncate()
                        .child(source.title.clone()),
                );
            if !domain.is_empty() {
                title_row = title_row.child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .font_family(MONO_FONT)
                        .text_color(text_muted())
                        .child(domain),
                );
            }
            rows.push(
                div()
                    .id(source_row_id)
                    .flex()
                    .items_center()
                    .w_full()
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(surface_hover()))
                    .tooltip(tooltip_string(tooltip_url))
                    .on_click(listener)
                    .child(title_row)
                    .into_any_element(),
            );
        }
        div()
            .w_full()
            .p(px(6.0))
            .rounded(px(8.0))
            .bg(surface())
            .border_1()
            .border_color(divider())
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(rows)
            .into_any_element()
    }

    fn render_queue(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.queue.is_empty() {
            return None;
        }
        let queue_paused = self
            .current_session()
            .map(|session| session.queue_paused)
            .unwrap_or(false);
        let mut rows: Vec<AnyElement> = Vec::new();
        for item in self.queue.items() {
            let id = item.id.clone();
            let edit_id = id.clone();
            let delete_id = id.clone();
            let edit_listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.begin_queue_edit(&edit_id, window, cx);
                },
            );
            let delete_listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.delete_queue_item(&delete_id, cx);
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
        let resume_listener = cx.listener(
            |this: &mut MetisView,
             _event: &ClickEvent,
             _window: &mut Window,
             cx: &mut Context<MetisView>| {
                let result = if this.demo_mode {
                    Ok(())
                } else if !this.session_id.is_empty() {
                    this.runtime.resume_queue(this.session_id.clone())
                } else {
                    Err("后台运行时未启动".to_string())
                };
                if let Err(error) = result {
                    this.set_notice(NoticeLevel::Error, error, None);
                }
                cx.notify();
            },
        );
        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .child(
                div()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(if queue_paused {
                        warning()
                    } else {
                        text_muted()
                    })
                    .child(format!(
                        "待发送（{}）{}",
                        self.queue.items().len(),
                        if queue_paused {
                            " · 队列已暂停"
                        } else {
                            ""
                        }
                    )),
            );
        if queue_paused {
            header = header.child(
                div()
                    .id("queue-resume")
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .bg(accent_soft())
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(accent())
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(resume_listener)
                    .child("继续队列"),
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
                .child(header)
                .children(rows)
                .into_any_element(),
        )
    }

    fn render_command_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.command_menu_visible() {
            return None;
        }
        let entries = self.slash_entries();
        if entries.is_empty() {
            return None;
        }
        let selected = self.command_selected.min(entries.len() - 1);
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let is_selected = index == selected;
            let listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    if let Some(entry) = this.slash_entries().into_iter().nth(index) {
                        this.execute_command_entry(entry, window, cx);
                    }
                },
            );
            let row_body = match &entry {
                SlashMenuEntry::Command(spec) => div()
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
                SlashMenuEntry::Model(item) => {
                    let short = model_short_name(&item.model_name, 34);
                    let show_full = short != item.model_name;
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .w_full()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(div().flex_none().w(px(14.0)).flex().items_center().child(
                                    if item.active {
                                        icons::render_ui_icon(
                                            icons::UiIcon::Check,
                                            12.0,
                                            11.0,
                                            accent(),
                                        )
                                    } else {
                                        div().into_any_element()
                                    },
                                ))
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
                                                .font_family(MONO_FONT)
                                                .text_color(if item.active {
                                                    accent()
                                                } else {
                                                    text_primary()
                                                })
                                                .truncate()
                                                .child(short),
                                        )
                                        .when(show_full, |el| {
                                            el.child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_family(MONO_FONT)
                                                    .text_color(text_muted())
                                                    .truncate()
                                                    .child(item.model_name.clone()),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(1.5))
                                        .rounded(px(5.0))
                                        .bg(surface())
                                        .border_1()
                                        .border_color(divider())
                                        .text_size(px(10.0))
                                        .font_family(UI_FONT)
                                        .text_color(text_secondary())
                                        .child(item.provider_name.clone()),
                                )
                                .when(!item.has_api_key, |el| {
                                    el.child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_family(UI_FONT)
                                            .text_color(warning())
                                            .child("缺密钥"),
                                    )
                                }),
                        )
                }
                SlashMenuEntry::OpenModelSettings => div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(accent())
                            .child(MODEL_SETTINGS_COMMAND.usage),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child(MODEL_SETTINGS_COMMAND.description),
                    ),
                SlashMenuEntry::Skill(skill) => {
                    let description = truncate_single_line(&skill.description, 56);
                    let description = if description.is_empty() {
                        "暂无描述".to_string()
                    } else {
                        description
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .w_full()
                        .overflow_hidden()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(13.0))
                                        .font_family(MONO_FONT)
                                        .text_color(accent())
                                        .child(format!("/{}", skill.name)),
                                )
                                .child(memory_skills::source_badge(skill.source)),
                        )
                        .child(
                            div()
                                .w_full()
                                .overflow_hidden()
                                .truncate()
                                .text_size(px(11.0))
                                .font_family(UI_FONT)
                                .text_color(text_secondary())
                                .child(description),
                        )
                }
                SlashMenuEntry::OpenSkillsSettings => div()
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(accent())
                            .child(SKILLS_SETTINGS_COMMAND.usage),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child(SKILLS_SETTINGS_COMMAND.description),
                    ),
                SlashMenuEntry::Session(session) => div()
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
                        .rounded(px(12.0))
                        .bg(popup_bg())
                        .border_1()
                        .border_color(popup_border())
                        .p(px(4.0))
                        .occlude()
                        .shadow(shadow_popup())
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

    fn render_composer_thumbnail_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.composer_images.items.is_empty() || self.editing_queue_id.is_some() {
            return None;
        }
        let mut tiles = Vec::new();
        for item in &self.composer_images.items {
            let id = item.id.clone();
            let label = item.label();
            let preview = item.preview.clone();
            let (width, height) = (item.width, item.height);
            let media: AnyElement = match preview {
                Some(image) => canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _cx| {
                        paint_image_contained(bounds, &image, width, height, window);
                    },
                )
                .size_full()
                .into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("…")
                    .into_any_element(),
            };
            let open_id = id.clone();
            let open_listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    if this.composer_images.find(&open_id).is_some() {
                        this.composer_images.preview_open = Some(open_id.clone());
                        cx.notify();
                    }
                },
            );
            let remove_id = id.clone();
            let remove_listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    cx.stop_propagation();
                    if !this.input.remove_token(&remove_id) {
                        this.composer_images.remove(&remove_id);
                    }
                    this.command_dismissed = false;
                    this.input_layout = None;
                    this.after_field_changed(FieldId::Composer, window, cx);
                },
            );
            tiles.push(
                div()
                    .id(SharedString::from(format!("composer-image-tile-{id}")))
                    .relative()
                    .flex_none()
                    .size(px(THUMB_SIZE))
                    .rounded(px(8.0))
                    .overflow_hidden()
                    .bg(surface_raised())
                    .border_1()
                    .border_color(border())
                    .cursor_pointer()
                    .hover(|style| style.border_color(border_strong()))
                    .on_click(open_listener)
                    .child(media)
                    .child(
                        div()
                            .absolute()
                            .bottom(px(2.0))
                            .left(px(2.0))
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(popup_bg())
                            .border_1()
                            .border_color(popup_border())
                            .text_size(px(9.0))
                            .line_height(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child(label),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("composer-image-remove-{id}")))
                            .absolute()
                            .top(px(2.0))
                            .right(px(2.0))
                            .size(px(16.0))
                            .rounded_full()
                            .bg(popup_bg())
                            .border_1()
                            .border_color(popup_border())
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|style| style.bg(surface_hover()))
                            .on_click(remove_listener)
                            .child(icons::render_ui_icon(
                                icons::UiIcon::Close,
                                8.0,
                                8.0,
                                text_primary(),
                            )),
                    ),
            );
        }
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .w_full()
                .children(tiles)
                .into_any_element(),
        )
    }

    fn render_history_attachments(
        &self,
        attachments: &[ImageAttachment],
        max_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const MESSAGE_THUMB: f32 = 72.0;
        let mut tiles = Vec::new();
        for attachment in attachments {
            let id = attachment.id.clone();
            let label = attachment.label();
            let preview = self.history_image_previews.get(&id).cloned();
            let (width, height) = (attachment.width, attachment.height);
            let media: AnyElement = match preview {
                Some(image) => canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _cx| {
                        paint_image_contained(bounds, &image, width, height, window);
                    },
                )
                .size_full()
                .into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("…")
                    .into_any_element(),
            };
            let open_id = id.clone();
            let open_listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.history_preview = Some(open_id.clone());
                    cx.notify();
                },
            );
            tiles.push(
                div()
                    .id(SharedString::from(format!("msg-image-tile-{id}")))
                    .relative()
                    .flex_none()
                    .size(px(MESSAGE_THUMB))
                    .rounded(px(10.0))
                    .overflow_hidden()
                    .bg(surface_raised())
                    .border_1()
                    .border_color(border())
                    .cursor_pointer()
                    .hover(|style| style.border_color(border_strong()))
                    .on_click(open_listener)
                    .child(media)
                    .child(
                        div()
                            .absolute()
                            .bottom(px(3.0))
                            .left(px(3.0))
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(popup_bg())
                            .border_1()
                            .border_color(popup_border())
                            .text_size(px(9.0))
                            .line_height(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child(label),
                    ),
            );
        }
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(8.0))
            .max_w(px(max_width.min(360.0)))
            .children(tiles)
            .into_any_element()
    }

    fn render_image_preview_overlays(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Vec<AnyElement>> {
        struct PreviewTarget {
            label: String,
            width: u32,
            height: u32,
            image: Option<Arc<RenderImage>>,
        }
        let target = if let Some(open) = self.composer_images.preview_open.as_ref() {
            self.composer_images.find(open).map(|item| PreviewTarget {
                label: item.label(),
                width: item.width,
                height: item.height,
                image: item.preview.clone(),
            })
        } else if let Some(open) = self.history_preview.as_ref() {
            self.messages
                .iter()
                .flat_map(|message| message.attachments.iter())
                .find(|attachment| &attachment.id == open)
                .map(|attachment| PreviewTarget {
                    label: attachment.label(),
                    width: attachment.width,
                    height: attachment.height,
                    image: self.history_image_previews.get(&attachment.id).cloned(),
                })
        } else {
            None
        }?;

        let viewport = window.viewport_size();
        let window_width = f32::from(viewport.width).max(1.0);
        let window_height = f32::from(viewport.height).max(1.0);
        let max_width = (window_width - 96.0).clamp(200.0, 860.0);
        let max_height = (window_height - 170.0).clamp(140.0, 720.0);
        let image_width = target.width.max(1) as f32;
        let image_height = target.height.max(1) as f32;
        let scale = (max_width / image_width)
            .min(max_height / image_height)
            .clamp(0.01, 2.0);
        let fit_width = (image_width * scale).round().max(1.0);
        let fit_height = (image_height * scale).round().max(1.0);
        let (width, height) = (target.width, target.height);

        let close_backdrop = cx.listener(
            |this: &mut MetisView,
             _event: &MouseDownEvent,
             _window: &mut Window,
             cx: &mut Context<MetisView>| {
                this.composer_images.clear_preview();
                this.history_preview = None;
                cx.notify();
            },
        );
        let close_button = cx.listener(
            |this: &mut MetisView,
             _event: &ClickEvent,
             _window: &mut Window,
             cx: &mut Context<MetisView>| {
                cx.stop_propagation();
                this.composer_images.clear_preview();
                this.history_preview = None;
                cx.notify();
            },
        );

        let media: AnyElement = match target.image {
            Some(image) => canvas(
                |_, _, _| (),
                move |bounds, _, window, _cx| {
                    paint_image_contained(bounds, &image, width, height, window);
                },
            )
            .size_full()
            .into_any_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child("图片解码中…")
                .into_any_element(),
        };

        let backdrop = div()
            .id("image-preview-backdrop")
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .bg(backdrop_scrim())
            .occlude()
            .on_mouse_down(MouseButton::Left, close_backdrop)
            .into_any_element();

        let card = div()
            .id("image-preview-card")
            .absolute()
            .top(px(0.0))
            .left(px(0.0))
            .right(px(0.0))
            .bottom(px(0.0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .occlude()
                    .p(px(12.0))
                    .rounded(px(16.0))
                    .bg(popup_bg())
                    .border_1()
                    .border_color(popup_border())
                    .shadow(shadow_popup())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        |_event: &MouseDownEvent, _window: &mut Window, _cx: &mut App| {},
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_primary())
                                    .child(target.label),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_muted())
                                    .child(format!("{} × {}", target.width, target.height)),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("image-preview-close")
                                    .flex_none()
                                    .size(px(24.0))
                                    .rounded_full()
                                    .bg(surface_subtle())
                                    .border_1()
                                    .border_color(border())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(surface_hover()))
                                    .on_click(close_button)
                                    .child(icons::render_ui_icon(
                                        icons::UiIcon::Close,
                                        11.0,
                                        11.0,
                                        text_primary(),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w(px(fit_width))
                            .h(px(fit_height))
                            .rounded(px(10.0))
                            .overflow_hidden()
                            .bg(surface_raised())
                            .border_1()
                            .border_color(divider())
                            .child(media),
                    ),
            )
            .into_any_element();

        Some(vec![backdrop, card])
    }

    fn render_composer(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let thumbnail_strip = self.render_composer_thumbnail_strip(cx);
        let composer_width = self.composer_text_width(window.viewport_size().width);
        let layout = self.input_layout.clone().unwrap_or_else(|| {
            build_input_layout(window, &self.input, INPUT_PLACEHOLDER, composer_width)
        });
        let visible_height = layout.visible_height;
        let focused =
            self.active_field == FieldId::Composer && self.focus_handle.is_focused(window);
        let input_element = self.input_element_for(FieldId::Composer, window, cx);

        let input_wrap = div()
            .id("composer-input")
            .flex_none()
            .w(composer_width)
            .min_h(px(22.0))
            .max_h(px(f32::from(visible_height).max(22.0)))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(
                    |this: &mut MetisView,
                     event: &MouseDownEvent,
                     window: &mut Window,
                     cx: &mut Context<MetisView>| {
                        this.on_field_mouse_down(FieldId::Composer, event, window, cx);
                    },
                ),
            )
            .on_mouse_move(cx.listener(
                |this: &mut MetisView,
                 event: &MouseMoveEvent,
                 window: &mut Window,
                 cx: &mut Context<MetisView>| {
                    this.on_field_mouse_move(FieldId::Composer, event, window, cx);
                },
            ))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(
                    |this: &mut MetisView,
                     event: &MouseUpEvent,
                     window: &mut Window,
                     cx: &mut Context<MetisView>| {
                        this.on_field_mouse_up(FieldId::Composer, event, window, cx);
                    },
                ),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(
                    |this: &mut MetisView,
                     event: &MouseUpEvent,
                     window: &mut Window,
                     cx: &mut Context<MetisView>| {
                        this.on_field_mouse_up(FieldId::Composer, event, window, cx);
                    },
                ),
            )
            .on_scroll_wheel(cx.listener(
                |this: &mut MetisView,
                 event: &ScrollWheelEvent,
                 _window: &mut Window,
                 cx: &mut Context<MetisView>| {
                    this.on_field_scroll(FieldId::Composer, event, cx);
                },
            ))
            .child(input_element);

        let viewport_width = f32::from(window.viewport_size().width);
        let controls_available = (viewport_width - OUTER_PADDING * 2.0 - 28.0 - 2.0).max(220.0);
        let controls_gap = if viewport_width < 400.0 { 5.0 } else { 8.0 };
        let controls_fixed = 28.0 + 28.0 + 30.0 + 5.0 * controls_gap;
        let controls_flexible = (controls_available - controls_fixed).max(120.0);
        let workspace_chip_max = (controls_flexible * 0.52).clamp(92.0, 168.0);
        let model_chip_max =
            (controls_flexible - workspace_chip_max).clamp(64.0, MODEL_CHIP_MAX_WIDTH);

        let plus_focused = self.toolbar_focus.is_focused(ComposerToolbarControl::Plus);
        let plus_button = div()
            .id("composer-plus")
            .flex_none()
            .size(px(28.0))
            .rounded_full()
            .bg(if plus_focused {
                accent_soft()
            } else {
                surface_subtle()
            })
            .border_1()
            .border_color(if plus_focused { accent() } else { border() })
            .flex()
            .items_center()
            .justify_center()
            .hover(|style| style.bg(surface_hover()))
            .active(|style| style.opacity(0.8))
            .cursor_pointer()
            .tooltip(tooltip("更多输入方式（独立翻译 / 粘贴）"))
            .on_click(cx.listener(
                |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                    this.activate_toolbar_control(ComposerToolbarControl::Plus, window, cx);
                },
            ))
            .child(icons::render_hover_ui_icon(
                icons::UiIcon::Plus,
                28.0,
                13.5,
                if plus_focused {
                    text_primary()
                } else {
                    text_secondary()
                },
                text_primary(),
            ));

        let mode = self.access_mode_toggle.mode();
        let (access_bg, access_border, access_text, access_tip, access_icon) =
            if mode.is_full_access() {
                (
                    access_full_bg(),
                    access_full_border(),
                    access_full_text(),
                    "完全访问：本机文件与命令直接放行，免确认弹窗（点击切换）",
                    icons::UiIcon::ShieldAlert,
                )
            } else {
                (
                    access_restricted_bg(),
                    access_restricted_border(),
                    access_restricted_text(),
                    "限制访问：工作区内直接执行，越界操作再询问（点击切换）",
                    icons::UiIcon::Shield,
                )
            };
        let access_focused = self
            .toolbar_focus
            .is_focused(ComposerToolbarControl::AccessMode);
        let access_button = div()
            .id("composer-access-mode")
            .flex_none()
            .size(px(28.0))
            .rounded_full()
            .bg(access_bg)
            .border_1()
            .border_color(if access_focused {
                accent()
            } else {
                access_border
            })
            .flex()
            .items_center()
            .justify_center()
            .hover(|style| style.opacity(0.9))
            .active(|style| style.opacity(0.8))
            .cursor_pointer()
            .tooltip(tooltip(access_tip))
            .on_click(cx.listener(
                |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                    this.activate_toolbar_control(ComposerToolbarControl::AccessMode, window, cx);
                },
            ))
            .child(icons::render_ui_icon(access_icon, 15.0, 15.0, access_text));

        let workspace = self.snapshot.workspace.clone();
        let workspace_focused = self
            .toolbar_focus
            .is_focused(ComposerToolbarControl::Workspace);
        let workspace_pending = self.workspace_change_pending();
        let workspace_pick_active = self.workspace_pick_pending.is_some();
        let workspace_label =
            workspace_display_label(&workspace.root, workspace.is_default, workspace.available);
        let workspace_pick_relocate = self.workspace_pick_relocate;
        let workspace_label: String = if workspace_pick_active {
            if workspace_pick_relocate {
                "重新定位工作区…".to_string()
            } else {
                "选择文件夹…".to_string()
            }
        } else {
            workspace_label
        };
        let workspace_tip = if workspace_pick_active {
            if workspace_pick_relocate {
                "正在选择文件夹以重新定位原工作区…".to_string()
            } else {
                "正在文件夹选择对话框中…".to_string()
            }
        } else if workspace_pending {
            "正在切换工作区…".to_string()
        } else {
            workspace_tooltip(&workspace.root, workspace.is_default, workspace.available)
        };
        let workspace_text = if !workspace.available {
            warning()
        } else if self.workspace_menu_open || workspace_focused {
            text_primary()
        } else {
            text_secondary()
        };
        let workspace_bg = if !workspace.available {
            warning_bg()
        } else if self.workspace_menu_open {
            surface_hover()
        } else if workspace_focused {
            accent_soft()
        } else {
            canvas_transparent()
        };
        let workspace_border = if workspace_focused {
            accent()
        } else if !workspace.available {
            warning().opacity(0.55)
        } else {
            canvas_transparent()
        };
        let workspace_button = div()
            .id("composer-workspace")
            .flex_none()
            .max_w(px(workspace_chip_max))
            .h(px(28.0))
            .px(px(7.0))
            .rounded(px(8.0))
            .bg(workspace_bg)
            .border_1()
            .border_color(workspace_border)
            .flex()
            .items_center()
            .gap(px(4.0))
            .text_size(px(12.0))
            .font_family(UI_FONT)
            .text_color(workspace_text)
            .when(!workspace_pending, |el| el.cursor_pointer())
            .when(workspace_pending, |el| el.opacity(0.72))
            .hover(|style| style.bg(surface_hover()))
            .when(!self.workspace_menu_open, |el| {
                el.tooltip(tooltip_string(workspace_tip))
            })
            .on_click(cx.listener(
                |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                    if this.workspace_change_pending() {
                        return;
                    }
                    this.more_menu_open = false;
                    this.model_menu_open = false;
                    this.access_mode_toggle.close_menu();
                    this.plus_menu_open = false;
                    this.toolbar_focus.focus(ComposerToolbarControl::Workspace);
                    this.toggle_workspace_menu();
                    window.focus(&this.focus_handle);
                    cx.notify();
                },
            ))
            .child(icons::render_ui_icon(
                icons::UiIcon::Folder,
                12.5,
                12.5,
                workspace_text,
            ))
            .child(div().min_w(px(0.0)).truncate().child(workspace_label));

        let model = self.snapshot.model.clone();
        let model_ready = self.model_ready();
        let model_label = if model_ready && !model.model_name.trim().is_empty() {
            model_short_name(&model.model_name, MODEL_LABEL_MAX_CHARS)
        } else {
            "配置模型".to_string()
        };
        let model_tip = if model_ready {
            let full = model_tooltip(&model.base_url, &model.model_name);
            let provider = model.active_provider_name.trim();
            if full.is_empty() {
                "切换模型或打开模型设置".to_string()
            } else if provider.is_empty() {
                format!("{full}\n点击快速切换模型")
            } else {
                format!("{provider}\n{full}\n点击快速切换模型")
            }
        } else {
            "尚未配置模型：点击配置 Base URL、模型名称与 API Key".to_string()
        };
        let model_button = div()
            .id("composer-model")
            .flex_none()
            .max_w(px(model_chip_max))
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .text_size(px(12.0))
            .font_family(UI_FONT)
            .when(model_ready, |el| {
                el.text_color(if self.model_menu_open {
                    text_primary()
                } else {
                    text_secondary()
                })
                .when(self.model_menu_open, |el| el.bg(surface_hover()))
                .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
            })
            .when(!model_ready, |el| {
                el.bg(accent_soft())
                    .text_color(text_primary())
                    .border_1()
                    .border_color(border())
                    .hover(|style| style.bg(surface_hover()))
            })
            .cursor_pointer()
            .when(!self.model_menu_open, |el| {
                el.tooltip(tooltip_string(model_tip))
            })
            .on_click(cx.listener(
                |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                    if !this.snapshot.model.selectable.is_empty() {
                        this.more_menu_open = false;
                        this.close_composer_menus();
                        this.toolbar_focus.clear();
                        this.model_menu_open = true;
                        this.model_menu_selection = this
                            .snapshot
                            .model
                            .selectable
                            .iter()
                            .position(|item| item.active)
                            .unwrap_or(0);
                    } else {
                        this.open_settings_tab(SettingsTab::Model);
                    }
                    window.focus(&this.focus_handle);
                    cx.notify();
                },
            ))
            .child(div().min_w(px(0.0)).truncate().child(model_label))
            .child(icons::render_ui_icon(
                icons::UiIcon::ChevronDown,
                10.5,
                10.5,
                if model_ready {
                    text_secondary()
                } else {
                    text_primary()
                },
            ));

        let has_text = !self.input.content.trim().is_empty();
        let editing_queue = self.editing_queue_id.is_some();
        let send_enabled = has_text || editing_queue || !self.composer_images.items.is_empty();
        let send_stop_button = if self.busy {
            div()
                .id("composer-stop")
                .flex_none()
                .size(px(30.0))
                .rounded_full()
                .bg(danger())
                .flex()
                .items_center()
                .justify_center()
                .hover(|style| style.opacity(0.86))
                .cursor_pointer()
                .tooltip(tooltip("停止当前生成（已生成内容会保留）"))
                .on_click(cx.listener(
                    |this,
                     _event: &ClickEvent,
                     _window: &mut Window,
                     cx: &mut Context<MetisView>| {
                        this.stop_active_run(cx);
                    },
                ))
                .child(icons::render_ui_icon(
                    icons::UiIcon::StopSquare,
                    30.0,
                    13.0,
                    danger_fg(),
                ))
                .into_any_element()
        } else {
            let send_icon = if editing_queue {
                icons::UiIcon::Check
            } else {
                icons::UiIcon::ArrowUp
            };
            let send_icon_color = if send_enabled { cta_fg() } else { text_muted() };
            div()
                .id("composer-send")
                .flex_none()
                .size(px(30.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .when(send_enabled, |el| {
                    el.bg(cta_bg())
                        .hover(|style| style.bg(cta_bg_hover()))
                        .cursor_pointer()
                        .tooltip(tooltip(if editing_queue {
                            "保存排队消息（Enter）"
                        } else if self.busy {
                            "加入待发送队列（Enter）"
                        } else {
                            "发送（Enter）"
                        }))
                })
                .when(!send_enabled, |el| el.bg(surface_raised()))
                .on_click(cx.listener(
                    |this,
                     _event: &ClickEvent,
                     window: &mut Window,
                     cx: &mut Context<MetisView>| {
                        if this.editing_queue_id.is_some()
                            || !this.input.content.trim().is_empty()
                            || !this.composer_images.items.is_empty()
                            || this.command_menu_visible()
                        {
                            this.activate_send(window, cx);
                        }
                    },
                ))
                .child(icons::render_ui_icon(
                    send_icon,
                    30.0,
                    14.0,
                    send_icon_color,
                ))
                .into_any_element()
        };

        let controls_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(controls_gap))
            .w_full()
            .child(plus_button)
            .child(access_button)
            .child(workspace_button)
            .child(div().flex_1().min_w(px(0.0)))
            .child(model_button)
            .child(send_stop_button);

        let capsule = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .px(px(14.0))
            .pt(px(12.0))
            .pb(px(10.0))
            .rounded(px(18.0))
            .bg(composer_bg())
            .border_1()
            .border_color(if focused {
                composer_focus_border()
            } else {
                composer_border()
            })
            .shadow(shadow_composer())
            .children(thumbnail_strip)
            .child(input_wrap)
            .child(controls_row);

        let edit_hint = if self.editing_queue_id.is_some() {
            Some(
                div()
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
            .pb(px(16.0))
            .pt(px(4.0))
            .children(edit_hint)
            .child(capsule)
            .into_any_element()
    }

    fn render_tool_status(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tool_calls = self
            .current_session()
            .map(|session| session.tool_calls.clone())
            .unwrap_or_default();
        if tool_calls.is_empty() && !self.busy {
            return None;
        }
        let active_call = tool_calls.iter().rev().find(|call| {
            matches!(
                call.phase,
                ToolPhase::WaitingApproval | ToolPhase::Dispatched | ToolPhase::NotDispatched
            )
        });
        let running = self.busy || active_call.is_some();
        let status_text = if let Some(call) = active_call {
            format!("正在执行 {}…", call.tool_name)
        } else if self.busy {
            if self.demo_mode {
                self.tool_status
                    .clone()
                    .unwrap_or_else(|| "思考中…".to_string())
            } else {
                "思考中…".to_string()
            }
        } else {
            String::new()
        };
        let total = tool_calls.len();
        let expanded = self.tool_steps_expanded;
        let label = if total == 0 {
            status_text.clone()
        } else if self.busy && !status_text.is_empty() {
            format!("{status_text} · 已调用 {total} 个工具")
        } else {
            format!("已调用 {total} 个工具")
        };
        let dot_color = if running { warning() } else { success() };
        let toggle_listener = cx.listener(
            |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                this.tool_steps_expanded = !this.tool_steps_expanded;
                cx.notify();
            },
        );
        let pill = div()
            .id("tool-steps-toggle")
            .flex()
            .items_center()
            .gap(px(7.0))
            .px(px(11.0))
            .py(px(6.0))
            .rounded_full()
            .bg(surface_subtle())
            .border_1()
            .border_color(border())
            .when(total > 0, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(surface_hover()).border_color(border_strong()))
                    .on_click(toggle_listener)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w(px(0.0))
                    .child(div().flex_none().size(px(6.0)).rounded_full().bg(dot_color))
                    .child(
                        div()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child(label),
                    ),
            )
            .when(total > 0, |el| {
                el.child(icons::render_hover_ui_icon(
                    if expanded {
                        icons::UiIcon::ChevronDown
                    } else {
                        icons::UiIcon::ChevronRight
                    },
                    14.0,
                    11.0,
                    text_muted(),
                    text_primary(),
                ))
            });

        let mut children: Vec<AnyElement> =
            vec![div().flex().w_full().child(pill).into_any_element()];
        if total > 0 && expanded {
            let mut rows: Vec<AnyElement> = Vec::new();
            for call in tool_calls.iter().rev().take(8) {
                let elapsed_ms = (call.updated_at - call.created_at)
                    .num_milliseconds()
                    .max(0);
                let mut detail = format!(
                    "{} / {} · {} · 耗时 {} ms · {}",
                    call.server_name,
                    call.tool_name,
                    tool_phase_label(call.phase),
                    elapsed_ms,
                    if call.verifiable {
                        "可核验"
                    } else {
                        "不可核验"
                    }
                );
                if let Some(summary) = call.summary.as_deref() {
                    detail.push_str(" · ");
                    detail.push_str(summary);
                }
                if let Some(error) = call.error.as_deref() {
                    detail.push_str(" · 错误：");
                    detail.push_str(error);
                }
                let failed = matches!(
                    call.phase,
                    ToolPhase::Failed | ToolPhase::Denied | ToolPhase::Unknown
                );
                rows.push(
                    div()
                        .w_full()
                        .px(px(6.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .text_size(px(11.0))
                        .font_family(MONO_FONT)
                        .text_color(if failed { danger() } else { text_secondary() })
                        .child(detail)
                        .into_any_element(),
                );
            }
            children.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .w_full()
                    .p(px(8.0))
                    .rounded(px(12.0))
                    .bg(surface())
                    .border_1()
                    .border_color(border())
                    .children(rows)
                    .into_any_element(),
            );
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(8.0))
                .children(children)
                .into_any_element(),
        )
    }

    fn render_more_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let menu_width = 256.0;
        let item = |id: &str, label: String, hint: Option<&'static str>, action: MoreMenuAction| {
            let listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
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
        let current_theme = self.settings.theme;
        let next_theme = appearance::next_theme_preference(current_theme);
        let mut rows = vec![
            item(
                "new",
                "新建".to_string(),
                Some("/new"),
                Box::new(|this, window, cx| {
                    this.more_menu_open = false;
                    this.new_session(window, cx);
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
                "appearance",
                "外观与设置".to_string(),
                None,
                Box::new(|this, _window, cx| {
                    this.open_settings_tab(SettingsTab::General);
                    cx.notify();
                }),
            ),
            item(
                "theme-cycle",
                format!("切换主题（{}）", current_theme.label()),
                Some("主题"),
                Box::new(move |this, window, cx| {
                    this.more_menu_open = false;
                    this.set_theme_preference(next_theme, window, cx);
                }),
            ),
            item(
                "settings",
                "模型设置…".to_string(),
                None,
                Box::new(|this, _window, cx| {
                    this.open_settings_tab(SettingsTab::Model);
                    cx.notify();
                }),
            ),
            item(
                "clear-history",
                "清除本地历史".to_string(),
                None,
                Box::new(|this, _window, cx| {
                    this.more_menu_open = false;
                    this.confirm_clear_history = true;
                    cx.notify();
                }),
            ),
        ];
        if self.demo_mode {
            rows.push(item(
                "demo",
                format!("四态演示（{}）", self.demo_state.label()),
                Some("Ctrl+Shift+D"),
                Box::new(move |this, _window, cx| {
                    this.more_menu_open = false;
                    this.apply_demo_state(next_demo, cx);
                }),
            ));
        }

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
            .rounded(px(12.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .occlude()
            .shadow(shadow_popup())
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
        let translate_selected = self.plus_menu_selection == 0;
        let paste_selected = self.plus_menu_selection == 1;
        let translate_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.activate_plus_menu_action(0, window, cx);
            },
        );
        let paste_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.activate_plus_menu_action(1, window, cx);
            },
        );
        div()
            .id("plus-menu")
            .absolute()
            .left(px(OUTER_PADDING))
            .bottom(px(composer_height + 14.0 + 8.0))
            .w(px(230.0))
            .rounded(px(12.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .occlude()
            .shadow(shadow_popup())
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
                    .when(translate_selected, |el| {
                        el.bg(surface_hover()).border_1().border_color(accent())
                    })
                    .when(!translate_selected, |el| {
                        el.border_1().border_color(canvas_transparent())
                    })
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(translate_listener)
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
                            .child("不使用主会话历史与 MCP，结果需手动加入对话"),
                    ),
            )
            .child(
                div()
                    .id("plus-menu-paste")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .when(paste_selected, |el| {
                        el.bg(surface_hover()).border_1().border_color(accent())
                    })
                    .when(!paste_selected, |el| {
                        el.border_1().border_color(canvas_transparent())
                    })
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(paste_listener)
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child("粘贴到输入框"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child("把剪贴板文本插入当前输入"),
                    ),
            )
            .into_any_element()
    }

    fn render_access_menu(&self, composer_height: f32, cx: &mut Context<Self>) -> AnyElement {
        let current = self.access_mode_toggle.mode();
        let item = |mode: AccessMode,
                    title: &'static str,
                    description: &'static str,
                    cx: &mut Context<Self>| {
            let selected = current == mode;
            let highlighted = self.access_menu_selected == mode;
            let listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.set_access_mode(mode, cx);
                    window.focus(&this.focus_handle);
                    cx.notify();
                },
            );
            div()
                .id(if mode.is_full_access() {
                    "access-menu-full"
                } else {
                    "access-menu-restricted"
                })
                .flex()
                .flex_row()
                .items_start()
                .gap(px(6.0))
                .w_full()
                .px(px(8.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(if highlighted {
                    accent()
                } else {
                    canvas_transparent()
                })
                .when(selected || highlighted, |el| el.bg(surface_hover()))
                .hover(|style| style.bg(surface_hover()))
                .cursor_pointer()
                .on_click(listener)
                .child(
                    div()
                        .flex_none()
                        .w(px(14.0))
                        .flex()
                        .items_center()
                        .child(if selected {
                            icons::render_ui_icon(icons::UiIcon::Check, 12.0, 11.0, accent())
                        } else {
                            div().into_any_element()
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_family(UI_FONT)
                                .text_color(text_primary())
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_family(UI_FONT)
                                .text_color(text_muted())
                                .child(description),
                        ),
                )
                .into_any_element()
        };
        div()
            .id("access-mode-menu")
            .absolute()
            .left(px(OUTER_PADDING + 14.0 + 28.0 + 8.0))
            .bottom(px(composer_height + 14.0 + 8.0))
            .w(px(ACCESS_MENU_WIDTH))
            .rounded(px(12.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .occlude()
            .shadow(shadow_popup())
            .child(item(
                AccessMode::Restricted,
                "限制访问",
                "工作区内与常规查询直接执行，越界操作再询问",
                cx,
            ))
            .child(item(
                AccessMode::FullAccess,
                "完全访问",
                "本机文件与命令直接放行，免确认弹窗",
                cx,
            ))
            .into_any_element()
    }

    fn render_workspace_menu(
        &self,
        composer_height: f32,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let workspace = &self.snapshot.workspace;
        let pending = self.workspace_change_pending();
        let has_conversation = self.session_has_conversation();
        let active_run = self.session_has_active_run();
        let width = (viewport_width - OUTER_PADDING * 2.0).clamp(220.0, WORKSPACE_MENU_WIDTH);
        let desired_left = OUTER_PADDING + 14.0 + 28.0 + 8.0 + 28.0 + 8.0;
        let left = desired_left
            .min(viewport_width - OUTER_PADDING - width)
            .max(OUTER_PADDING);
        let path_text = workspace.root.display().to_string();
        let path_text = if path_text.trim().is_empty() {
            "默认工作区".to_string()
        } else {
            path_text
        };
        let path_chars = (((width - 24.0) / 7.2).floor() as usize).max(12);
        let wrapped_path = wrap_workspace_path(&path_text, path_chars);
        let relocate_enabled = self.workspace_relocate_enabled();
        let relocate_selected = self.workspace_menu_selection == WorkspaceMenuAction::Relocate;
        let pick_selected = self.workspace_menu_selection == WorkspaceMenuAction::PickFolder;
        let restore_selected = self.workspace_menu_selection == WorkspaceMenuAction::RestoreDefault;
        let restore_enabled = !workspace.is_default && !pending;
        let relocate_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.activate_workspace_action(WorkspaceMenuAction::Relocate, window, cx);
            },
        );
        let pick_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.activate_workspace_action(WorkspaceMenuAction::PickFolder, window, cx);
            },
        );
        let restore_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.activate_workspace_action(WorkspaceMenuAction::RestoreDefault, window, cx);
            },
        );
        let mut path_box = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .rounded(px(8.0))
            .bg(surface_subtle())
            .border_1()
            .border_color(divider())
            .px(px(9.0))
            .py(px(7.0))
            .child(
                div()
                    .text_size(px(10.5))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child(if workspace.is_default {
                        "当前工作区 · 默认"
                    } else if workspace.available {
                        "当前工作区"
                    } else {
                        "当前工作区 · 不可用"
                    }),
            );
        for line in wrapped_path.lines() {
            path_box = path_box.child(
                div()
                    .text_size(px(11.5))
                    .font_family(MONO_FONT)
                    .text_color(if workspace.available {
                        text_primary()
                    } else {
                        warning()
                    })
                    .child(line.to_string()),
            );
        }
        let mut menu = div()
            .id("workspace-menu")
            .absolute()
            .left(px(left))
            .bottom(px(composer_height + 14.0 + 8.0))
            .w(px(width))
            .rounded(px(12.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .occlude()
            .shadow(shadow_popup())
            .child(
                div()
                    .px(px(8.0))
                    .pt(px(4.0))
                    .pb(px(2.0))
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("会话工作区"),
            )
            .child(div().px(px(4.0)).child(path_box));
        if !workspace.available {
            menu = menu.child(
                div()
                    .mx(px(4.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .rounded(px(8.0))
                    .bg(warning_bg())
                    .border_1()
                    .border_color(warning().opacity(0.35))
                    .px(px(9.0))
                    .py(px(7.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_family(UI_FONT)
                            .text_color(warning())
                            .child("工作区不可用"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child("原文件夹不存在或无法访问。请重新定位原工作区；不会自动回退到默认工作区。"),
                    ),
            );
            let relocate_highlighted = relocate_selected && relocate_enabled;
            let relocate_color = if relocate_enabled {
                warning()
            } else {
                text_muted()
            };
            let relocate_description = if active_run {
                "会话运行中：结束或停止后再重新定位"
            } else {
                "保留历史、草稿与队列，不自动重放"
            };
            let relocate_row = div()
                .id("workspace-menu-relocate")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .px(px(8.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .bg(if relocate_highlighted {
                    surface_hover()
                } else {
                    canvas_transparent()
                })
                .border_1()
                .border_color(if relocate_highlighted {
                    accent()
                } else {
                    canvas_transparent()
                })
                .when(relocate_enabled, |el| {
                    el.hover(|style| style.bg(surface_hover()))
                        .cursor_pointer()
                        .on_click(relocate_listener)
                })
                .child(icons::render_ui_icon(
                    icons::UiIcon::Folder,
                    15.0,
                    14.0,
                    relocate_color,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_family(UI_FONT)
                                .text_color(relocate_color)
                                .child("重新定位原工作区…"),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_family(UI_FONT)
                                .text_color(text_muted())
                                .child(relocate_description),
                        ),
                );
            menu = menu.child(relocate_row);
        }
        let pick_description = if has_conversation {
            "将新建会话并使用所选文件夹，原草稿、历史与队列保留在原会话"
        } else {
            "更改当前会话的工作区，草稿保留"
        };
        let pick_row = div()
            .id("workspace-menu-pick")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .px(px(8.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(if pick_selected {
                surface_hover()
            } else {
                canvas_transparent()
            })
            .border_1()
            .border_color(if pick_selected {
                accent()
            } else {
                canvas_transparent()
            })
            .when(!pending, |el| {
                el.hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(pick_listener)
            })
            .child(icons::render_ui_icon(
                icons::UiIcon::Folder,
                15.0,
                14.0,
                text_primary(),
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child("选择文件夹…"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child(pick_description),
                    ),
            );
        let restore_title_color = if restore_enabled {
            text_primary()
        } else {
            text_muted()
        };
        let restore_description = if workspace.is_default {
            "当前已使用默认工作区"
        } else if has_conversation {
            "新建会话并使用内置默认工作区，原草稿、历史与队列保留在原会话"
        } else {
            "恢复为内置默认工作区，当前草稿保留"
        };
        let restore_highlighted = restore_selected && restore_enabled;
        let restore_row = div()
            .id("workspace-menu-restore")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .px(px(8.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(if restore_highlighted {
                surface_hover()
            } else {
                canvas_transparent()
            })
            .border_1()
            .border_color(if restore_highlighted {
                accent()
            } else {
                canvas_transparent()
            })
            .when(restore_enabled, |el| {
                el.hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(restore_listener)
            })
            .child(icons::render_ui_icon(
                icons::UiIcon::Folder,
                15.0,
                14.0,
                restore_title_color,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(restore_title_color)
                            .child("恢复默认工作区"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child(restore_description),
                    ),
            );
        menu.child(pick_row)
            .child(restore_row)
            .child(
                div()
                    .px(px(8.0))
                    .pt(px(1.0))
                    .pb(px(3.0))
                    .text_size(px(10.5))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("↑/↓ 选择 · Enter 确认 · Esc 关闭"),
            )
            .into_any_element()
    }

    fn render_model_menu(&self, composer_height: f32, cx: &mut Context<Self>) -> AnyElement {
        let items = self.snapshot.model.selectable.clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, item) in items.into_iter().enumerate() {
            let highlighted = self.model_menu_selection == index;
            let provider_id = item.provider_id.clone();
            let model_name = item.model_name.clone();
            let short = model_short_name(&item.model_name, 28);
            let sub = if item.has_api_key {
                item.provider_name.clone()
            } else {
                format!("{} · 缺密钥", item.provider_name)
            };
            let listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.select_model(provider_id.clone(), model_name.clone(), window, cx);
                },
            );
            rows.push(
                div()
                    .id(SharedString::from(format!("model-menu-item-{index}")))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(6.0))
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.5))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if highlighted {
                        accent()
                    } else {
                        canvas_transparent()
                    })
                    .when(item.active || highlighted, |el| el.bg(surface_hover()))
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(listener)
                    .child(
                        div()
                            .flex_none()
                            .w(px(14.0))
                            .pt(px(2.0))
                            .flex()
                            .items_center()
                            .child(if item.active {
                                icons::render_ui_icon(icons::UiIcon::Check, 12.0, 11.0, accent())
                            } else {
                                div().into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.5))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_family(MONO_FONT)
                                    .text_color(if item.active {
                                        accent()
                                    } else {
                                        text_primary()
                                    })
                                    .truncate()
                                    .child(short),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_family(UI_FONT)
                                    .text_color(if item.has_api_key {
                                        text_muted()
                                    } else {
                                        warning()
                                    })
                                    .truncate()
                                    .child(sub),
                            ),
                    )
                    .into_any_element(),
            );
        }
        let manage_row = div()
            .id("model-menu-manage")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .text_size(px(12.0))
            .font_family(UI_FONT)
            .text_color(accent())
            .hover(|style| style.bg(surface_hover()))
            .cursor_pointer()
            .on_click(cx.listener(
                |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                    this.open_settings_tab(SettingsTab::Model);
                    window.focus(&this.focus_handle);
                    cx.notify();
                },
            ))
            .child("管理服务商与模型…")
            .child(icons::render_ui_icon(
                icons::UiIcon::ChevronRight,
                11.0,
                11.0,
                accent(),
            ));
        div()
            .id("model-switcher-menu")
            .absolute()
            .right(px(OUTER_PADDING + 14.0))
            .bottom(px(composer_height + 14.0 + 8.0))
            .w(px(MODEL_MENU_WIDTH))
            .rounded(px(12.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .occlude()
            .shadow(shadow_popup())
            .child(
                div()
                    .id("model-switcher-list")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w_full()
                    .max_h(px(240.0))
                    .overflow_y_scroll()
                    .children(rows),
            )
            .child(div().w_full().h(px(1.0)).bg(divider()))
            .child(manage_row)
            .into_any_element()
    }

    fn effective_draft_models(&self) -> Vec<String> {
        let mut models = self.editing_provider_models.clone();
        for pending in parse_model_id_input(&self.state(FieldId::ModelName).content) {
            if !models.iter().any(|existing| existing == &pending) {
                models.push(pending);
            }
        }
        models
    }

    fn model_provider_input(&self, clear_api_key: bool) -> ModelProviderInput {
        let models = self.effective_draft_models();
        let activate_model = self
            .editing_provider_active_model
            .clone()
            .filter(|name| models.iter().any(|model| model == name))
            .or_else(|| models.first().cloned());
        ModelProviderInput {
            id: self.editing_provider_id.clone(),
            name: self
                .state(FieldId::ModelProviderName)
                .content
                .trim()
                .to_string(),
            endpoint: self.state(FieldId::ModelBaseUrl).content.trim().to_string(),
            api_key: self.state(FieldId::ModelApiKey).content.trim().to_string(),
            clear_api_key,
            models,
            activate_model,
        }
    }

    fn test_provider_model_input(&self) -> TestProviderModelInput {
        let models = self.effective_draft_models();
        let model_name = self
            .editing_provider_active_model
            .clone()
            .filter(|name| models.iter().any(|model| model == name))
            .or_else(|| models.first().cloned())
            .unwrap_or_default();
        TestProviderModelInput {
            provider_id: self.editing_provider_id.clone(),
            endpoint: self.state(FieldId::ModelBaseUrl).content.trim().to_string(),
            model_name,
            api_key: self.state(FieldId::ModelApiKey).content.trim().to_string(),
            clear_api_key: false,
        }
    }

    fn fetch_models_input(&self) -> FetchModelsInput {
        FetchModelsInput {
            provider_id: self.editing_provider_id.clone(),
            endpoint: self.state(FieldId::ModelBaseUrl).content.trim().to_string(),
            api_key: self.state(FieldId::ModelApiKey).content.trim().to_string(),
            clear_api_key: false,
        }
    }

    fn mcp_settings_input(&self, clear_token: bool) -> McpSettingsInput {
        McpSettingsInput {
            enabled: self.mcp_enabled_input,
            server_name: self
                .state(FieldId::McpServerName)
                .content
                .trim()
                .to_string(),
            endpoint: self.state(FieldId::McpEndpoint).content.trim().to_string(),
            bearer_token: self.state(FieldId::McpToken).content.trim().to_string(),
            clear_token,
            allowed_tools: self.state(FieldId::McpAllowedTools).content.clone(),
        }
    }

    fn settings_field(
        &mut self,
        field: FieldId,
        label: &str,
        hint: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut column = div().flex().flex_col().gap(px(4.0)).w_full().child(
            div()
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child(label.to_string()),
        );
        if let Some(hint) = hint {
            column = column.child(
                div()
                    .text_size(px(10.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child(hint.to_string()),
            );
        }
        column
            .child(self.render_field(field, window, cx))
            .into_any_element()
    }

    fn action_button(
        id: &'static str,
        label: &str,
        enabled: bool,
        primary: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut MetisView, &mut Window, &mut Context<MetisView>) + 'static,
    ) -> AnyElement {
        let mut button = div()
            .id(id)
            .flex_none()
            .px(px(11.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(if primary && enabled {
                cta_bg()
            } else {
                border()
            })
            .bg(if primary && enabled {
                cta_bg()
            } else if enabled {
                surface_raised()
            } else {
                surface()
            })
            .text_size(px(12.0))
            .font_family(UI_FONT)
            .text_color(if primary && enabled {
                cta_fg()
            } else if enabled {
                text_primary()
            } else {
                text_muted()
            })
            .when(primary && enabled, |el| {
                el.hover(|style| style.bg(cta_bg_hover())).cursor_pointer()
            })
            .when(!primary && enabled, |el| {
                el.hover(|style| style.bg(surface_hover())).cursor_pointer()
            });
        if enabled {
            button = button.on_click(cx.listener(
                move |this,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    action(this, window, cx);
                },
            ));
        }
        button.child(label.to_string()).into_any_element()
    }

    fn format_elapsed(ms: u64) -> String {
        if ms >= 1000 {
            format!("{:.2} s", ms as f64 / 1000.0)
        } else {
            format!("{ms} ms")
        }
    }

    // ----- Independent translation card -----------------------------------

    fn render_translate_card_body(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = self.translation.running;
        let output = self.translation.output.clone();
        let error = self.translation.error.clone();
        let committed = self.translation.committed;
        let has_output = !output.trim().is_empty();
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child("独立翻译"),
                )
                .into_any_element(),
        );
        children.push(
            div()
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_muted())
                .child("不携带主会话历史、不调用 MCP 工具、不写入本地历史；只有点击“加入当前对话”才会写入当前会话。")
                .into_any_element(),
        );
        children.push(self.settings_field(
            FieldId::TranslateInput,
            "待翻译文本",
            Some("Ctrl+Enter 开始翻译 · Esc 关闭"),
            window,
            cx,
        ));

        let translate_button = if running {
            Self::action_button(
                "translate-stop",
                "停止",
                true,
                false,
                cx,
                |this, _window, cx| {
                    if !this.demo_mode {
                        let _ = this.runtime.cancel_translation();
                    }
                    this.translation.running = false;
                    cx.notify();
                },
            )
        } else {
            Self::action_button(
                "translate-start",
                "翻译",
                true,
                true,
                cx,
                |this, _window, cx| {
                    let source = this
                        .state(FieldId::TranslateInput)
                        .content
                        .trim()
                        .to_string();
                    if source.is_empty() {
                        this.translation.error = Some("请输入要翻译的文本".to_string());
                        cx.notify();
                        return;
                    }
                    let request_id = this.next_request_id();
                    match this.runtime.start_translation(request_id, source.clone()) {
                        Ok(()) => {
                            this.translation = TranslationUi {
                                id: None,
                                source,
                                output: String::new(),
                                running: true,
                                error: None,
                                committed: false,
                            };
                        }
                        Err(error) => {
                            this.translation.error = Some(error);
                            this.translation.running = false;
                        }
                    }
                    cx.notify();
                },
            )
        };
        let copy_button = Self::action_button(
            "translate-copy",
            "复制译文",
            has_output && !running,
            false,
            cx,
            |this, _window, cx| {
                let output = this.translation.output.clone();
                cx.write_to_clipboard(ClipboardItem::new_string(output));
                this.settings_info = Some("译文已复制".to_string());
                cx.notify();
            },
        );
        let clear_button = Self::action_button(
            "translate-clear",
            "清空",
            true,
            false,
            cx,
            |this, window, cx| {
                if this.translation.running && !this.demo_mode {
                    let _ = this.runtime.cancel_translation();
                }
                this.translation.reset();
                this.set_field_text(FieldId::TranslateInput, "");
                this.after_field_changed(FieldId::TranslateInput, window, cx);
            },
        );
        let commit_enabled = has_output && !running && !committed;
        let commit_button = Self::action_button(
            "translate-commit",
            "加入当前对话",
            commit_enabled,
            true,
            cx,
            |this, _window, cx| {
                let source = this.translation.source.clone();
                let output = this.translation.output.clone();
                let request_id = this.next_request_id();
                if let Err(error) = this.runtime.commit_translation(request_id, source, output) {
                    this.translation.error = Some(error);
                }
                cx.notify();
            },
        );
        children.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .child(translate_button)
                .child(copy_button)
                .child(clear_button)
                .child(div().flex_1())
                .child(commit_button)
                .into_any_element(),
        );

        if running && output.is_empty() {
            children.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .text_size(px(12.0))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .child("翻译中…")
                    .into_any_element(),
            );
        } else if has_output || error.is_some() {
            let mut output_box = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(surface())
                .border_1()
                .border_color(divider());
            if has_output {
                output_box = output_box.child(
                    div()
                        .w_full()
                        .text_size(px(13.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child(output),
                );
            }
            if let Some(error) = error {
                output_box = output_box.child(
                    div()
                        .w_full()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(danger())
                        .child(error),
                );
            }
            children.push(output_box.into_any_element());
        }
        if committed {
            children.push(
                div()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(accent())
                    .child("译文已加入当前对话")
                    .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .children(children)
            .into_any_element()
    }

    // ----- Unified settings card ------------------------------------------

    fn render_settings_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut tabs: Vec<AnyElement> = Vec::new();
        for tab in SettingsTab::ALL {
            let selected = self.settings_tab == tab;
            let listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.settings_tab = tab;
                    this.settings_error = None;
                    this.settings_info = None;
                    this.active_field = tab.active_field();
                    if !this.settings_dirty {
                        this.sync_settings_fields_from_snapshot();
                    }
                    if tab == SettingsTab::MemorySkills {
                        this.set_field_text(FieldId::MemoryFactInput, "");
                        this.refresh_memory_skills_state();
                    }
                    window.focus(&this.focus_handle);
                    cx.notify();
                },
            );
            tabs.push(
                div()
                    .id(SharedString::from(format!("settings-tab-{}", tab.label())))
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(4.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .when(selected, |el| {
                        el.bg(seg_active_bg())
                            .text_color(text_primary())
                            .shadow(shadow_float())
                    })
                    .when(!selected, |el| {
                        el.text_color(text_muted())
                            .hover(|style| style.text_color(text_secondary()))
                    })
                    .text_size(px(12.0))
                    .font_family(UI_FONT)
                    .cursor_pointer()
                    .on_click(listener)
                    .child(tab.label())
                    .into_any_element(),
            );
        }
        let close_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.close_temporary_card();
                window.focus(&this.focus_handle);
                cx.notify();
            },
        );
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w_full()
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font(ui_font_bold())
                            .text_color(text_primary())
                            .child("设置"),
                    )
                    .child(
                        div()
                            .id("settings-close")
                            .flex_none()
                            .size(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.0))
                            .hover(|style| style.bg(surface_hover()))
                            .cursor_pointer()
                            .tooltip(tooltip("关闭（Esc）"))
                            .on_click(close_listener)
                            .child(icons::render_hover_ui_icon(
                                icons::UiIcon::Close,
                                28.0,
                                13.0,
                                text_muted(),
                                text_primary(),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .w_full()
                    .p(px(3.0))
                    .rounded(px(10.0))
                    .bg(seg_bg())
                    .border_1()
                    .border_color(border())
                    .children(tabs),
            )
            .into_any_element()
    }

    fn render_general_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(
            div()
                .text_size(px(12.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child("主题外观")
                .into_any_element(),
        );
        children.push(appearance::render_theme_selector(
            self.settings.theme,
            cx,
            |this: &mut MetisView,
             pref: ThemePreference,
             window: &mut Window,
             cx: &mut Context<MetisView>| {
                this.set_theme_preference(pref, window, cx);
            },
        ));
        children.push(
            div()
                .pt(px(4.0))
                .text_size(px(12.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child("窗口行为")
                .into_any_element(),
        );
        let pinned = self.settings.pinned;
        let pin_control = div()
            .id("general-pin-toggle")
            .flex_none()
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .bg(if pinned {
                accent_soft()
            } else {
                surface_subtle()
            })
            .border_1()
            .border_color(if pinned { accent_border() } else { border() })
            .text_size(px(12.0))
            .font_family(UI_FONT)
            .text_color(if pinned {
                text_primary()
            } else {
                text_secondary()
            })
            .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
            .cursor_pointer()
            .on_click(cx.listener(
                |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                    let next = !this.settings.pinned;
                    this.set_pinned(next, cx);
                },
            ))
            .child(if pinned { "已固定" } else { "固定" })
            .into_any_element();
        children.push(appearance::preference_group([appearance::preference_row(
            "窗口置顶",
            Some("固定窗口：切换到其他应用或失去焦点时不自动隐藏"),
            pin_control,
            false,
        )]));
        children.push(
            div()
                .pt(px(4.0))
                .text_size(px(12.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child("全局呼出快捷键")
                .into_any_element(),
        );
        children.push(self.render_hotkey_settings(cx));
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .children(children)
            .into_any_element()
    }

    fn render_model_settings(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        let model = self.snapshot.model.clone();
        if self.model_ready() {
            let provider_suffix = if model.active_provider_name.trim().is_empty() {
                model.base_url.clone()
            } else {
                model.active_provider_name.clone()
            };
            children.push(
                div()
                    .w_full()
                    .truncate()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(accent())
                    .child(format!(
                        "当前生效：{} · {}",
                        model.model_name, provider_suffix
                    ))
                    .into_any_element(),
            );
        } else {
            children.push(
                div()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(warning())
                    .child("尚未完成模型配置：填写 Base URL、API Key 并添加至少一个模型后保存。")
                    .into_any_element(),
            );
        }

        // Provider switcher strip + "+ 新增" button.
        let mut provider_pills: Vec<AnyElement> = Vec::new();
        for (idx, provider) in model.providers.iter().enumerate() {
            let is_editing = !self.editing_provider_is_new
                && self
                    .editing_provider_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&provider.id));
            let is_active_provider = model
                .active_provider_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(&provider.id));
            let provider_id = provider.id.clone();
            let pill_label = if provider.models.len() > 1 {
                format!("{} · {}", provider.name, provider.models.len())
            } else {
                provider.name.clone()
            };
            provider_pills.push(
                div()
                    .id(SharedString::from(format!("model-provider-pill-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(9.0))
                    .py(px(4.5))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(if is_editing {
                        accent_border()
                    } else {
                        border()
                    })
                    .bg(if is_editing {
                        accent_soft()
                    } else {
                        surface_raised()
                    })
                    .text_size(px(11.5))
                    .font_family(UI_FONT)
                    .text_color(if is_editing { accent() } else { text_primary() })
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                        this.load_provider_into_editor(&provider_id);
                        window.focus(&this.focus_handle);
                        cx.notify();
                    }))
                    .when(is_active_provider, |el| {
                        el.child(div().size(px(5.5)).rounded_full().bg(success()))
                    })
                    .child(pill_label)
                    .into_any_element(),
            );
        }
        let is_creating_new = self.editing_provider_is_new || model.providers.is_empty();
        provider_pills.push(
            div()
                .id("model-provider-add")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(4.5))
                .rounded(px(7.0))
                .border_1()
                .border_color(if is_creating_new {
                    accent_border()
                } else {
                    border()
                })
                .bg(if is_creating_new {
                    accent_soft()
                } else {
                    surface()
                })
                .text_size(px(11.5))
                .font_family(UI_FONT)
                .text_color(if is_creating_new {
                    accent()
                } else {
                    text_secondary()
                })
                .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
                .cursor_pointer()
                .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                    this.start_new_provider_editor();
                    window.focus(&this.focus_handle);
                    cx.notify();
                }))
                .child(icons::render_ui_icon(
                    icons::UiIcon::Plus,
                    11.0,
                    11.0,
                    if is_creating_new {
                        accent()
                    } else {
                        text_secondary()
                    },
                ))
                .child("新增服务商")
                .into_any_element(),
        );
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child("服务商（每个服务商独立保存 Base URL 与 API Key）"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .w_full()
                        .children(provider_pills),
                )
                .into_any_element(),
        );

        children.push(self.settings_field(
            FieldId::ModelProviderName,
            "服务商名称",
            None,
            window,
            cx,
        ));
        children.push(self.settings_field(
            FieldId::ModelBaseUrl,
            "Base URL（OpenAI 兼容接口地址）",
            None,
            window,
            cx,
        ));

        let edited_provider = self.editing_provider_id.as_deref().and_then(|id| {
            model
                .providers
                .iter()
                .find(|provider| provider.id.eq_ignore_ascii_case(id))
        });
        let edited_has_key = edited_provider.is_some_and(|provider| provider.has_api_key);
        let api_key_input = self.render_field(FieldId::ModelApiKey, window, cx);
        let mut api_key_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .child(
                div()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .child(if edited_has_key {
                        "API Key（已保存，留空保持不变）"
                    } else {
                        "API Key（掩码显示，存入系统凭据管理器）"
                    }),
            );
        if edited_has_key {
            let clear_provider_id = self.editing_provider_id.clone();
            api_key_header = api_key_header.child(
                div()
                    .id("model-clear-key")
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(border())
                    .bg(surface_raised())
                    .text_size(px(10.5))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .hover(|style| style.bg(surface_hover()).text_color(text_primary()))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                        let result = if let Some(id) = clear_provider_id.clone() {
                            this.runtime.clear_provider_key(id)
                        } else {
                            this.runtime.clear_model_key()
                        };
                        if let Err(error) = result {
                            this.settings_error = Some(error);
                            this.settings_info = None;
                        }
                        cx.notify();
                    }))
                    .child("清除密钥"),
            );
        }
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .child(api_key_header)
                .child(api_key_input)
                .into_any_element(),
        );

        // Models section under the current provider: header + fetch button + manual add + model rows.
        let fetching = self.remote_models_fetching;
        let fetch_button = Self::action_button(
            "model-fetch-remote",
            if fetching {
                "拉取中…"
            } else {
                "拉取列表"
            },
            !fetching,
            false,
            cx,
            |this, _window, cx| {
                let input = this.fetch_models_input();
                this.remote_models_result = None;
                this.settings_error = None;
                this.remote_models_fetching = true;
                if let Err(error) = this.runtime.fetch_provider_models(input) {
                    this.remote_models_fetching = false;
                    this.settings_error = Some(error);
                }
                cx.notify();
            },
        );
        let add_model_input = self.render_field(FieldId::ModelName, window, cx);
        let add_model_button = Self::action_button(
            "model-add-item",
            "添加",
            true,
            false,
            cx,
            |this, window, cx| {
                this.add_draft_models_from_input(window, cx);
                window.focus(&this.focus_handle);
                cx.notify();
            },
        );

        let draft_models = self.editing_provider_models.clone();
        let active_provider_matches = self
            .editing_provider_id
            .as_deref()
            .zip(model.active_provider_id.as_deref())
            .is_some_and(|(editing, active)| editing.eq_ignore_ascii_case(active));
        let mut model_rows: Vec<AnyElement> = Vec::new();
        if draft_models.is_empty() {
            model_rows.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("尚未添加模型：可在上方输入模型 ID 或点击「拉取列表」选择。")
                    .into_any_element(),
            );
        } else {
            for (idx, model_id) in draft_models.iter().enumerate() {
                let is_active_live = active_provider_matches
                    && model.model_name == *model_id
                    && !self.settings_dirty;
                let is_selected_draft = self
                    .editing_provider_active_model
                    .as_deref()
                    .is_some_and(|selected| selected == model_id);
                let select_model_id = model_id.clone();
                let remove_model_id = model_id.clone();
                let provider_id_for_switch = self.editing_provider_id.clone();
                let saved_contains_model = edited_provider.is_some_and(|provider| {
                    provider.models.iter().any(|existing| existing == model_id)
                });
                let row = div()
                    .id(SharedString::from(format!("provider-model-row-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .w_full()
                    .px(px(8.0))
                    .py(px(5.5))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(if is_active_live || is_selected_draft {
                        accent_border()
                    } else {
                        divider()
                    })
                    .bg(if is_active_live || is_selected_draft {
                        accent_soft()
                    } else {
                        surface()
                    })
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                        this.editing_provider_active_model = Some(select_model_id.clone());
                        if !this.settings_dirty
                            && saved_contains_model
                            && let Some(pid) = provider_id_for_switch.clone()
                        {
                            this.select_model(pid, select_model_id.clone(), window, cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(div().flex_none().w(px(13.0)).flex().items_center().child(
                                if is_active_live || is_selected_draft {
                                    icons::render_ui_icon(
                                        icons::UiIcon::Check,
                                        11.5,
                                        10.5,
                                        accent(),
                                    )
                                } else {
                                    div().into_any_element()
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(12.0))
                                    .font_family(MONO_FONT)
                                    .text_color(if is_active_live || is_selected_draft {
                                        accent()
                                    } else {
                                        text_primary()
                                    })
                                    .child(model_id.clone()),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .when(is_active_live, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_family(UI_FONT)
                                        .text_color(accent())
                                        .child("当前"),
                                )
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!("provider-model-remove-{idx}")))
                                    .size(px(20.0))
                                    .rounded(px(5.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|style| style.bg(warning_bg()))
                                    .cursor_pointer()
                                    .tooltip(tooltip("移除该模型"))
                                    .on_click(cx.listener(
                                        move |this, _event: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            this.remove_draft_model(&remove_model_id);
                                            cx.notify();
                                        },
                                    ))
                                    .child(icons::render_ui_icon(
                                        icons::UiIcon::Close,
                                        10.0,
                                        10.0,
                                        text_muted(),
                                    )),
                            ),
                    );
                model_rows.push(row.into_any_element());
            }
        }

        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .w_full()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_family(UI_FONT)
                                .text_color(text_secondary())
                                .child(format!(
                                    "旗下模型（{}）· 点击可切换默认模型",
                                    draft_models.len()
                                )),
                        )
                        .child(fetch_button),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .w_full()
                        .child(div().flex_1().min_w(px(0.0)).child(add_model_input))
                        .child(add_model_button),
                )
                .child(
                    div()
                        .id("provider-models-scroll")
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .w_full()
                        .max_h(px(140.0))
                        .overflow_y_scroll()
                        .children(model_rows),
                )
                .into_any_element(),
        );

        // Remote `/models` fetch result drawer (if requested).
        if let Some(fetched) = self.remote_models_result.clone() {
            if fetched.ok {
                let filter_query = self
                    .state(FieldId::ModelRemoteFilter)
                    .content
                    .trim()
                    .to_lowercase();
                let filtered: Vec<String> = fetched
                    .models
                    .iter()
                    .filter(|id| {
                        filter_query.is_empty() || id.to_lowercase().contains(&filter_query)
                    })
                    .cloned()
                    .collect();
                let total_matched = filtered.len();
                let mut remote_rows: Vec<AnyElement> = Vec::new();
                for (idx, model_id) in filtered
                    .into_iter()
                    .take(REMOTE_MODELS_VISIBLE_LIMIT)
                    .enumerate()
                {
                    let added = self
                        .editing_provider_models
                        .iter()
                        .any(|existing| existing == &model_id);
                    let toggle_id = model_id.clone();
                    remote_rows.push(
                        div()
                            .id(SharedString::from(format!("remote-model-item-{idx}")))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .w_full()
                            .px(px(7.0))
                            .py(px(4.5))
                            .rounded(px(6.0))
                            .when(added, |el| el.bg(accent_soft()))
                            .hover(|style| style.bg(surface_hover()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                                this.toggle_remote_model(&toggle_id);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_family(MONO_FONT)
                                    .text_color(if added { accent() } else { text_primary() })
                                    .child(model_id),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.5))
                                    .font_family(UI_FONT)
                                    .text_color(if added { accent() } else { text_muted() })
                                    .child(if added { "已添加" } else { "+ 添加" }),
                            )
                            .into_any_element(),
                    );
                }
                if total_matched > REMOTE_MODELS_VISIBLE_LIMIT {
                    remote_rows.push(
                        div()
                            .px(px(7.0))
                            .py(px(4.0))
                            .text_size(px(10.5))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child(format!(
                                "还有 {} 个匹配项，输入关键词继续缩小范围",
                                total_matched - REMOTE_MODELS_VISIBLE_LIMIT
                            ))
                            .into_any_element(),
                    );
                } else if remote_rows.is_empty() {
                    remote_rows.push(
                        div()
                            .px(px(7.0))
                            .py(px(4.0))
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(text_muted())
                            .child("没有匹配的远端模型")
                            .into_any_element(),
                    );
                }
                let filter_input = self.render_field(FieldId::ModelRemoteFilter, window, cx);
                let close_drawer = Self::action_button(
                    "remote-models-close",
                    "收起",
                    true,
                    false,
                    cx,
                    |this, _window, cx| {
                        this.remote_models_result = None;
                        this.set_field_text(FieldId::ModelRemoteFilter, "");
                        cx.notify();
                    },
                );
                children.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .w_full()
                        .p(px(8.0))
                        .rounded(px(8.0))
                        .bg(surface())
                        .border_1()
                        .border_color(border())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .w_full()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_family(UI_FONT)
                                        .text_color(accent())
                                        .child(format!(
                                            "远端可用模型（{}）· 点击加入或移除",
                                            fetched.models.len()
                                        )),
                                )
                                .child(close_drawer),
                        )
                        .child(filter_input)
                        .child(
                            div()
                                .id("remote-models-scroll")
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .w_full()
                                .max_h(px(140.0))
                                .overflow_y_scroll()
                                .children(remote_rows),
                        )
                        .into_any_element(),
                );
            } else {
                children.push(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(warning_bg())
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(warning())
                        .child(fetched.message)
                        .into_any_element(),
                );
            }
        }

        if self.model_test_running {
            children.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .child("正在测试模型连接…")
                    .into_any_element(),
            );
        }
        if let Some(result) = self.model_test_result.clone() {
            let (bg_color, text_color, text) = if result.ok {
                (
                    accent_soft(),
                    accent(),
                    format!(
                        "连接成功 · 耗时 {}",
                        Self::format_elapsed(result.elapsed_ms)
                    ),
                )
            } else {
                let kind = result.kind.map(connection_kind_label).unwrap_or("连接失败");
                let status = result
                    .http_status
                    .map(|code| format!(" HTTP {code}"))
                    .unwrap_or_default();
                (
                    warning_bg(),
                    danger(),
                    format!(
                        "连接失败（{kind}{status}） · 耗时 {}：{}",
                        Self::format_elapsed(result.elapsed_ms),
                        result.message
                    ),
                )
            };
            children.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(bg_color)
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_color)
                    .child(text)
                    .into_any_element(),
            );
        }

        let test_running = self.model_test_running;
        let test_button = Self::action_button(
            "model-test",
            if test_running {
                "测试中…"
            } else {
                "测试连接"
            },
            !test_running,
            false,
            cx,
            |this, _window, cx| {
                let input = this.test_provider_model_input();
                this.model_test_result = None;
                this.settings_error = None;
                this.model_test_running = true;
                if let Err(error) = this.runtime.test_provider_model(input) {
                    this.model_test_running = false;
                    this.settings_error = Some(error);
                }
                cx.notify();
            },
        );
        let save_button = Self::action_button(
            "model-save",
            "保存",
            true,
            true,
            cx,
            |this, window, cx| {
                this.add_draft_models_from_input(window, cx);
                let input = this.model_provider_input(false);
                if let Err(error) = this.runtime.save_model_provider(input) {
                    this.settings_error = Some(error);
                    this.settings_info = None;
                }
                cx.notify();
            },
        );
        let mut footer = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .pt(px(8.0))
            .border_t_1()
            .border_color(divider())
            .child(test_button);
        if let Some(delete_id) = self.editing_provider_id.clone()
            && edited_provider.is_some()
        {
            let delete_button = Self::action_button(
                "model-delete-provider",
                "删除服务商",
                true,
                false,
                cx,
                move |this, _window, cx| {
                    if let Err(error) = this.runtime.delete_model_provider(delete_id.clone()) {
                        this.settings_error = Some(error);
                        this.settings_info = None;
                    }
                    cx.notify();
                },
            );
            footer = footer.child(delete_button);
        }
        footer = footer.child(div().flex_1()).child(save_button);

        let body_max_h = (f32::from(window.viewport_size().height) - 270.0).max(200.0);
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(
                div()
                    .id("model-settings-body-scroll")
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .w_full()
                    .max_h(px(body_max_h))
                    .overflow_y_scroll()
                    .pr(px(2.0))
                    .children(children),
            )
            .child(footer)
            .into_any_element()
    }

    fn render_mcp_settings(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        let mcp = self.snapshot.mcp.clone();
        let enabled = self.mcp_enabled_input;
        let toggle_listener = cx.listener(
            |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                this.mcp_enabled_input = !this.mcp_enabled_input;
                this.settings_dirty = true;
                this.settings_error = None;
                this.settings_info = None;
                cx.notify();
            },
        );
        children.push(
            div()
                .id("mcp-enabled-toggle")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .bg(surface())
                .border_1()
                .border_color(divider())
                .hover(|style| style.bg(surface_hover()))
                .cursor_pointer()
                .on_click(toggle_listener)
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child("启用 MCP 服务"),
                )
                .child(
                    div()
                        .flex_none()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded(px(6.0))
                        .bg(if enabled {
                            accent_soft()
                        } else {
                            surface_raised()
                        })
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(if enabled { accent() } else { text_muted() })
                        .child(if enabled { "已启用" } else { "已禁用" }),
                )
                .into_any_element(),
        );

        children.push(self.settings_field(
            FieldId::McpServerName,
            "服务器名",
            Some("默认 magpie；凭据目标为 metis/mcp/<服务器名>/token"),
            window,
            cx,
        ));
        children.push(self.settings_field(
            FieldId::McpEndpoint,
            "HTTP Endpoint URL",
            Some("例如 http://127.0.0.1:8787/mcp 或远程 Streamable HTTP MCP 地址"),
            window,
            cx,
        ));
        children.push(self.settings_field(
            FieldId::McpToken,
            "Bearer Token（可选）",
            Some("掩码显示（••••）；已保存时留空保持不变"),
            window,
            cx,
        ));
        if mcp.has_token {
            let clear_button = Self::action_button(
                "mcp-clear-token",
                "清除密钥",
                true,
                false,
                cx,
                |this, _window, cx| {
                    if let Err(error) = this.runtime.clear_mcp_token() {
                        this.settings_error = Some(error);
                        this.settings_info = None;
                    }
                    cx.notify();
                },
            );
            children.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w_full()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(UI_FONT)
                            .text_color(accent())
                            .child("已保存（留空保持不变）"),
                    )
                    .child(clear_button)
                    .into_any_element(),
            );
        }
        children.push(self.settings_field(
            FieldId::McpAllowedTools,
            "白名单工具",
            Some("默认 web_search, web_fetch；以逗号或换行分隔"),
            window,
            cx,
        ));

        let status = mcp.status.clone();
        let mut status_lines = vec![format!("当前状态：{}", status.label())];
        match &status {
            McpStateView::Connected {
                allowed_tools,
                advertised_count,
                missing_whitelist,
                ..
            } => {
                status_lines.push(format!(
                    "可用工具（{}/{}）：{}",
                    allowed_tools.len(),
                    advertised_count,
                    if allowed_tools.is_empty() {
                        "无".to_string()
                    } else {
                        allowed_tools.join(", ")
                    }
                ));
                if !missing_whitelist.is_empty() {
                    status_lines.push(format!("白名单缺失：{}", missing_whitelist.join(", ")));
                }
            }
            McpStateView::Degraded {
                reason,
                allowed_tools,
                missing_whitelist,
            } => {
                status_lines.push(format!("降级原因：{reason}"));
                if !allowed_tools.is_empty() {
                    status_lines.push(format!("仍可用工具：{}", allowed_tools.join(", ")));
                }
                if !missing_whitelist.is_empty() {
                    status_lines.push(format!("白名单缺失：{}", missing_whitelist.join(", ")));
                }
            }
            McpStateView::NotConfigured => {
                status_lines.push("未配置 MCP 不影响普通聊天与独立翻译。".to_string());
            }
            McpStateView::Disconnected | McpStateView::Connecting => {
                status_lines.push(
                    "MCP 未连接时普通聊天与独立翻译仍可用；联网搜索会提示先完成配置。".to_string(),
                );
            }
        }
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(surface())
                .border_1()
                .border_color(divider())
                .children(status_lines.into_iter().map(|line| {
                    div()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child(line)
                        .into_any_element()
                }))
                .into_any_element(),
        );

        let test_running = self.mcp_test_running;
        let test_button = Self::action_button(
            "mcp-test",
            if test_running {
                "连接中…"
            } else {
                "测试连接 / 刷新工具"
            },
            !test_running,
            false,
            cx,
            |this, _window, cx| {
                let input = this.mcp_settings_input(false);
                this.mcp_test_result = None;
                this.settings_error = None;
                this.mcp_test_running = true;
                if let Err(error) = this.runtime.test_mcp_settings(input) {
                    this.mcp_test_running = false;
                    this.settings_error = Some(error);
                }
                cx.notify();
            },
        );
        let save_button =
            Self::action_button("mcp-save", "保存", true, true, cx, |this, _window, cx| {
                let input = this.mcp_settings_input(false);
                if let Err(error) = this.runtime.save_mcp_settings(input) {
                    this.settings_error = Some(error);
                    this.settings_info = None;
                }
                cx.notify();
            });
        children.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .child(test_button)
                .child(div().flex_1())
                .child(save_button)
                .into_any_element(),
        );

        if self.mcp_test_running {
            children.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .child("正在连接 MCP 并刷新工具目录…")
                    .into_any_element(),
            );
        }
        if let Some(report) = self.mcp_test_result.clone() {
            let (bg_color, text_color) = if report.ok {
                (accent_soft(), accent())
            } else {
                (warning_bg(), danger())
            };
            let text = format!(
                "{} · {} · 耗时 {} · {}",
                report.message,
                report.state.label(),
                Self::format_elapsed(report.elapsed_ms),
                report.server_name
            );
            children.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(bg_color)
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_color)
                    .child(text)
                    .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .children(children)
            .into_any_element()
    }

    fn render_hotkey_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
                .w_full()
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(text_muted())
                        .child("全局唤起快捷键（写入统一配置 config.toml）"),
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
                .text_size(px(11.0))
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
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    if let Some(config) = config {
                        let result = this.apply_hotkey_config(config, cx);
                        this.hotkey_capture_error = result.warning();
                        if this.hotkey_capture_error.is_none() {
                            this.settings_error = None;
                            this.settings_info = Some("快捷键已保存".to_string());
                        } else {
                            this.settings_info = None;
                        }
                        cx.notify();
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
                    .w_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .bg(if is_active { accent_soft() } else { surface() })
                    .border_1()
                    .border_color(if is_active {
                        accent_border()
                    } else {
                        divider()
                    })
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
                            .bg(if is_active {
                                accent_soft()
                            } else {
                                surface_raised()
                            })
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
            |this: &mut MetisView,
             _event: &ClickEvent,
             window: &mut Window,
             cx: &mut Context<MetisView>| {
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
                .w_full()
                .child(
                    div()
                        .text_size(px(11.0))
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
                        .border_color(if self.hotkey_capture { accent_border() } else { divider() })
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
                        .text_size(px(10.0))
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
            .w_full()
            .children(children)
            .into_any_element()
    }

    fn render_memory_skills_settings(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let add_fact_input = self.render_field(FieldId::MemoryFactInput, window, cx);
        let snapshot = self.snapshot.memory_skills.clone();
        let info = self.settings_info.clone();
        let error = self.settings_error.clone();
        let weak = cx.entity().downgrade();
        let on_action: ActionCallback = Arc::new(move |action, window, app_cx| {
            let _ = weak.update(app_cx, |this, view_cx| {
                this.handle_memory_skills_action(action, window, view_cx);
            });
        });
        memory_skills::render_memory_skills_panel(
            &snapshot,
            add_fact_input,
            info.as_deref(),
            error.as_deref(),
            on_action,
        )
    }

    fn handle_memory_skills_action(
        &mut self,
        action: MemorySkillsAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            MemorySkillsAction::Refresh => {
                self.refresh_memory_skills_state();
                self.settings_error = None;
                self.settings_info = Some("已刷新记忆与技能".to_string());
                cx.notify();
            }
            MemorySkillsAction::AddFact => self.submit_memory_fact(window, cx),
            MemorySkillsAction::ForgetFact(target) => {
                if let Err(error) = self.runtime.forget_memory_fact(target) {
                    self.settings_info = None;
                    self.settings_error = Some(error);
                }
                cx.notify();
            }
            MemorySkillsAction::UndoLast => {
                if let Err(error) = self.runtime.undo_memory_change() {
                    self.settings_info = None;
                    self.settings_error = Some(error);
                }
                cx.notify();
            }
            MemorySkillsAction::OpenPath(path) => {
                if let Err(error) = self.runtime.open_local_asset_path(path) {
                    self.settings_info = None;
                    self.settings_error = Some(error);
                }
                cx.notify();
            }
            MemorySkillsAction::UseSkill(name) => {
                self.input.set_content(format!("/{} ", name));
                self.command_dismissed = false;
                self.command_selected = 0;
                self.close_temporary_card();
                self.active_field = FieldId::Composer;
                self.after_field_changed(FieldId::Composer, window, cx);
                window.focus(&self.focus_handle);
                cx.notify();
            }
        }
    }

    fn submit_memory_fact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self
            .state(FieldId::MemoryFactInput)
            .content
            .trim()
            .to_string();
        if content.is_empty() {
            self.settings_info = None;
            self.settings_error = Some("请输入要记住的内容".to_string());
            cx.notify();
            return;
        }
        if self.demo_mode {
            self.apply_memory_action_result(Err("演示模式未连接后台".to_string()), cx);
        } else if let Err(error) = self.runtime.add_memory_fact(content) {
            self.settings_info = None;
            self.settings_error = Some(error);
        }
        self.after_field_changed(FieldId::MemoryFactInput, window, cx);
    }

    fn apply_memory_action_result(
        &mut self,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(message) => {
                self.settings_error = None;
                self.settings_info = Some(message);
            }
            Err(error) => {
                self.settings_info = None;
                self.settings_error = Some(error);
            }
        }
        cx.notify();
    }

    fn render_settings_card_body(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(self.render_settings_tabs(cx));
        let is_memory_skills = self.settings_tab == SettingsTab::MemorySkills;
        if !is_memory_skills {
            if let Some(error) = self.settings_error.clone() {
                children.push(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(warning_bg())
                        .border_1()
                        .border_color(danger().opacity(0.4))
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(danger())
                        .child(error)
                        .into_any_element(),
                );
            }
            if let Some(info) = self.settings_info.clone() {
                children.push(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .bg(accent_soft())
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(accent())
                        .child(info)
                        .into_any_element(),
                );
            }
        }
        let content = match self.settings_tab {
            SettingsTab::General => self.render_general_settings(cx),
            SettingsTab::Model => self.render_model_settings(window, cx),
            SettingsTab::Mcp => self.render_mcp_settings(window, cx),
            SettingsTab::MemorySkills => self.render_memory_skills_settings(window, cx),
        };
        if self.settings_tab == SettingsTab::Model {
            children.push(content);
        } else {
            let scroll_max_h = (f32::from(window.viewport_size().height) - 210.0).max(200.0);
            children.push(
                div()
                    .id("settings-tab-scroll")
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_h(px(scroll_max_h))
                    .overflow_y_scroll()
                    .pr(px(2.0))
                    .child(content)
                    .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .children(children)
            .into_any_element()
    }

    fn render_resume_card_body(&mut self, _window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let sessions = self.resume_sessions.clone();
        let mut rows: Vec<AnyElement> = Vec::new();
        if sessions.is_empty() {
            rows.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .text_size(px(12.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("暂无历史会话；发送第一条消息后会自动创建并保存。")
                    .into_any_element(),
            );
        }
        for session in &sessions {
            let owned = session.clone();
            let listener = cx.listener(
                move |this: &mut MetisView,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    this.resume_session(&owned, window, cx);
                    window.focus(&this.focus_handle);
                    cx.notify();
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
                            .w_full()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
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
                            .w_full()
                            .truncate()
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
            .w_full()
            .child(
                div()
                    .text_size(px(15.0))
                    .font_family(UI_FONT)
                    .text_color(text_primary())
                    .child("恢复会话"),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_muted())
                    .child("来自本地 SQLite 的真实会话；也可在输入框键入 /resume 关键词 搜索。"),
            )
            .child(div().flex().flex_col().gap(px(2.0)).w_full().children(rows))
            .into_any_element()
    }

    fn render_tasks_card_body(&mut self, _window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(
            div()
                .text_size(px(15.0))
                .font_family(UI_FONT)
                .text_color(text_primary())
                .child("任务")
                .into_any_element(),
        );
        if let Some(current) = self.snapshot.current.as_ref() {
            if let Some(run) = current.active_run.as_ref() {
                let stop = Self::action_button(
                    "tasks-stop",
                    "停止",
                    true,
                    false,
                    cx,
                    |this, _window, cx| {
                        this.stop_active_run(cx);
                    },
                );
                children.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .bg(accent_soft())
                        .border_1()
                        .border_color(accent_border())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_family(UI_FONT)
                                        .text_color(accent())
                                        .child(format!(
                                            "当前会话运行中 · {}",
                                            status_label(Some(run.status))
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_family(MONO_FONT)
                                        .text_color(text_muted())
                                        .truncate()
                                        .child(run.id.clone()),
                                ),
                        )
                        .child(stop)
                        .into_any_element(),
                );
            }
            if !current.queue.is_empty() {
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .border_1()
                    .border_color(divider())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(text_secondary())
                            .child(format!(
                                "待发送队列：{} 条{}",
                                current.queue.len(),
                                if current.queue_paused {
                                    " · 已暂停"
                                } else {
                                    ""
                                }
                            )),
                    );
                if current.queue_paused {
                    let resume = Self::action_button(
                        "tasks-resume-queue",
                        "继续队列",
                        true,
                        false,
                        cx,
                        |this, _window, cx| {
                            let session_id = this.session_id.clone();
                            if let Err(error) = this.runtime.resume_queue(session_id) {
                                this.set_notice(NoticeLevel::Error, error, None);
                            }
                            cx.notify();
                        },
                    );
                    row = row.child(resume);
                }
                children.push(row.into_any_element());
            }
        }
        let relevant: Vec<_> = self
            .snapshot
            .sessions
            .iter()
            .filter(|summary| {
                summary.queue_len > 0
                    || matches!(
                        summary.status,
                        Some(
                            RunStatus::Running | RunStatus::WaitingApproval | RunStatus::Unverified
                        )
                    )
            })
            .collect();
        if relevant.is_empty() {
            children.push(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(surface())
                    .text_size(px(12.0))
                    .font_family(UI_FONT)
                    .text_color(text_secondary())
                    .child("当前没有运行中的任务。")
                    .into_any_element(),
            );
        } else {
            let mut rows: Vec<AnyElement> = Vec::new();
            for summary in relevant {
                let resume = summary_to_resume(summary);
                let owned = resume.clone();
                let listener = cx.listener(
                    move |this: &mut MetisView,
                          _event: &ClickEvent,
                          window: &mut Window,
                          cx: &mut Context<MetisView>| {
                        this.resume_session(&owned, window, cx);
                        window.focus(&this.focus_handle);
                        cx.notify();
                    },
                );
                rows.push(
                    div()
                        .id(SharedString::from(format!("task-{}", summary.id)))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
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
                                .flex_col()
                                .gap(px(1.0))
                                .flex_1()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .w_full()
                                        .truncate()
                                        .text_size(px(12.0))
                                        .font_family(UI_FONT)
                                        .text_color(text_primary())
                                        .child(summary.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_family(UI_FONT)
                                        .text_color(text_muted())
                                        .child(format!(
                                            "{} · {} · 队列 {}",
                                            resume.updated_label, resume.status, summary.queue_len
                                        )),
                                ),
                        )
                        .into_any_element(),
                );
            }
            children.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w_full()
                    .children(rows)
                    .into_any_element(),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .children(children)
            .into_any_element()
    }

    fn render_temporary_card(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let card = self.temporary_card?;
        let body: AnyElement = match card {
            TemporaryCard::Translate => self.render_translate_card_body(window, cx),
            TemporaryCard::Settings => self.render_settings_card_body(window, cx),
            TemporaryCard::Resume => self.render_resume_card_body(window, cx),
            TemporaryCard::Tasks => self.render_tasks_card_body(window, cx),
        };
        let close_listener = cx.listener(
            |this, _event: &ClickEvent, window: &mut Window, cx: &mut Context<MetisView>| {
                this.close_temporary_card();
                window.focus(&this.focus_handle);
                cx.notify();
            },
        );
        let card_width = (f32::from(window.viewport_size().width) - 48.0).clamp(280.0, 420.0);
        let mut card_box = div()
            .id("temporary-card-box")
            .w(px(card_width))
            .max_h(px(
                (f32::from(window.viewport_size().height) - 96.0).max(240.0)
            ))
            .overflow_hidden()
            .rounded(px(14.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .p(px(16.0))
            .shadow(shadow_popup())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                |_event: &MouseDownEvent, _window: &mut Window, _cx: &mut App| {},
            )
            .child(div().flex().flex_col().gap(px(8.0)).child(body));

        if card != TemporaryCard::Settings {
            card_box = card_box.child(
                div().flex().flex_row().justify_end().child(
                    div()
                        .id("temporary-card-close")
                        .px(px(12.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .bg(surface_subtle())
                        .border_1()
                        .border_color(border())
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
        }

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
                .bg(backdrop_scrim())
                .child(card_box)
                .into_any_element(),
        )
    }

    fn render_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.notice.clone()?;
        let (bg_color, border_color, text_color) = match notice.level {
            NoticeLevel::Info => (surface_raised(), divider(), text_secondary()),
            NoticeLevel::Warning => (warning_bg(), warning().opacity(0.5), warning()),
            NoticeLevel::Error => (danger().opacity(0.16), danger().opacity(0.5), danger()),
        };
        let mut row = div()
            .id("notice-bar")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(bg_color)
            .border_1()
            .border_color(border_color)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(px(12.0))
                    .font_family(UI_FONT)
                    .text_color(text_color)
                    .child(notice.message.clone()),
            );
        if let Some(action) = notice.action.clone() {
            let label = match action {
                NoticeAction::OpenModelSettings => "配置模型",
                NoticeAction::OpenMcpSettings => "配置 MCP",
                NoticeAction::RetryLast => "重试",
                NoticeAction::ContinueQueue => "继续队列",
                NoticeAction::ChooseWorkspace => "选择工作区",
            };
            let listener = cx.listener(
                move |this,
                      _event: &ClickEvent,
                      window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    match action {
                        NoticeAction::OpenModelSettings => {
                            this.open_settings_tab(SettingsTab::Model);
                            window.focus(&this.focus_handle);
                        }
                        NoticeAction::OpenMcpSettings => {
                            this.open_settings_tab(SettingsTab::Mcp);
                            window.focus(&this.focus_handle);
                        }
                        NoticeAction::RetryLast => {
                            let session_id = this.session_id.clone();
                            if let Err(error) = this.runtime.retry_last(session_id) {
                                this.set_notice(NoticeLevel::Error, error, None);
                            }
                        }
                        NoticeAction::ContinueQueue => {
                            let session_id = this.session_id.clone();
                            if let Err(error) = this.runtime.resume_queue(session_id) {
                                this.set_notice(NoticeLevel::Error, error, None);
                            }
                        }
                        NoticeAction::ChooseWorkspace => {
                            this.more_menu_open = false;
                            this.open_workspace_menu();
                            window.focus(&this.focus_handle);
                        }
                    }
                    cx.notify();
                },
            );
            row = row.child(
                div()
                    .id("notice-action")
                    .flex_none()
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(bg_color)
                    .border_1()
                    .border_color(border_color)
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_color)
                    .hover(|style| style.opacity(0.85))
                    .cursor_pointer()
                    .on_click(listener)
                    .child(label),
            );
        }
        let dismiss_listener = cx.listener(
            |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                this.notice = None;
                cx.notify();
            },
        );
        row = row.child(
            div()
                .id("notice-dismiss")
                .flex_none()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(5.0))
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_color)
                .hover(|style| style.opacity(0.7))
                .cursor_pointer()
                .on_click(dismiss_listener)
                .child("关闭"),
        );
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(6.0))
                .child(row)
                .into_any_element(),
        )
    }

    fn render_approval_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let approval = self.current_session()?.pending_approval.clone()?;
        let session_id = self.session_id.clone();
        let tool_call_id = approval.tool_call_id.clone();
        let allow_listener = {
            let session_id = session_id.clone();
            let tool_call_id = tool_call_id.clone();
            cx.listener(
                move |this,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<MetisView>| {
                    if let Err(error) = this.runtime.resolve_approval(
                        session_id.clone(),
                        tool_call_id.clone(),
                        true,
                    ) {
                        this.set_notice(NoticeLevel::Error, error, None);
                    }
                    cx.notify();
                },
            )
        };
        let reject_listener = cx.listener(
            move |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                if let Err(error) =
                    this.runtime
                        .resolve_approval(session_id.clone(), tool_call_id.clone(), false)
                {
                    this.set_notice(NoticeLevel::Error, error, None);
                }
                cx.notify();
            },
        );
        let full_access_listener = cx.listener(
            |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                this.access_mode_toggle.switch_to_full_access();
                this.set_access_mode(AccessMode::FullAccess, cx);
                if this.demo_mode
                    && let Some(current) = this.snapshot.current.as_mut()
                {
                    current.pending_approval = None;
                }
                cx.notify();
            },
        );
        let summary_lines: Vec<AnyElement> = approval
            .summary
            .lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
            .map(|(index, line)| {
                let trimmed = line.trim();
                let is_meta = trimmed.starts_with("工作目录")
                    || trimmed.starts_with("工具：")
                    || trimmed.starts_with("目标：");
                let is_command = !is_meta && index > 0;
                div()
                    .text_size(px(12.0))
                    .font_family(if is_command { MONO_FONT } else { UI_FONT })
                    .text_color(if index == 0 {
                        text_secondary()
                    } else {
                        text_primary()
                    })
                    .child(line.to_string())
                    .into_any_element()
            })
            .collect();
        let tool_label = if approval.tool_name.trim().is_empty() {
            approval.display_name()
        } else {
            approval.tool_name.clone()
        };
        let card = div()
            .id("approval-bar")
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .px(px(14.0))
            .py(px(12.0))
            .rounded(px(14.0))
            .bg(popup_bg())
            .border_1()
            .border_color(access_full_border().opacity(0.85))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_none()
                            .size(px(7.0))
                            .rounded_full()
                            .bg(access_full_text()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(13.0))
                            .font_family(UI_FONT)
                            .text_color(access_full_text())
                            .child(format!("越界操作确认 · {tool_label}")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .w_full()
                    .children(summary_lines),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("approval-reject")
                            .flex_none()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(surface_raised())
                            .border_1()
                            .border_color(divider())
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .hover(|style| style.bg(surface_hover()))
                            .cursor_pointer()
                            .on_click(reject_listener)
                            .child("拒绝"),
                    )
                    .child(
                        div()
                            .id("approval-allow")
                            .flex_none()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(cta_bg())
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(cta_fg())
                            .hover(|style| style.bg(cta_bg_hover()))
                            .cursor_pointer()
                            .on_click(allow_listener)
                            .child("允许本次"),
                    )
                    .child(
                        div()
                            .id("approval-full-access")
                            .flex_none()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(access_full_bg())
                            .border_1()
                            .border_color(access_full_border())
                            .text_size(px(12.0))
                            .font_family(UI_FONT)
                            .text_color(access_full_text())
                            .hover(|style| style.opacity(0.88))
                            .cursor_pointer()
                            .on_click(full_access_listener)
                            .child("切到完全访问"),
                    ),
            );
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(6.0))
                .child(card)
                .into_any_element(),
        )
    }

    fn render_failure_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.demo_mode {
            return None;
        }
        let current = self.current_session()?;
        let step = current.failure_step.clone();
        let reason = current.failure_reason.clone();
        let has_queue = !current.queue.is_empty();
        let paused_with_queue = current.queue_paused && has_queue;
        if step.is_none() && reason.is_none() && !paused_with_queue {
            return None;
        }
        let retryable = current.retryable;
        let mut text = match (step.as_deref(), reason.as_deref()) {
            (Some(step), Some(reason)) => format!("上次运行未完成（{step}）：{reason}"),
            (None, Some(reason)) => format!("上次运行未完成：{reason}"),
            _ => "会话队列已暂停".to_string(),
        };
        if paused_with_queue {
            text.push_str(&format!(" · 队列已暂停（{} 条）", current.queue.len()));
        }
        let mut row = div()
            .id("failure-bar")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(warning_bg())
            .border_1()
            .border_color(warning().opacity(0.5))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .text_size(px(12.0))
                    .font_family(UI_FONT)
                    .text_color(warning())
                    .child(text),
            );
        if retryable {
            let listener = cx.listener(
                |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                    let session_id = this.session_id.clone();
                    if let Err(error) = this.runtime.retry_last(session_id) {
                        this.set_notice(NoticeLevel::Error, error, None);
                    }
                    cx.notify();
                },
            );
            row = row.child(
                div()
                    .id("failure-retry")
                    .flex_none()
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(surface_raised())
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_primary())
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(listener)
                    .child("重试"),
            );
        }
        if paused_with_queue {
            let listener = cx.listener(
                |this, _event: &ClickEvent, _window: &mut Window, cx: &mut Context<MetisView>| {
                    let session_id = this.session_id.clone();
                    if let Err(error) = this.runtime.resume_queue(session_id) {
                        this.set_notice(NoticeLevel::Error, error, None);
                    }
                    cx.notify();
                },
            );
            row = row.child(
                div()
                    .id("failure-resume-queue")
                    .flex_none()
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(6.0))
                    .bg(surface_raised())
                    .text_size(px(11.0))
                    .font_family(UI_FONT)
                    .text_color(text_primary())
                    .hover(|style| style.bg(surface_hover()))
                    .cursor_pointer()
                    .on_click(listener)
                    .child("继续队列"),
            );
        }
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .w_full()
                .px(px(OUTER_PADDING))
                .pb(px(6.0))
                .child(row)
                .into_any_element(),
        )
    }

    fn active_input(&self) -> Option<(FieldId, &InputState)> {
        let field = self.active_field;
        if !self.field_accepts_input(field) {
            return None;
        }
        Some((field, self.state(field)))
    }

    fn active_input_mut(&mut self) -> Option<(FieldId, &mut InputState)> {
        let field = self.active_field;
        if !self.field_accepts_input(field) {
            return None;
        }
        Some((field, self.state_mut(field)))
    }

    fn render_overlays(
        &mut self,
        window: &Window,
        composer_height: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut overlays: Vec<AnyElement> = Vec::new();
        if self.confirm_clear_history {
            let cancel_listener = cx.listener(
                |this,
                 _event: &MouseDownEvent,
                 _window: &mut Window,
                 cx: &mut Context<MetisView>| {
                    this.confirm_clear_history = false;
                    cx.notify();
                },
            );
            overlays.push(
                div()
                    .id("confirm-clear-backdrop")
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .right(px(0.0))
                    .bottom(px(0.0))
                    .bg(backdrop_scrim())
                    .occlude()
                    .on_mouse_down(MouseButton::Left, cancel_listener)
                    .into_any_element(),
            );
            let cancel_button = Self::action_button(
                "clear-history-cancel",
                "取消",
                true,
                false,
                cx,
                |this, _window, cx| {
                    this.confirm_clear_history = false;
                    cx.notify();
                },
            );
            let confirm_button = Self::action_button(
                "clear-history-confirm",
                "确认清除",
                true,
                true,
                cx,
                |this, _window, cx| {
                    if this.demo_mode {
                        this.messages.clear();
                        this.history_start = 0;
                        this.markdown_cache.clear();
                        this.message_actions.clear();
                        this.message_layout.borrow_mut().clear();
                        this.queue = QueueModel::new();
                        this.session_title = None;
                        this.is_new_session = true;
                        this.confirm_clear_history = false;
                        this.set_notice(NoticeLevel::Info, "已清除本地历史", None);
                    } else {
                        this.confirm_clear_history = false;
                        if let Err(error) = this.runtime.clear_history() {
                            this.set_notice(NoticeLevel::Error, error, None);
                        }
                    }
                    cx.notify();
                },
            );
            overlays.push(
                div()
                    .id("confirm-clear-dialog")
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .right(px(0.0))
                    .bottom(px(0.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(360.0))
                            .rounded(px(14.0))
                            .bg(popup_bg())
                            .border_1()
                            .border_color(popup_border())
                            .shadow(shadow_popup())
                            .p(px(16.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .occlude()
                            .on_mouse_down(
                                MouseButton::Left,
                                |_event: &MouseDownEvent, _window: &mut Window, _cx: &mut App| {},
                            )
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_primary())
                                    .child("清除本地历史"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_family(UI_FONT)
                                    .text_color(text_secondary())
                                    .child("将物理删除所有本地会话、消息、排队消息、工具记录与草稿（secure_delete + VACUUM），操作不可恢复。"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .justify_end()
                                    .gap(px(8.0))
                                    .child(cancel_button)
                                    .child(confirm_button),
                            ),
                    )
                    .into_any_element(),
            );
            return overlays;
        }
        if let Some(mut image_overlays) = self.render_image_preview_overlays(window, cx) {
            overlays.append(&mut image_overlays);
            return overlays;
        }
        let any_overlay = self.more_menu_open
            || self.plus_menu_open
            || self.model_menu_open
            || self.access_mode_toggle.menu_open()
            || self.workspace_menu_open
            || self.temporary_card.is_some();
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
                        this.close_composer_menus();
                        this.close_temporary_card();
                        cx.notify();
                    }),
                )
                .into_any_element();
            overlays.push(backdrop);
        }
        if self.workspace_menu_open {
            overlays.push(self.render_workspace_menu(
                composer_height,
                f32::from(window.viewport_size().width),
                cx,
            ));
        }
        if self.access_mode_toggle.menu_open() {
            overlays.push(self.render_access_menu(composer_height, cx));
        }
        if self.model_menu_open {
            overlays.push(self.render_model_menu(composer_height, cx));
        }
        if self.plus_menu_open {
            overlays.push(self.render_plus_menu(composer_height, cx));
        }
        if self.more_menu_open {
            overlays.push(self.render_more_menu(cx));
        }
        if let Some(card) = self.render_temporary_card(window, cx) {
            overlays.push(card);
        }
        overlays
    }
}

impl Focusable for MetisView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for MetisView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (_, state) = self.active_input()?;
        let content = state.content.as_str();
        let start = utf8_from_utf16(content, range_utf16.start);
        let end = utf8_from_utf16(content, range_utf16.end).max(start);
        let range = start..end;
        *adjusted_range =
            Some(utf16_from_utf8(content, range.start)..utf16_from_utf8(content, range.end));
        Some(content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (_, state) = self.active_input()?;
        Some(UTF16Selection {
            range: utf16_from_utf8(&state.content, state.selected_range.start)
                ..utf16_from_utf8(&state.content, state.selected_range.end),
            reversed: state.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let (_, state) = self.active_input()?;
        state.marked_range.as_ref().map(|range| {
            utf16_from_utf8(&state.content, range.start)..utf16_from_utf8(&state.content, range.end)
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, state)) = self.active_input_mut() {
            state.marked_range = None;
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((field, _)) = self.active_input() else {
            return;
        };
        let normalized = if field.is_single_line() {
            new_text.replace(['\r', '\n'], " ")
        } else {
            new_text.to_string()
        };
        let (content, marked_range, selected_range, was_composing) = {
            let state = self.state(field);
            (
                state.content.clone(),
                state.marked_range.clone(),
                state.selected_range.clone(),
                state.marked_range.is_some(),
            )
        };
        let range = match range_utf16 {
            Some(range) => {
                let start = utf8_from_utf16(&content, range.start);
                let end = utf8_from_utf16(&content, range.end).max(start);
                start..end
            }
            None => marked_range.unwrap_or(selected_range),
        };
        let start = crate::ui::text_layout::clamp_to_char_boundary(&content, range.start);
        let end = crate::ui::text_layout::clamp_to_char_boundary(&content, range.end).max(start);
        {
            let state = self.state_mut(field);
            state.replace_range(start..end, &normalized);
            if !normalized.is_empty() && was_composing {
                state.commit_guard.mark_committed(Instant::now());
            }
        }
        if field == FieldId::Composer && !normalized.is_empty() {
            self.command_dismissed = false;
            self.mark_first_char();
        }
        self.after_field_changed(field, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((field, _)) = self.active_input() else {
            return;
        };
        let normalized = if field.is_single_line() {
            new_text.replace(['\r', '\n'], " ")
        } else {
            new_text.to_string()
        };
        let (content, marked_range, selected_range) = {
            let state = self.state(field);
            (
                state.content.clone(),
                state.marked_range.clone(),
                state.selected_range.clone(),
            )
        };
        let range = match range_utf16 {
            Some(range) => {
                let start = utf8_from_utf16(&content, range.start);
                let end = utf8_from_utf16(&content, range.end).max(start);
                start..end
            }
            None => marked_range.unwrap_or(selected_range),
        };
        let start = crate::ui::text_layout::clamp_to_char_boundary(&content, range.start);
        let end = crate::ui::text_layout::clamp_to_char_boundary(&content, range.end).max(start);
        {
            let state = self.state_mut(field);
            let inserted = state.replace_range(start..end, &normalized);
            if normalized.is_empty() {
                state.marked_range = None;
                state.selected_range = inserted.start..inserted.start;
            } else {
                let new_len = normalized.len();
                let insert_start = inserted.end - new_len;
                state.marked_range = Some(insert_start..inserted.end);
                state.selected_range = match new_selected_range_utf16 {
                    Some(selected) => {
                        let selected_start = insert_start
                            + utf8_from_utf16(&normalized, selected.start.min(new_len));
                        let selected_end =
                            insert_start + utf8_from_utf16(&normalized, selected.end);
                        selected_start.min(selected_end)..selected_start.max(selected_end)
                    }
                    None => {
                        let cursor = insert_start + new_len;
                        cursor..cursor
                    }
                };
            }
            state.selection_reversed = false;
        }
        if field == FieldId::Composer && !normalized.is_empty() {
            self.command_dismissed = false;
            self.mark_first_char();
        }
        self.after_field_changed(field, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let field = self.active_field;
        if !self.field_accepts_input(field) {
            return None;
        }
        let layout = self.layout_for(field)?;
        let bounds = self
            .field_bounds
            .get(&field)
            .copied()
            .unwrap_or(element_bounds);
        let state = self.state(field);
        let masked = layout.masked;
        let content = &state.content;
        let start_byte = utf8_from_utf16(content, range_utf16.start);
        let end_byte = utf8_from_utf16(content, range_utf16.end).max(start_byte);
        let display_start = display_byte_for_content(content, start_byte, masked);
        let display_end = display_byte_for_content(content, end_byte, masked);
        let origin = point(bounds.left(), bounds.top() - state.scroll_offset);
        let start_point = layout
            .layout
            .point_for_byte(display_start)
            .unwrap_or_else(|| point(px(0.0), px(0.0)));
        let end_point = layout
            .layout
            .point_for_byte(display_end)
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
        let field = self.active_field;
        if !self.field_accepts_input(field) {
            return None;
        }
        let layout = self.layout_for(field)?;
        let bounds = self.field_bounds.get(&field).copied()?;
        let state = self.state(field);
        let local = bounds.localize(&point)?;
        let adjusted = gpui::point(local.x, local.y + state.scroll_offset);
        let display_byte = layout.layout.byte_for_point(adjusted);
        let content_byte = content_byte_for_display(&state.content, display_byte, layout.masked);
        Some(utf16_from_utf8(&state.content, content_byte))
    }
}

impl Render for MetisView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.stream_refresh.begin_render() && self.reading.should_auto_scroll() {
            self.scroll_handle.scroll_to_bottom();
        }
        theme::set_active_theme(self.resolved_theme);
        let viewport = window.viewport_size();
        let window_width = f32::from(viewport.width).max(1.0);
        let window_height = f32::from(viewport.height).max(1.0);
        let conv_width = (window_width - OUTER_PADDING * 2.0).max(80.0);
        self.prepare_layouts(window);
        let input_height = self
            .input_layout
            .as_ref()
            .map(|layout| f32::from(layout.visible_height))
            .unwrap_or(28.0);

        if self.command_menu_visible() {
            let len = self.slash_entries().len();
            if len > 0 && self.command_selected >= len {
                self.command_selected = len - 1;
            }
        }

        let show_welcome = should_show_welcome(&self.messages, self.is_new_session);
        let is_conversation = !self.messages.is_empty();
        let background = self.render_background(window_height, is_conversation);
        let brand_watermark = self.render_brand_watermark(!show_welcome);
        let top_bar = self.render_top_bar(window, cx);
        let main_content: AnyElement = if show_welcome {
            self.render_welcome(cx)
        } else {
            self.render_conversation(conv_width, window, cx)
        };
        let main_stage = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .flex()
            .flex_col()
            .child(brand_watermark)
            .child(main_content);
        let command_menu = self.render_command_menu(cx);
        let queue_panel = self.render_queue(cx);
        let tool_status = self.render_tool_status(cx);
        let notice = self.render_notice(cx);
        let failure_bar = self.render_failure_bar(cx);
        let approval_bar = self.render_approval_bar(cx);
        let composer = self.render_composer(window, cx);

        // Composer capsule height (top padding 12 + thumbnails + input + gap
        // 8 + controls row 30 + bottom padding 10) for anchoring upward popups.
        let thumb_count = self.composer_images.items.len();
        let thumbs_height = if thumb_count == 0 || self.editing_queue_id.is_some() {
            0.0
        } else {
            let per_row = (f32::from(self.composer_text_width(viewport.width)) / (THUMB_SIZE + 8.0))
                .floor()
                .max(1.0) as usize;
            let rows = thumb_count.div_ceil(per_row);
            rows as f32 * THUMB_SIZE + (rows.saturating_sub(1)) as f32 * 8.0 + 8.0
        };
        let composer_height = input_height + 12.0 + 8.0 + 30.0 + 10.0 + thumbs_height;

        let focus_handle = self.focus_handle.clone();

        let overlays = self.render_overlays(window, composer_height, cx);

        div()
            .id("metis-root")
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
            .child(main_stage)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .w_full()
                    .children(command_menu)
                    .children(queue_panel)
                    .children(tool_status)
                    .children(notice)
                    .children(failure_bar)
                    .children(approval_bar)
                    .child(composer),
            )
            .children(overlays)
    }
}

fn form_field_text_width(window_width: f32) -> Pixels {
    ((window_width - 48.0).clamp(280.0, 420.0) - 52.0)
        .max(120.0)
        .into()
}

fn connection_kind_label(kind: ConnectionErrorKind) -> &'static str {
    match kind {
        ConnectionErrorKind::InvalidConfig => "配置无效",
        ConnectionErrorKind::Network => "网络连接失败",
        ConnectionErrorKind::Timeout => "请求超时",
        ConnectionErrorKind::Auth => "鉴权失败（401）",
        ConnectionErrorKind::Forbidden => "无权限（403）",
        ConnectionErrorKind::NotFound => "模型或接口不存在（404）",
        ConnectionErrorKind::RateLimited => "请求受限（429）",
        ConnectionErrorKind::Server => "服务端错误",
        ConnectionErrorKind::HttpStatus => "HTTP 错误",
        ConnectionErrorKind::Cancelled => "已取消",
    }
}

fn tool_phase_label(phase: ToolPhase) -> &'static str {
    match phase {
        ToolPhase::NotDispatched => "未派发",
        ToolPhase::WaitingApproval => "等待确认",
        ToolPhase::Dispatched => "执行中",
        ToolPhase::Completed => "已完成",
        ToolPhase::Denied => "已拒绝",
        ToolPhase::Failed => "失败",
        ToolPhase::Unknown => "未知",
    }
}

fn status_label(status: Option<RunStatus>) -> String {
    match status {
        None => "空闲".to_string(),
        Some(RunStatus::Running) => "运行中".to_string(),
        Some(RunStatus::WaitingApproval) => "等待确认".to_string(),
        Some(RunStatus::Succeeded) => "已完成".to_string(),
        Some(RunStatus::Failed) => "失败".to_string(),
        Some(RunStatus::Cancelled) => "已取消".to_string(),
        Some(RunStatus::Unverified) => "未验证".to_string(),
    }
}

fn format_updated_label(time: &DateTime<Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%m-%d %H:%M")
        .to_string()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    let cleaned = text.replace(['\r', '\n'], " ");
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let mut result: String = trimmed.chars().take(limit).collect();
    result.push('…');
    result
}

/// Restore a failed submit without dropping text typed after pressing Enter.
/// If the user retyped identical or superset text, keep the current input;
/// otherwise put the original before the newer draft.
fn paint_image_contained(
    bounds: Bounds<Pixels>,
    image: &Arc<RenderImage>,
    image_width: u32,
    image_height: u32,
    window: &mut Window,
) {
    if image_width == 0 || image_height == 0 {
        return;
    }
    let box_width = f32::from(bounds.size.width);
    let box_height = f32::from(bounds.size.height);
    if box_width <= 0.0 || box_height <= 0.0 {
        return;
    }
    let scale = (box_width / image_width as f32).min(box_height / image_height as f32);
    let width = image_width as f32 * scale;
    let height = image_height as f32 * scale;
    let left = f32::from(bounds.origin.x) + (box_width - width) / 2.0;
    let top = f32::from(bounds.origin.y) + (box_height - height) / 2.0;
    let target = Bounds::from_corners(
        point(px(left), px(top)),
        point(px(left + width), px(top + height)),
    );
    let _ = window.paint_image(target, Corners::default(), image.clone(), 0, false);
}

/// Translate atomic token ranges in the raw composer text into byte ranges
/// relative to the `trim_start`ped submission text. Only tokens whose label
/// still matches the trimmed content are kept, so hand-typed lookalike text
/// is never associated with an image.
fn shifted_token_ranges(
    content: &str,
    raw: &str,
    tokens: &[input::AtomicToken],
) -> HashMap<String, Range<usize>> {
    let lead = raw.len() - raw.trim_start().len();
    let mut ranges: HashMap<String, Range<usize>> = HashMap::new();
    for token in tokens {
        let start = token.range.start.saturating_sub(lead);
        let end = token.range.end.saturating_sub(lead);
        if start < end
            && end <= content.len()
            && content.get(start..end) == Some(token.label.as_str())
        {
            ranges.insert(token.id.clone(), start..end);
        }
    }
    ranges
}

/// Restore composer text, validated atomic references and image thumbnails
/// from a persisted or failed draft. Images without a matching reference
/// (attachment-only sends) are kept as non-tokenized draft items.
fn restore_composer_draft_state(
    input: &mut InputState,
    images: &mut ComposerState,
    content: String,
    attachments: &[ImageAttachment],
    next_number: u32,
) {
    input.set_content(content);
    let mut tokens = Vec::new();
    for attachment in attachments {
        let Some(reference) = attachment.reference.as_ref() else {
            continue;
        };
        let label = attachment.label();
        if reference.start < reference.end
            && reference.end <= input.content.len()
            && input.content.is_char_boundary(reference.start)
            && input.content.is_char_boundary(reference.end)
            && input.content.get(reference.start..reference.end) == Some(label.as_str())
        {
            tokens.push(input::AtomicToken {
                id: attachment.id.clone(),
                label,
                range: reference.start..reference.end,
            });
        }
    }
    input.restore_tokens(tokens);
    images.restore(attachments, next_number);
    let token_ids: HashSet<String> = input
        .atomic_tokens
        .iter()
        .map(|token| token.id.clone())
        .collect();
    images.retain_tokens(&token_ids);
}

fn synthesize_image_only_content(attachments: &mut [ImageAttachment]) -> String {
    let mut content = String::new();
    for (index, attachment) in attachments.iter_mut().enumerate() {
        if index > 0 {
            content.push(' ');
        }
        let label = attachment.label();
        let start = content.len();
        content.push_str(&label);
        let end = content.len();
        attachment.reference = Some(ImageReference { start, end });
    }
    content
}

fn demo_attachment_image(width: u32, height: u32, base: [u8; 3]) -> (Vec<u8>, DecodedImage) {
    let mut rgba = image::RgbaImage::new(width, height);
    for (x, y, pixel) in rgba.enumerate_pixels_mut() {
        let shade = if (x / 24 + y / 24) % 2 == 0 {
            0u32
        } else {
            18u32
        };
        let r = (u32::from(base[0]) * x.max(1) / width.max(1)).min(255) as u8;
        let g = (u32::from(base[1]) * y.max(1) / height.max(1)).min(255) as u8;
        let b = (u32::from(base[2]).saturating_sub(shade)).min(255) as u8;
        *pixel = image::Rgba([r.max(shade.min(255) as u8), g, b, 255]);
    }
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(rgba.clone())
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("demo PNG encodes");
    let mut bgra = rgba.into_raw();
    for pixel in bgra.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    (
        bytes.clone(),
        DecodedImage {
            mime_type: "image/png".into(),
            width,
            height,
            bytes,
            preview_width: width,
            preview_height: height,
            preview_bgra: bgra,
        },
    )
}

fn merged_failed_submit_text(original: &str, current: &str) -> String {
    if current.is_empty() {
        original.to_string()
    } else if current.contains(original) {
        current.to_string()
    } else {
        format!("{original}\n{current}")
    }
}

fn summary_to_resume(summary: &SessionSummary) -> ResumeSession {
    let summary_text = truncate_chars(&summary.summary, 80);
    let mut status = status_label(summary.status);
    if summary.queue_len > 0 {
        status.push_str(&format!(" · 排队 {}", summary.queue_len));
    }
    ResumeSession {
        id: summary.id.clone(),
        title: summary.title.clone(),
        summary: if summary_text.is_empty() {
            "（暂无消息）".to_string()
        } else {
            summary_text
        },
        updated_label: format_updated_label(&summary.updated_at),
        status,
    }
}

// A single draft or run can move a session to the top of the list.
// Reuse formatted rows by ID, never by their previous position.
fn update_resume_rows(
    rows: &mut Vec<ResumeSession>,
    old: &[SessionSummary],
    new: &[SessionSummary],
) {
    let mut previous: HashMap<_, _> = old
        .iter()
        .zip(rows.drain(..))
        .map(|(summary, row)| (summary.id.as_str(), (summary, row)))
        .collect();
    rows.extend(
        new.iter()
            .map(|summary| match previous.remove(summary.id.as_str()) {
                Some((before, row)) if before == summary => row,
                _ => summary_to_resume(summary),
            }),
    );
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
    fn resume_rows_follow_reordering_removal_and_replacement() {
        let make = |id: &str| SessionSummary {
            id: id.into(),
            title: id.into(),
            summary: "body".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            status: Some(RunStatus::Succeeded),
            queue_len: 0,
            has_draft: false,
        };
        let old = vec![make("one"), make("two"), make("three")];
        let mut rows: Vec<_> = old.iter().map(summary_to_resume).collect();
        let reused = rows[2].title.as_ptr();
        let mut new = vec![old[2].clone(), make("four"), old[0].clone()];
        new[2].queue_len = 2;
        new[2].summary = "changed".into();
        update_resume_rows(&mut rows, &old, &new);
        assert_eq!(rows, new.iter().map(summary_to_resume).collect::<Vec<_>>());
        assert_eq!(rows[0].title.as_ptr(), reused);
        update_resume_rows(&mut rows, &new, &[]);
        assert!(rows.is_empty());
    }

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

    #[test]
    fn settings_tabs_navigate_in_prototype_order() {
        assert_eq!(
            SettingsTab::ALL.map(SettingsTab::label),
            ["外观与通用", "模型", "记忆与技能", "MCP"]
        );
        assert_eq!(SettingsTab::ALL[0], SettingsTab::General);
        assert_eq!(SettingsTab::General.active_field(), FieldId::Composer);
        assert_eq!(SettingsTab::Model.active_field(), FieldId::ModelBaseUrl);
        assert_eq!(
            SettingsTab::MemorySkills.active_field(),
            FieldId::MemoryFactInput
        );
        assert_eq!(SettingsTab::Mcp.active_field(), FieldId::McpEndpoint);
    }

    fn resume_session(id: &str, title: &str) -> ResumeSession {
        ResumeSession {
            id: id.to_string(),
            title: title.to_string(),
            summary: String::new(),
            updated_label: String::new(),
            status: String::new(),
        }
    }

    #[test]
    fn resume_search_deduplicates_stable_input_and_rejects_stale_results() {
        let mut state = ResumeSearchState::default();
        let first = state
            .begin("alpha", 4)
            .expect("first query starts a request");
        assert!(state.active());
        assert!(state.pending);
        assert!(!state.matches("alpha", 4));
        assert_eq!(
            state.begin("alpha", 4),
            None,
            "same query and epoch must not re-query"
        );
        assert_eq!(state.results.len(), 0);
        assert!(!state.apply_result(
            first + 1,
            "alpha",
            4,
            vec![resume_session("wrong-id", "Wrong")]
        ));
        assert!(state.pending);
        assert!(!state.apply_result(
            first,
            "beta",
            4,
            vec![resume_session("wrong-query", "Wrong")]
        ));
        assert!(state.pending);
        assert!(!state.apply_result(
            first,
            "alpha",
            5,
            vec![resume_session("wrong-epoch", "Wrong")]
        ));
        assert!(state.pending);
        assert!(state.apply_result(first, "alpha", 4, vec![resume_session("s-alpha", "Alpha")]));
        assert!(!state.pending);
        assert!(state.matches("alpha", 4));
        assert_eq!(state.results.len(), 1);
        assert_eq!(state.results[0].id, "s-alpha");

        let second = state.begin("alpha-2", 4).expect("changed query re-queries");
        assert_ne!(second, first);
        assert!(state.pending);
        assert!(state.results.is_empty());
        assert!(!state.matches("alpha", 4));
        assert!(!state.apply_result(first, "alpha", 4, vec![resume_session("stale", "Stale")]));
        assert!(state.apply_result(
            second,
            "alpha-2",
            4,
            vec![resume_session("s-alpha-2", "Alpha 2")]
        ));
        assert!(state.matches("alpha-2", 4));

        // A session epoch change must invalidate even an identical query.
        let third = state.begin("alpha-2", 5).expect("epoch change re-queries");
        assert_ne!(third, second);
        assert!(state.pending);
        assert!(!state.matches("alpha-2", 4));

        // Invalidation drops cached results and pending state.
        state.invalidate();
        assert!(!state.active());
        assert!(!state.pending);
        assert!(state.results.is_empty());
        assert!(!state.matches("alpha-2", 5));
        let fourth = state
            .begin("alpha-2", 5)
            .expect("re-query after invalidation");
        assert_ne!(fourth, third);
    }

    #[test]
    fn failed_submit_restore_keeps_original_and_newer_typing() {
        assert_eq!(merged_failed_submit_text("hello", ""), "hello");
        assert_eq!(merged_failed_submit_text("hello", "hello"), "hello");
        assert_eq!(
            merged_failed_submit_text("hello", "hello world"),
            "hello world"
        );
        assert_eq!(
            merged_failed_submit_text("hello", "next idea"),
            "hello\nnext idea"
        );
    }

    #[test]
    fn resume_search_failure_stops_pending_without_caching_results() {
        let mut state = ResumeSearchState::default();
        let request_id = state.begin("gamma", 0).expect("start request");
        state.mark_failed(request_id);
        assert!(!state.pending);
        assert!(state.results.is_empty());
        // A failed stable query stays cached as empty (no retry loop), and a
        // late result for the failed request is ignored.
        assert!(state.matches("gamma", 0));
        assert!(!state.apply_result(request_id, "gamma", 0, vec![resume_session("late", "Late")]));
        assert_eq!(state.begin("gamma", 0), None);
    }

    #[test]
    fn embedded_brand_marks_decode_into_bgra_render_images() {
        for resolved in [ResolvedTheme::Obsidian, ResolvedTheme::Ceramic] {
            let image = MetisView::brand_mark(resolved);
            let size = image.size(0);
            assert_eq!(size.width.0, 512);
            assert_eq!(size.height.0, 512);
            let bytes = image.as_bytes(0).expect("render image frame 0 bytes");
            assert_eq!(bytes.len(), 512 * 512 * 4);
            assert!(bytes.chunks_exact(4).any(|px| px[3] > 0));
        }
    }

    #[test]
    fn shifted_token_ranges_follow_trim_and_drop_lookalikes() {
        let mut input = InputState::new();
        input.set_content("  请对比 #图片1 和 #图片3  ");
        let first_start = input.content.find("#图片1").unwrap();
        let third_start = input.content.find("#图片3").unwrap();
        let mut first = input::AtomicToken {
            id: "img-1".into(),
            label: "#图片1".into(),
            range: first_start..first_start + "#图片1".len(),
        };
        let third = input::AtomicToken {
            id: "img-3".into(),
            label: "#图片3".into(),
            range: third_start..third_start + "#图片3".len(),
        };
        // A token whose stored label no longer matches the text is ignored.
        let stale = input::AtomicToken {
            id: "img-2".into(),
            label: "#图片2".into(),
            range: first_start..first_start + "#图片2".len(),
        };
        let trimmed = input.content.trim().to_string();
        let ranges = shifted_token_ranges(
            &trimmed,
            &input.content,
            &[first.clone(), third.clone(), stale],
        );
        assert_eq!(ranges.len(), 2);
        let range = ranges.get("img-1").unwrap();
        assert_eq!(trimmed.get(range.clone()), Some("#图片1"));
        let range = ranges.get("img-3").unwrap();
        assert_eq!(trimmed.get(range.clone()), Some("#图片3"));
        assert!(!ranges.contains_key("img-2"));
        // Hand-typed identical text without a token yields no range at all.
        first.range = 0..3;
        assert!(
            shifted_token_ranges("#图片1", "  #图片1  ", std::slice::from_ref(&first)).is_empty()
        );
    }

    #[test]
    fn restoring_failed_or_persisted_draft_keeps_noncontiguous_and_only_images() {
        let png = {
            let rgba = image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]));
            let mut bytes = Vec::new();
            image::DynamicImage::ImageRgba8(rgba)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .unwrap();
            bytes
        };
        let attachment = |id: &str, number: u32, reference: Option<Range<usize>>| ImageAttachment {
            id: id.into(),
            number,
            mime_type: "image/png".into(),
            width: 2,
            height: 2,
            bytes: png.clone(),
            reference: reference.map(|range| ImageReference {
                start: range.start,
                end: range.end,
            }),
        };

        // Failed send with #图片1 and #图片3 (deleted middle) restores both
        // tokens and thumbnails, keeping the third image's number.
        let mut input = InputState::new();
        let mut images = ComposerState::new();
        let content = "#图片1 与 #图片3";
        let start1 = content.find("#图片1").unwrap();
        let start3 = content.find("#图片3").unwrap();
        restore_composer_draft_state(
            &mut input,
            &mut images,
            content.to_string(),
            &[
                attachment("img-1", 1, Some(start1..start1 + 8)),
                attachment("img-3", 3, Some(start3..start3 + 8)),
            ],
            4,
        );
        assert_eq!(input.content, content);
        let tokens: Vec<(String, Range<usize>)> = input
            .tokens_sorted()
            .into_iter()
            .map(|token| (token.id, token.range))
            .collect();
        assert_eq!(
            tokens,
            [
                ("img-1".to_string(), start1..start1 + 8),
                ("img-3".to_string(), start3..start3 + 8),
            ]
        );
        let numbers: Vec<u32> = images.items.iter().map(|item| item.number).collect();
        assert_eq!(numbers, [1, 3]);
        assert_eq!(images.next_number, 4);
        // Deleting the restored first reference drops only its thumbnail.
        assert!(input.remove_token("img-1"));
        let remaining: HashSet<String> = input
            .atomic_tokens
            .iter()
            .map(|token| token.id.clone())
            .collect();
        let removed = images.retain_tokens(&remaining);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, "img-1");
        assert_eq!(images.items[0].id, "img-3");
        assert_eq!(images.items[0].number, 3);

        // Attachment-only draft (empty text, no reference) keeps its image.
        let mut input = InputState::new();
        let mut images = ComposerState::new();
        restore_composer_draft_state(
            &mut input,
            &mut images,
            String::new(),
            &[attachment("only", 2, None)],
            3,
        );
        assert!(input.atomic_tokens.is_empty());
        assert_eq!(images.items.len(), 1);
        assert_eq!(images.items[0].id, "only");
        assert!(!images.items[0].tokenized);
        assert_eq!(images.next_number, 3);
    }

    #[test]
    fn synthesizing_only_image_content_assigns_contiguous_references() {
        let mut attachments = vec![
            ImageAttachment {
                id: "a".into(),
                number: 1,
                mime_type: "image/png".into(),
                width: 1,
                height: 1,
                bytes: vec![1],
                reference: None,
            },
            ImageAttachment {
                id: "c".into(),
                number: 3,
                mime_type: "image/png".into(),
                width: 1,
                height: 1,
                bytes: vec![2],
                reference: None,
            },
        ];
        let content = synthesize_image_only_content(&mut attachments);
        assert_eq!(content, "#图片1 #图片3");
        assert_eq!(
            attachments[0].reference,
            Some(ImageReference { start: 0, end: 8 })
        );
        assert_eq!(
            attachments[1].reference,
            Some(ImageReference { start: 9, end: 17 })
        );
        for attachment in &attachments {
            let reference = attachment.reference.unwrap();
            assert_eq!(
                content.get(reference.start..reference.end),
                Some(attachment.label().as_str())
            );
        }
    }
}
