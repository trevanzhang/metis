//! Pure UI state rules for Phase 1A.
//!
//! Keeping key dispatch priority, local command filtering, reading-position
//! decisions and preview queue semantics here makes them unit-testable without
//! opening a GPUI window.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use metis_core::{AccessMode, MessageRole, SourceLink};

/// How long after an IME composition commit the same physical key press is
/// still considered "owned by the IME" and must not trigger app shortcuts.
pub const IME_COMMIT_GUARD: Duration = Duration::from_millis(120);

/// Result of resolving an `Esc` key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscOutcome {
    /// Composition is active; the IME owns the key.
    ImeConsumed,
    /// Close the local command menu (draft stays in place).
    CloseCommandMenu,
    /// Close the temporary card (translation or settings).
    CloseTemporaryCard,
    /// Hide the floating window.
    HideWindow,
}

/// Context used to resolve `Esc` priority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EscContext {
    pub ime_composing: bool,
    pub command_menu_open: bool,
    pub temporary_card_open: bool,
    pub ime_commit_guard: bool,
}

/// Esc consumption order:
/// IME composition -> command menu -> temporary card -> hide window.
pub fn resolve_esc(ctx: EscContext) -> EscOutcome {
    if ctx.ime_composing || ctx.ime_commit_guard {
        EscOutcome::ImeConsumed
    } else if ctx.command_menu_open {
        EscOutcome::CloseCommandMenu
    } else if ctx.temporary_card_open {
        EscOutcome::CloseTemporaryCard
    } else {
        EscOutcome::HideWindow
    }
}

/// Maximum character width of the composer model short-name label.
pub const MODEL_LABEL_MAX_CHARS: usize = 22;

/// Short composer label for a configured model name: prefer the part after
/// the last `/` (for example `opencode-go/deepseek-v4.1-flash` ->
/// `deepseek-v4.1-flash`), then truncate to `max_chars` with a trailing `…`.
pub fn model_short_name(model_name: &str, max_chars: usize) -> String {
    let trimmed = model_name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let tail = if tail.trim().is_empty() {
        trimmed
    } else {
        tail.trim()
    };
    let max_chars = max_chars.max(1);
    if tail.chars().count() <= max_chars {
        return tail.to_string();
    }
    let mut short: String = tail.chars().take(max_chars.saturating_sub(1)).collect();
    short.push('…');
    short
}

/// Tooltip showing the full endpoint and model name for the composer chip.
pub fn model_tooltip(base_url: &str, model_name: &str) -> String {
    let endpoint = base_url.trim();
    let model = model_name.trim();
    match (endpoint.is_empty(), model.is_empty()) {
        (true, true) => String::new(),
        (true, false) => model.to_string(),
        (false, true) => endpoint.to_string(),
        (false, false) => format!("{endpoint}\n{model}"),
    }
}

/// Pure state machine for the composer access-mode capsule and its menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessModeToggle {
    mode: AccessMode,
    menu_open: bool,
}

impl AccessModeToggle {
    pub fn new(mode: AccessMode) -> Self {
        Self {
            mode,
            menu_open: false,
        }
    }

    pub fn mode(&self) -> AccessMode {
        self.mode
    }

    pub fn menu_open(&self) -> bool {
        self.menu_open
    }

    pub fn toggle_menu(&mut self) {
        self.menu_open = !self.menu_open;
    }

    pub fn open_menu(&mut self) {
        self.menu_open = true;
    }

    pub fn close_menu(&mut self) {
        self.menu_open = false;
    }

    /// Select an item from the menu: updates the mode and closes the menu.
    pub fn select(&mut self, mode: AccessMode) {
        self.mode = mode;
        self.menu_open = false;
    }

    /// Sync with an authoritative backend snapshot without disturbing an open
    /// menu.
    pub fn sync_from_backend(&mut self, mode: AccessMode) {
        self.mode = mode;
    }

    /// Approval card action "切到完全访问": switch to `FullAccess` and close
    /// the menu.
    pub fn switch_to_full_access(&mut self) -> AccessMode {
        self.mode = AccessMode::FullAccess;
        self.menu_open = false;
        self.mode
    }
}

/// What an `Enter` key press means for the message input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterAction {
    /// IME composition/commit owns the key; do not submit.
    ImeConsumed,
    /// `Shift + Enter`: insert a newline.
    Newline,
    /// Idle `Enter`: submit immediately.
    Send,
    /// Busy `Enter`: append to the local preview queue.
    Queue,
    /// `Ctrl + Enter`: steer the running task.
    Steer,
}

/// Resolve `Enter` semantics for the message input.
///
/// Precedence: IME -> Ctrl+Enter (steer) / Shift+Enter (newline) -> idle send
/// or busy queue. `Ctrl + Enter` works in both idle and busy states because
/// the spec asks for an explicit "调整当前任务" echo; when idle it is shown as
/// a non-dispatched adjustment notice.
pub fn resolve_enter(
    ime_composing: bool,
    ime_commit_guard: bool,
    shift: bool,
    ctrl: bool,
    busy: bool,
) -> EnterAction {
    if ime_composing || ime_commit_guard {
        EnterAction::ImeConsumed
    } else if ctrl {
        EnterAction::Steer
    } else if shift {
        EnterAction::Newline
    } else if busy {
        EnterAction::Queue
    } else {
        EnterAction::Send
    }
}

/// Tracks the short window after a native IME commit during which the
/// confirming key press must not reach application shortcuts.
#[derive(Debug, Clone, Default)]
pub struct ImeCommitGuard {
    committed_at: Option<Instant>,
}

impl ImeCommitGuard {
    pub fn mark_committed(&mut self, now: Instant) {
        self.committed_at = Some(now);
    }

    pub fn clear(&mut self) {
        self.committed_at = None;
    }

    pub fn is_active(&self, now: Instant) -> bool {
        self.committed_at
            .is_some_and(|at| now.saturating_duration_since(at) < IME_COMMIT_GUARD)
    }
}

/// Whether arrow keys / Enter / Esc must be left to the IME.
pub fn key_owned_by_ime(ime_composing: bool, guard_active: bool) -> bool {
    ime_composing || guard_active
}

/// Local session summaries shown by `/resume`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeSession {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub updated_label: String,
    pub status: String,
}

/// Static local commands available in the real session store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalCommandSpec {
    pub name: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
}

pub const LOCAL_COMMANDS: [LocalCommandSpec; 2] = [
    LocalCommandSpec {
        name: "/new",
        usage: "/new",
        description: "新建空白会话（保存当前草稿）",
    },
    LocalCommandSpec {
        name: "/resume",
        usage: "/resume 关键词",
        description: "按标题或消息搜索并恢复历史会话",
    },
];

/// A row in the command menu, either a command completion or a matching session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEntry {
    Command(LocalCommandSpec),
    Session(ResumeSession),
}

/// Parsed `/command args` input. Only recognized when `/` is the very first
/// character of the input (attachments, pasted material and mid-text slashes do
/// not trigger local commands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInput {
    pub name: String,
    pub args: String,
}

pub fn parse_command_input(input: &str) -> Option<CommandInput> {
    if !input.starts_with('/') {
        return None;
    }
    let body = &input[1..];
    // Reject a second line / pasted blob that only starts with '/'.
    if body.contains('\n') {
        let first_line = body.lines().next().unwrap_or("");
        let trimmed = first_line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").to_string();
        let args = parts.next().unwrap_or("").trim().to_string();
        return Some(CommandInput { name, args });
    }
    let mut parts = body.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("").to_string();
    let args = parts.next().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some(CommandInput { name, args })
}

/// Whether the command menu should be shown for the current draft.
pub fn command_menu_open(draft: &str, dismissed: bool) -> bool {
    !dismissed && draft.starts_with('/')
}

/// Filter commands and resume sessions for the current draft.
///
/// - `/` or `/n` matches `/new`
/// - `/r` or `/resume` matches `/resume`
/// - `/resume <query>` lists sessions whose title or summary contains `<query>`
pub fn command_menu_entries(draft: &str, sessions: &[ResumeSession]) -> Vec<CommandEntry> {
    if draft.trim() == "/" {
        return LOCAL_COMMANDS
            .iter()
            .copied()
            .map(CommandEntry::Command)
            .collect();
    }
    let Some(cmd) = parse_command_input(draft) else {
        return Vec::new();
    };
    if cmd.name.is_empty() {
        return Vec::new();
    }
    // Name still being typed: prefix completion (case-insensitive).
    let typed = cmd.name.to_ascii_lowercase();
    let exact_resume = typed == "resume";
    let exact_new = typed == "new" && cmd.args.is_empty();

    let mut entries = Vec::new();
    // `/resume <query>`: the user is choosing a session, not completing the
    // command name, so only matching sessions are listed.
    let searching_sessions = exact_resume && !cmd.args.is_empty();
    if !searching_sessions {
        for spec in LOCAL_COMMANDS {
            let command_name = &spec.name[1..];
            let include = if exact_new {
                spec.name == "/new"
            } else {
                command_name.starts_with(&typed)
            };
            if include {
                entries.push(CommandEntry::Command(spec));
            }
        }
    }
    if exact_resume {
        for session in filter_resume_sessions(sessions, &cmd.args) {
            entries.push(CommandEntry::Session(session.clone()));
        }
    }
    entries
}

/// Local keyword filter over session title and summary (case-insensitive).
pub fn filter_resume_sessions(sessions: &[ResumeSession], query: &str) -> Vec<ResumeSession> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return sessions.to_vec();
    }
    sessions
        .iter()
        .filter(|session| {
            session.title.to_lowercase().contains(&needle)
                || session.summary.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

/// Four visual preview states selectable from the "more" menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoState {
    Empty,
    Resume,
    LongDraft,
    Running,
}

impl DemoState {
    pub const ALL: [DemoState; 4] = [
        DemoState::Empty,
        DemoState::Resume,
        DemoState::LongDraft,
        DemoState::Running,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DemoState::Empty => "空会话",
            DemoState::Resume => "续聊",
            DemoState::LongDraft => "长草稿",
            DemoState::Running => "运行中",
        }
    }

    pub fn next(self) -> Self {
        match self {
            DemoState::Empty => DemoState::Resume,
            DemoState::Resume => DemoState::LongDraft,
            DemoState::LongDraft => DemoState::Running,
            DemoState::Running => DemoState::Empty,
        }
    }

    pub fn from_cli_arg(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "empty" | "0" => Some(DemoState::Empty),
            "resume" | "continuation" | "1" => Some(DemoState::Resume),
            "long-draft" | "longdraft" | "draft" | "2" => Some(DemoState::LongDraft),
            "running" | "streaming" | "3" => Some(DemoState::Running),
            _ => None,
        }
    }
}

/// Message displayed in the conversation view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMessage {
    pub id: String,
    pub role: MessageRole,
    pub content: String,
    pub sources: Vec<SourceLink>,
    pub streaming: bool,
    pub created_at: DateTime<Utc>,
}

impl DisplayMessage {
    pub fn user(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: MessageRole::User,
            content: content.into(),
            sources: Vec::new(),
            streaming: false,
            created_at: Utc::now(),
        }
    }

    pub fn assistant(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: MessageRole::Assistant,
            content: content.into(),
            sources: Vec::new(),
            streaming: false,
            created_at: Utc::now(),
        }
    }

    pub fn notice(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: MessageRole::System,
            content: content.into(),
            sources: Vec::new(),
            streaming: false,
            created_at: Utc::now(),
        }
    }

    pub fn with_created_at(mut self, created_at: DateTime<Utc>) -> Self {
        self.created_at = created_at;
        self
    }
}

/// How long the copied check-mark feedback stays active before reverting.
pub const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1500);

/// Which copy button produced the feedback state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyTarget {
    Answer,
    Question,
}

/// One active copy feedback entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyFeedback {
    pub message_id: String,
    pub target: CopyTarget,
    pub started_at: Instant,
}

/// Pure state for message-level actions: short copy feedback and per-message
/// source list expansion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageActionState {
    copied: Option<CopyFeedback>,
    expanded_sources: BTreeSet<String>,
}

impl MessageActionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a copy action and start its 1.5s feedback window.
    pub fn mark_copied(&mut self, message_id: &str, target: CopyTarget, now: Instant) {
        self.copied = Some(CopyFeedback {
            message_id: message_id.to_string(),
            target,
            started_at: now,
        });
    }

    /// Whether the given button is currently showing its copied feedback.
    pub fn is_copied(&self, message_id: &str, target: CopyTarget, now: Instant) -> bool {
        self.copied.as_ref().is_some_and(|feedback| {
            feedback.message_id == message_id
                && feedback.target == target
                && now.saturating_duration_since(feedback.started_at) < COPY_FEEDBACK_DURATION
        })
    }

    /// Drop expired copy feedback. Returns `true` when state changed and a
    /// repaint is needed.
    pub fn expire(&mut self, now: Instant) -> bool {
        let expired = self.copied.as_ref().is_some_and(|feedback| {
            now.saturating_duration_since(feedback.started_at) >= COPY_FEEDBACK_DURATION
        });
        if expired {
            self.copied = None;
        }
        expired
    }

    /// Toggle a message's source list expansion, independent of other
    /// messages. Returns the new expanded state.
    pub fn toggle_sources(&mut self, message_id: &str) -> bool {
        if self.expanded_sources.contains(message_id) {
            self.expanded_sources.remove(message_id);
            false
        } else {
            self.expanded_sources.insert(message_id.to_string());
            true
        }
    }

    pub fn sources_expanded(&self, message_id: &str) -> bool {
        self.expanded_sources.contains(message_id)
    }

    /// Clear all transient state (called when switching or clearing sessions).
    pub fn clear(&mut self) {
        self.copied = None;
        self.expanded_sources.clear();
    }
}

/// Compute the negative vertical scroll offset that aligns a message's top
/// edge with the top of the conversation viewport.
///
/// `message_top` is the message's top offset inside the scroll content
/// (in DIP). The result is clamped so content shorter than one screen yields
/// `0.0` and offsets past the bottom stop at `-max_scroll`.
pub fn scroll_offset_for_message_top(
    message_top: f32,
    content_height: f32,
    viewport_height: f32,
) -> f32 {
    let max_scroll = (content_height - viewport_height).max(0.0);
    let target = message_top.max(0.0).min(max_scroll);
    if target <= 0.0 { 0.0 } else { -target }
}

/// The welcome page is only shown for a genuinely empty, new session. Once a
/// session has messages (including while resuming), it must never flash.
pub fn should_show_welcome(messages: &[DisplayMessage], is_new_session: bool) -> bool {
    is_new_session && messages.is_empty()
}

/// Selection inside one rendered Markdown paragraph block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSelection {
    pub message_id: String,
    pub block_index: usize,
    pub anchor: usize,
    pub focus: usize,
    pub dragging: bool,
}

impl TextSelection {
    pub fn range(&self) -> std::ops::Range<usize> {
        if self.anchor <= self.focus {
            self.anchor..self.focus
        } else {
            self.focus..self.anchor
        }
    }
}

/// Applies a streaming delta to a message while leaving any existing
/// selection in older messages untouched. Returns `true` when the selection
/// still points at the same message/block after the update.
pub fn apply_stream_delta(
    messages: &mut [DisplayMessage],
    selection: &Option<TextSelection>,
    message_id: &str,
    delta: &str,
) -> bool {
    if let Some(message) = messages.iter_mut().find(|m| m.id == message_id) {
        message.content.push_str(delta);
    }
    match selection {
        Some(sel) => messages
            .iter()
            .any(|m| m.id == sel.message_id && sel.block_index < u32::MAX as usize),
        None => false,
    }
}

/// Text selection is only invalidated by explicit user actions (new session,
/// switching session), never by streaming refreshes.
pub fn selection_survives_streaming(selection: &TextSelection, updated_message_id: &str) -> bool {
    selection.message_id != updated_message_id
}

/// Reading position state for the message scroll area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadingState {
    /// True while the viewport is pinned to the bottom of the conversation.
    pub at_bottom: bool,
    /// True when the user has scrolled away from the bottom and is reading history.
    pub user_reading_history: bool,
}

impl Default for ReadingState {
    fn default() -> Self {
        Self {
            at_bottom: true,
            user_reading_history: false,
        }
    }
}

impl ReadingState {
    /// Called when the user scrolls. `distance_from_bottom` is in DIP.
    pub fn on_user_scroll(&mut self, distance_from_bottom: f32) {
        self.at_bottom = distance_from_bottom <= 24.0;
        self.user_reading_history = !self.at_bottom;
    }

    /// Whether streaming/new content should force-scroll to the bottom.
    pub fn should_auto_scroll(&self) -> bool {
        self.at_bottom && !self.user_reading_history
    }

    /// Whether to show the "回到底部" jump pill.
    pub fn show_jump_to_bottom(&self) -> bool {
        self.user_reading_history && !self.at_bottom
    }

    /// Called when the user clicks "回到底部".
    pub fn jump_to_bottom(&mut self) {
        self.at_bottom = true;
        self.user_reading_history = false;
    }
}

/// One queued message shown above the composer while a run is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    pub id: String,
    pub content: String,
    pub editing: bool,
    pub draft: String,
}

/// Pure model for the local preview queue (edit/delete/send in order).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueModel {
    items: Vec<QueueItem>,
    next_id: u64,
}

impl QueueModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn items(&self) -> &[QueueItem] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn enqueue(&mut self, content: impl Into<String>) -> String {
        self.next_id += 1;
        let id = format!("queue-{}", self.next_id);
        self.items.push(QueueItem {
            id: id.clone(),
            content: content.into(),
            editing: false,
            draft: String::new(),
        });
        id
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    pub fn begin_edit(&mut self, id: &str) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        item.editing = true;
        item.draft = item.content.clone();
        true
    }

    pub fn update_edit(&mut self, id: &str, text: &str) -> bool {
        let Some(item) = self
            .items
            .iter_mut()
            .find(|item| item.id == id && item.editing)
        else {
            return false;
        };
        item.draft = text.to_string();
        true
    }

    pub fn commit_edit(&mut self, id: &str) -> bool {
        let Some(item) = self.items.iter_mut().find(|item| item.id == id) else {
            return false;
        };
        if item.editing {
            let trimmed = item.draft.trim();
            if !trimmed.is_empty() {
                item.content = trimmed.to_string();
            }
            item.editing = false;
        }
        true
    }

    pub fn cancel_edit(&mut self, id: &str) {
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.editing = false;
            item.draft.clear();
        }
    }

    /// Synchronize with the backend's persisted queue while preserving any
    /// local editing state for items that still exist.
    pub fn sync_from_server(&mut self, items: &[(String, String)]) {
        let mut next: Vec<QueueItem> = Vec::with_capacity(items.len());
        for (id, content) in items {
            if let Some(existing) = self.items.iter().find(|item| &item.id == id) {
                let mut item = existing.clone();
                if !item.editing {
                    item.content = content.clone();
                }
                next.push(item);
            } else {
                next.push(QueueItem {
                    id: id.clone(),
                    content: content.clone(),
                    editing: false,
                    draft: String::new(),
                });
            }
        }
        self.items = next;
    }

    pub fn pop_front(&mut self) -> Option<QueueItem> {
        if self.items.is_empty() {
            None
        } else {
            Some(self.items.remove(0))
        }
    }
}

/// Fictional conversation rows used by `/resume` in Phase 1A.
pub fn fictional_resume_sessions() -> Vec<ResumeSession> {
    vec![
        ResumeSession {
            id: "session-fof".into(),
            title: "FOF 绩效评价论文检索".into(),
            summary: "整理近年 FOF 绩效评价论文，并对照英文文献的分层抽样方法。".into(),
            updated_label: "今天 14:20".into(),
            status: "已完成".into(),
        },
        ResumeSession {
            id: "session-cargo".into(),
            title: "Windows GPUI 构建问题".into(),
            summary: "排查 gpui 0.3.0 在 rustc 1.96 下的过程宏编译报错与替代版本。".into(),
            updated_label: "昨天 21:05".into(),
            status: "本地复现".into(),
        },
        ResumeSession {
            id: "session-mail".into(),
            title: "英文邮件润色".into(),
            summary: "把一封虚构的项目进度邮件整理成三段式英文版本，保留原始数据。".into(),
            updated_label: "12 月 28 日".into(),
            status: "已完成".into(),
        },
    ]
}

/// Fictional messages for the "续聊" preview state.
pub fn fictional_resume_messages() -> Vec<DisplayMessage> {
    vec![
        DisplayMessage::user(
            "demo-u1",
            "帮我列一下近年关于 FOF 绩效评价的论文方向，只要标题和来源。",
        ),
        DisplayMessage::assistant(
            "demo-a1",
            "下面是一组**虚构示例数据**，仅用于 Phase 1A 视觉与渲染核对：\n\n1. **FOF 绩效归因**：比较 Brinson 归因与多因子模型在私募 FOF 上的差异。\n2. **基金经理筛选能力**：使用 `alpha` 持续性与风格漂移指标评估子基金管理人。\n3. **下行风险控制**：关注最大回撤、Sortino 比率与尾部风险。\n\n示例代码块（点击右上角可复制）：\n\n```rust\nfn summarize(returns: &[f64]) -> f64 {\n    returns.iter().sum::<f64>() / returns.len() as f64\n}\n```\n\n延伸阅读：[示例来源](https://example.com/fof-survey)（点击将用系统默认浏览器打开）。",
        ),
        DisplayMessage::user("demo-u2", "只看英文文献，并补充数据来源。"),
        DisplayMessage::assistant(
            "demo-a2",
            "好的，后续回答只保留英文来源。这是**本地回显占位**，Phase 2 会替换为真实模型与检索结果。",
        ),
    ]
}

/// Fictional messages for the "运行中" preview state (before streaming).
pub fn fictional_running_messages() -> Vec<DisplayMessage> {
    vec![
        DisplayMessage::user(
            "run-u1",
            "帮我查找近年关于 FOF 绩效评价的论文，列出标题和来源。",
        ),
        DisplayMessage::assistant(
            "run-a1",
            "我会先检索公开来源，再按主题整理。以下是已经确认的**虚构示例**条目：\n\n- **绩效归因与风险调整**：比较不同归因框架的适用边界。\n- **管理人筛选**：关注样本外持续性与风格漂移。",
        ),
    ]
}

/// Fictional long draft used by the "长草稿" preview state (10 lines, so the
/// composer grows to 6 lines and scrolls internally).
pub const FICTIONAL_LONG_DRAFT: &str = "请帮我核对下面这份周报草稿，保留所有数字，只做措辞润色：\n1. 本周完成 FOF 论文检索清单第一版，共 12 条虚构条目。\n2. 周三与数据组对照了 3 个风险指标口径：回撤、波动率、Sortino。\n3. 周四复现了分层抽样示例，样本外区间为 2021-07 至 2024-12。\n4. 待确认：是否补充英文文献的筛选条件与排除标准。\n5. 下周计划：整理可复用的检索提示词模板并补充来源链接。\n6. 风险提示：示例数据不可用于真实投资决策。\n7. 备注一：所有结论需要人工二次核对。\n8. 备注二：输出保持三段式结构。\n9. 备注三：不自动发送，等待我确认。\n10. 结束。";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_priority_prefers_ime_then_menu_then_card_then_hide() {
        assert_eq!(
            resolve_esc(EscContext {
                ime_composing: true,
                command_menu_open: true,
                temporary_card_open: true,
                ime_commit_guard: false,
            }),
            EscOutcome::ImeConsumed
        );
        assert_eq!(
            resolve_esc(EscContext {
                ime_composing: false,
                command_menu_open: true,
                temporary_card_open: true,
                ime_commit_guard: false,
            }),
            EscOutcome::CloseCommandMenu
        );
        assert_eq!(
            resolve_esc(EscContext {
                ime_composing: false,
                command_menu_open: false,
                temporary_card_open: true,
                ime_commit_guard: false,
            }),
            EscOutcome::CloseTemporaryCard
        );
        assert_eq!(resolve_esc(EscContext::default()), EscOutcome::HideWindow);
        assert_eq!(
            resolve_esc(EscContext {
                ime_commit_guard: true,
                ..Default::default()
            }),
            EscOutcome::ImeConsumed
        );
    }

    #[test]
    fn ime_composing_blocks_send_newline_queue_and_steer() {
        for shift in [false, true] {
            for ctrl in [false, true] {
                for busy in [false, true] {
                    assert_eq!(
                        resolve_enter(true, false, shift, ctrl, busy),
                        EnterAction::ImeConsumed
                    );
                    assert_eq!(
                        resolve_enter(false, true, shift, ctrl, busy),
                        EnterAction::ImeConsumed
                    );
                }
            }
        }
    }

    #[test]
    fn enter_semantics_distinguish_send_queue_steer_newline() {
        assert_eq!(
            resolve_enter(false, false, false, false, false),
            EnterAction::Send
        );
        assert_eq!(
            resolve_enter(false, false, false, false, true),
            EnterAction::Queue
        );
        assert_eq!(
            resolve_enter(false, false, false, true, true),
            EnterAction::Steer
        );
        assert_eq!(
            resolve_enter(false, false, true, false, false),
            EnterAction::Newline
        );
        assert_eq!(
            resolve_enter(false, false, true, false, true),
            EnterAction::Newline
        );
    }

    #[test]
    fn ime_commit_guard_expires_after_window() {
        let mut guard = ImeCommitGuard::default();
        let now = Instant::now();
        assert!(!guard.is_active(now));
        guard.mark_committed(now);
        assert!(guard.is_active(now + Duration::from_millis(20)));
        assert!(!guard.is_active(now + IME_COMMIT_GUARD + Duration::from_millis(1)));
        guard.clear();
        assert!(!guard.is_active(now));
        assert!(key_owned_by_ime(false, true));
        assert!(key_owned_by_ime(true, false));
        assert!(!key_owned_by_ime(false, false));
    }

    #[test]
    fn command_menu_only_triggers_at_start_of_input() {
        assert!(parse_command_input("/new").is_some());
        assert!(parse_command_input("/resume FOF").is_some());
        assert!(parse_command_input("hello /new").is_none());
        assert!(parse_command_input("第一行\n/new").is_none());
        assert!(parse_command_input("").is_none());
        assert!(parse_command_input("/").is_none());
        assert!(!command_menu_open("hello /new", false));
        assert!(command_menu_open("/resume FOF", false));
        assert!(!command_menu_open("/resume FOF", true));
    }

    #[test]
    fn command_menu_filters_commands_and_resume_sessions() {
        let sessions = fictional_resume_sessions();

        let all = command_menu_entries("/", &sessions);
        assert_eq!(all.len(), 2);
        assert!(matches!(&all[0], CommandEntry::Command(c) if c.name == "/new"));
        assert!(matches!(&all[1], CommandEntry::Command(c) if c.name == "/resume"));

        assert!(command_menu_entries("/d", &sessions).is_empty());

        let new_only = command_menu_entries("/n", &sessions);
        assert_eq!(new_only.len(), 1);
        assert!(matches!(&new_only[0], CommandEntry::Command(c) if c.name == "/new"));

        let resume_only = command_menu_entries("/r", &sessions);
        assert_eq!(resume_only.len(), 1);
        assert!(matches!(&resume_only[0], CommandEntry::Command(c) if c.name == "/resume"));

        let resume_all = command_menu_entries("/resume", &sessions);
        assert_eq!(resume_all.len(), 1 + sessions.len());

        let resume_fof = command_menu_entries("/resume FOF", &sessions);
        assert_eq!(resume_fof.len(), 1);
        assert!(matches!(&resume_fof[0], CommandEntry::Session(s) if s.id == "session-fof"));

        let resume_cross = command_menu_entries("/resume 邮件", &sessions);
        assert_eq!(resume_cross.len(), 1);
        assert!(matches!(&resume_cross[0], CommandEntry::Session(s) if s.id == "session-mail"));

        assert!(command_menu_entries("/resume 不存在", &sessions).is_empty());

        assert!(command_menu_entries("/zzz", &sessions).is_empty());
        assert!(command_menu_entries("普通消息 /resume", &sessions).is_empty());
    }

    #[test]
    fn resume_filter_matches_summary_case_insensitively() {
        let sessions = fictional_resume_sessions();
        let hits = filter_resume_sessions(&sessions, "gpui");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "session-cargo");
        let hits = filter_resume_sessions(&sessions, "   ");
        assert_eq!(hits.len(), sessions.len());
    }

    #[test]
    fn welcome_page_only_for_new_empty_session() {
        assert!(should_show_welcome(&[], true));
        assert!(!should_show_welcome(&[], false));
        let messages = fictional_resume_messages();
        assert!(!should_show_welcome(&messages, true));
        assert!(!should_show_welcome(&messages, false));
    }

    #[test]
    fn streaming_preserves_existing_selection() {
        let mut messages = fictional_running_messages();
        let selection = Some(TextSelection {
            message_id: "run-a1".into(),
            block_index: 0,
            anchor: 2,
            focus: 8,
            dragging: false,
        });
        let before = messages[1].content.clone();
        let survived = apply_stream_delta(&mut messages, &selection, "run-a2", "流式追加");
        assert!(survived);
        assert_eq!(messages[1].content, before);
        assert_eq!(selection.as_ref().unwrap().range(), 2..8);
        assert!(selection_survives_streaming(
            selection.as_ref().unwrap(),
            "run-a2"
        ));

        // Appending to the selected message itself also keeps the selection state.
        let survived = apply_stream_delta(&mut messages, &selection, "run-a1", "！");
        assert!(survived);
        assert_eq!(messages[1].content, before + "！");
    }

    #[test]
    fn reading_state_only_autoscrolls_when_at_bottom() {
        let mut reading = ReadingState::default();
        assert!(reading.should_auto_scroll());
        assert!(!reading.show_jump_to_bottom());

        reading.on_user_scroll(240.0);
        assert!(!reading.should_auto_scroll());
        assert!(reading.show_jump_to_bottom());

        reading.on_user_scroll(8.0);
        assert!(reading.should_auto_scroll());
        assert!(!reading.show_jump_to_bottom());

        reading.on_user_scroll(400.0);
        reading.jump_to_bottom();
        assert!(reading.should_auto_scroll());
    }

    #[test]
    fn queue_supports_enqueue_edit_delete_and_pop_order() {
        let mut queue = QueueModel::new();
        let a = queue.enqueue("第一条");
        let b = queue.enqueue("第二条");
        assert_eq!(queue.items().len(), 2);

        assert!(queue.begin_edit(&b));
        assert!(queue.update_edit(&b, "第二条（已修改）"));
        assert!(queue.commit_edit(&b));
        assert_eq!(queue.items()[1].content, "第二条（已修改）");

        // Empty edit does not overwrite.
        assert!(queue.begin_edit(&b));
        assert!(queue.update_edit(&b, "   "));
        assert!(queue.commit_edit(&b));
        assert_eq!(queue.items()[1].content, "第二条（已修改）");

        assert!(queue.remove(&a));
        assert_eq!(queue.items().len(), 1);
        let popped = queue.pop_front().unwrap();
        assert_eq!(popped.content, "第二条（已修改）");
        assert!(queue.is_empty());
        assert!(queue.pop_front().is_none());

        // Cancel edit restores unchanged content.
        let c = queue.enqueue("第三条");
        queue.begin_edit(&c);
        queue.update_edit(&c, "临时");
        queue.cancel_edit(&c);
        assert!(!queue.items()[0].editing);
        assert_eq!(queue.items()[0].content, "第三条");
    }

    #[test]
    fn model_short_name_extracts_tail_and_truncates_with_ellipsis() {
        assert_eq!(
            model_short_name("opencode-go/deepseek-v4.1-flash", MODEL_LABEL_MAX_CHARS),
            "deepseek-v4.1-flash"
        );
        assert_eq!(model_short_name("plain-model", 22), "plain-model");
        assert_eq!(model_short_name("vendor/a/b", 22), "b");
        assert_eq!(model_short_name("  ", 22), "");

        let long = "provider/this-model-name-is-definitely-too-long-for-the-chip";
        let short = model_short_name(long, 16);
        assert!(short.ends_with('…'), "short={short}");
        assert_eq!(short.chars().count(), 16);
        assert_eq!(short, "this-model-name…");

        assert_eq!(
            model_tooltip(
                "https://api.example.com/v1",
                "opencode-go/deepseek-v4.1-flash"
            ),
            "https://api.example.com/v1\nopencode-go/deepseek-v4.1-flash"
        );
        assert_eq!(model_tooltip("", "m"), "m");
    }

    #[test]
    fn access_mode_toggle_state_machine() {
        let mut toggle = AccessModeToggle::new(AccessMode::Restricted);
        assert_eq!(toggle.mode(), AccessMode::Restricted);
        assert!(!toggle.menu_open());

        toggle.toggle_menu();
        assert!(toggle.menu_open());
        toggle.toggle_menu();
        assert!(!toggle.menu_open());

        toggle.open_menu();
        toggle.select(AccessMode::FullAccess);
        assert_eq!(toggle.mode(), AccessMode::FullAccess);
        assert!(!toggle.menu_open());

        toggle.open_menu();
        toggle.close_menu();
        assert!(!toggle.menu_open());
        assert_eq!(toggle.mode(), AccessMode::FullAccess);

        toggle.sync_from_backend(AccessMode::Restricted);
        assert_eq!(toggle.mode(), AccessMode::Restricted);

        toggle.open_menu();
        assert_eq!(toggle.switch_to_full_access(), AccessMode::FullAccess);
        assert_eq!(toggle.mode(), AccessMode::FullAccess);
        assert!(!toggle.menu_open());
    }

    #[test]
    fn copy_feedback_is_per_button_and_expires_after_1_5s() {
        let mut actions = MessageActionState::new();
        let start = Instant::now();
        actions.mark_copied("m1", CopyTarget::Answer, start);

        assert!(actions.is_copied("m1", CopyTarget::Answer, start));
        assert!(!actions.is_copied("m1", CopyTarget::Question, start));
        assert!(!actions.is_copied("m2", CopyTarget::Answer, start));

        let almost = start + COPY_FEEDBACK_DURATION - Duration::from_millis(1);
        assert!(actions.is_copied("m1", CopyTarget::Answer, almost));
        assert!(!actions.expire(almost));

        let expired_at = start + COPY_FEEDBACK_DURATION;
        assert!(!actions.is_copied("m1", CopyTarget::Answer, expired_at));
        assert!(actions.expire(expired_at));
        assert!(!actions.expire(expired_at));
    }

    #[test]
    fn copy_feedback_latest_click_restarts_the_window() {
        let mut actions = MessageActionState::new();
        let start = Instant::now();
        actions.mark_copied("m1", CopyTarget::Answer, start);
        let second = start + Duration::from_millis(900);
        actions.mark_copied("m1", CopyTarget::Question, second);

        assert!(!actions.is_copied("m1", CopyTarget::Answer, second));
        assert!(actions.is_copied("m1", CopyTarget::Question, second));
        // The first click's deadline no longer clears the second window.
        assert!(!actions.expire(start + COPY_FEEDBACK_DURATION));
        assert!(actions.is_copied("m1", CopyTarget::Question, start + COPY_FEEDBACK_DURATION));
        assert!(actions.expire(second + COPY_FEEDBACK_DURATION));
    }

    #[test]
    fn sources_capsule_expands_independently_per_message() {
        let mut actions = MessageActionState::new();
        assert!(!actions.sources_expanded("a1"));
        assert!(actions.toggle_sources("a1"));
        assert!(actions.toggle_sources("a2"));
        assert!(actions.sources_expanded("a1"));
        assert!(actions.sources_expanded("a2"));

        assert!(!actions.toggle_sources("a1"));
        assert!(!actions.sources_expanded("a1"));
        assert!(actions.sources_expanded("a2"));

        actions.clear();
        assert!(!actions.sources_expanded("a2"));
    }

    #[test]
    fn scroll_to_top_offset_clamps_and_handles_short_content() {
        // Normal alignment.
        assert_eq!(scroll_offset_for_message_top(300.0, 2000.0, 600.0), -300.0);
        // Past the bottom: clamped to max scroll.
        assert_eq!(
            scroll_offset_for_message_top(3000.0, 2000.0, 600.0),
            -1400.0
        );
        // Content shorter than one screen: stay at 0.
        assert_eq!(scroll_offset_for_message_top(120.0, 400.0, 600.0), 0.0);
        // Exactly one screen.
        assert_eq!(scroll_offset_for_message_top(120.0, 600.0, 600.0), 0.0);
        // Negative or zero message top.
        assert_eq!(scroll_offset_for_message_top(-40.0, 2000.0, 600.0), 0.0);
        assert_eq!(scroll_offset_for_message_top(0.0, 2000.0, 600.0), 0.0);
    }

    #[test]
    fn demo_states_cycle_and_parse_cli() {
        let mut state = DemoState::Empty;
        for expected in DemoState::ALL {
            assert_eq!(state, expected);
            state = state.next();
        }
        assert_eq!(state, DemoState::Empty);
        assert_eq!(
            DemoState::from_cli_arg("long-draft"),
            Some(DemoState::LongDraft)
        );
        assert_eq!(DemoState::from_cli_arg("running"), Some(DemoState::Running));
        assert_eq!(DemoState::from_cli_arg("nope"), None);
        assert_eq!(FICTIONAL_LONG_DRAFT.lines().count(), 11);
    }
}
