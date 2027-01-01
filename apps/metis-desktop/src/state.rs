//! Pure UI state rules for Phase 1A.
//!
//! Keeping key dispatch priority, local command filtering, reading-position
//! decisions and preview queue semantics here makes them unit-testable without
//! opening a GPUI window.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use metis_core::contracts::ImageAttachment;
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
    /// Close the enlarged image preview overlay.
    CloseImagePreview,
    /// Close the temporary card (translation or settings).
    CloseTemporaryCard,
    /// Discard the inline user prompt edit without hiding the window.
    CancelEditMessage,
    /// Hide the floating window.
    HideWindow,
}

/// Context used to resolve `Esc` priority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EscContext {
    pub ime_composing: bool,
    pub command_menu_open: bool,
    pub image_preview_open: bool,
    pub temporary_card_open: bool,
    pub edit_message_open: bool,
    pub ime_commit_guard: bool,
}

/// Esc consumption order:
/// IME composition -> command menu -> image preview -> temporary card -> edit card -> hide window.
pub fn resolve_esc(ctx: EscContext) -> EscOutcome {
    if ctx.ime_composing || ctx.ime_commit_guard {
        EscOutcome::ImeConsumed
    } else if ctx.command_menu_open {
        EscOutcome::CloseCommandMenu
    } else if ctx.image_preview_open {
        EscOutcome::CloseImagePreview
    } else if ctx.temporary_card_open {
        EscOutcome::CloseTemporaryCard
    } else if ctx.edit_message_open {
        EscOutcome::CancelEditMessage
    } else {
        EscOutcome::HideWindow
    }
}

/// State of the inline user prompt editor for one message bubble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditingUserMessage {
    pub session_id: String,
    pub message_id: String,
    pub original_content: String,
    pub attachments: Vec<ImageAttachment>,
    pub submitting: bool,
    pub request_id: u64,
}

/// Whether `Esc` should discard the inline user prompt edit right now.
/// While a revision is submitting the card must stay open so the backend
/// result (success or error) is never swallowed, matching the disabled
/// cancel button.
pub fn should_cancel_edit_on_esc(editing: Option<&EditingUserMessage>) -> bool {
    editing.is_some_and(|edit| !edit.submitting)
}

/// Whether any retained attachment is not an inline workspace reference
/// (i.e. pasted image or external file snapshot that survives text-only edits).
pub fn edit_has_non_workspace_attachments(attachments: &[ImageAttachment]) -> bool {
    attachments.iter().any(|attachment| {
        !matches!(
            attachment.source,
            Some(metis_core::FileSource::Workspace { .. })
        )
    })
}

/// Whether the edit card's primary resend button is enabled. Empty or
/// whitespace-only text is only submittable when non-workspace attachments
/// (images, external files) remain attached.
pub fn edit_can_submit(
    content: &str,
    has_non_workspace_attachments: bool,
    submitting: bool,
) -> bool {
    !submitting && (!content.trim().is_empty() || has_non_workspace_attachments)
}

/// Footer hint label for the inline edit card. At the 360px minimum window
/// width the full hint plus two buttons would crowd the footer, so bubbles
/// narrower than 320px use the short label.
pub fn edit_footer_hint(bubble_width: f32) -> &'static str {
    if bubble_width < 320.0 {
        "Enter 重发"
    } else {
        "Enter 重发 · Esc 取消"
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

/// Keyboard-focusable controls on the composer toolbar, in visual order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerToolbarControl {
    Plus,
    AccessMode,
    Workspace,
}

impl ComposerToolbarControl {
    pub const ORDER: [Self; 3] = [Self::Plus, Self::AccessMode, Self::Workspace];

    pub fn index(self) -> usize {
        match self {
            Self::Plus => 0,
            Self::AccessMode => 1,
            Self::Workspace => 2,
        }
    }

    pub fn next(self) -> Self {
        Self::ORDER[(self.index() + 1) % Self::ORDER.len()]
    }

    pub fn previous(self) -> Self {
        Self::ORDER[(self.index() + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }
}

/// Toolbar roving focus state. `None` means keyboard focus is in the composer
/// text input rather than on a toolbar control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolbarFocusState {
    focused: Option<ComposerToolbarControl>,
}

impl ToolbarFocusState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn focused(&self) -> Option<ComposerToolbarControl> {
        self.focused
    }

    pub fn is_focused(&self, control: ComposerToolbarControl) -> bool {
        self.focused == Some(control)
    }

    pub fn focus(&mut self, control: ComposerToolbarControl) {
        self.focused = Some(control);
    }

    pub fn clear(&mut self) {
        self.focused = None;
    }

    /// Tab / forward navigation. Enters the toolbar at Plus from the input and
    /// wraps between controls.
    pub fn focus_next(&mut self) {
        self.focused = Some(match self.focused {
            None => ComposerToolbarControl::Plus,
            Some(control) => control.next(),
        });
    }

    /// Shift+Tab / backward navigation. Enters the toolbar at Workspace from
    /// the input and wraps between controls.
    pub fn focus_previous(&mut self) {
        self.focused = Some(match self.focused {
            None => ComposerToolbarControl::Workspace,
            Some(control) => control.previous(),
        });
    }
}

/// Actions in the composer workspace menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMenuAction {
    /// Repair the current session in place when its original root is
    /// unavailable (explicit relocation, never an implicit replay).
    Relocate,
    /// Normal workspace change: in place before the first message, new session
    /// once history/queue/run exists.
    PickFolder,
    RestoreDefault,
}

impl WorkspaceMenuAction {
    pub const ORDER: [Self; 3] = [Self::Relocate, Self::PickFolder, Self::RestoreDefault];
    pub const RELOCATE_INDEX: usize = 0;
    pub const PICK_FOLDER_INDEX: usize = 1;
    pub const RESTORE_DEFAULT_INDEX: usize = 2;

    pub fn index(self) -> usize {
        match self {
            Self::Relocate => Self::RELOCATE_INDEX,
            Self::PickFolder => Self::PICK_FOLDER_INDEX,
            Self::RestoreDefault => Self::RESTORE_DEFAULT_INDEX,
        }
    }

    pub fn enabled(self, relocate_enabled: bool, restore_enabled: bool) -> bool {
        match self {
            Self::Relocate => relocate_enabled,
            Self::PickFolder => true,
            Self::RestoreDefault => restore_enabled,
        }
    }

    fn step(self, delta: usize, relocate_enabled: bool, restore_enabled: bool) -> Self {
        let len = Self::ORDER.len();
        let mut index = self.index();
        for _ in 0..len {
            index = if delta == 0 {
                (index + len - 1) % len
            } else {
                (index + 1) % len
            };
            let candidate = Self::ORDER[index];
            if candidate.enabled(relocate_enabled, restore_enabled) {
                return candidate;
            }
        }
        Self::PickFolder
    }

    pub fn next(self, relocate_enabled: bool, restore_enabled: bool) -> Self {
        self.step(1, relocate_enabled, restore_enabled)
    }

    pub fn previous(self, relocate_enabled: bool, restore_enabled: bool) -> Self {
        self.step(0, relocate_enabled, restore_enabled)
    }

    pub fn from_index(index: usize) -> Self {
        Self::ORDER.get(index).copied().unwrap_or(Self::PickFolder)
    }
}

/// Compact toolbar label for the active workspace.
pub fn workspace_display_label(
    root: &std::path::Path,
    is_default: bool,
    available: bool,
) -> String {
    if !available {
        return "工作区不可用".to_string();
    }
    if is_default {
        return "默认工作区".to_string();
    }
    root.file_name()
        .map(|name| name.to_string_lossy().trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| root.display().to_string())
}

/// Full-path tooltip for the workspace button, including unavailable hints.
pub fn workspace_tooltip(root: &std::path::Path, is_default: bool, available: bool) -> String {
    let path = root.display().to_string();
    if path.trim().is_empty() {
        return "选择会话工作区文件夹".to_string();
    }
    if !available {
        return format!(
            "{path}\n工作区不可用：文件夹不存在或无法访问，点击打开工作区菜单重新定位原工作区"
        );
    }
    if is_default {
        format!("当前工作区（默认）：{path}\n点击切换或选择文件夹")
    } else {
        format!("当前工作区：{path}\n点击切换或选择文件夹")
    }
}

/// Wrap a workspace path for the popup menu without dropping any characters.
/// Separators are preferred break points; extra-long segments break hard.
pub fn wrap_workspace_path(path: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(1);
    if path.chars().count() <= max_chars {
        return path.to_string();
    }
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in path.chars() {
        current.push(ch);
        if ch == '\\' || ch == '/' {
            segments.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_len = 0usize;
    for segment in segments {
        let segment_len = segment.chars().count();
        if line_len > 0 && line_len + segment_len > max_chars {
            lines.push(std::mem::take(&mut line));
            line_len = 0;
        }
        if segment_len > max_chars {
            for ch in segment.chars() {
                if line_len == max_chars {
                    lines.push(std::mem::take(&mut line));
                    line_len = 0;
                }
                line.push(ch);
                line_len += 1;
            }
        } else {
            line.push_str(&segment);
            line_len += segment_len;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines.join("\n")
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

/// Which directory a discovered skill was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSourceKind {
    MetisHome,
    SharedAgents,
    Custom,
}

impl SkillSourceKind {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::MetisHome => "Metis",
            Self::SharedAgents => "~/.agents",
            Self::Custom => "自定义",
        }
    }
}

/// One discovered skill shown in the slash menu and Settings panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMenuItem {
    pub name: String,
    pub description: String,
    pub source: SkillSourceKind,
    pub skill_file: String,
    pub skill_dir: String,
    pub enabled: bool,
    pub version: Option<String>,
    pub allowed_tools: Option<String>,
    pub has_references: bool,
    pub has_templates: bool,
    pub has_scripts: bool,
}

/// One long-term memory fact parsed from `MEMORY.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFactItem {
    pub raw_line: String,
    pub date: Option<String>,
    pub text: String,
}

/// One reversible entry from the memory change history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHistoryItem {
    pub id: String,
    pub time_label: String,
    pub actor_label: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub undoable: bool,
}

/// Complete view-model snapshot rendered by the Settings "记忆与技能" panel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemorySkillsSnapshot {
    pub skills: Vec<SkillMenuItem>,
    pub metis_skills_dir: String,
    pub shared_skills_dir: Option<String>,
    pub memory_facts: Vec<MemoryFactItem>,
    pub topic_files: Vec<String>,
    pub has_soul: bool,
    pub soul_path: String,
    pub memory_path: String,
    pub memory_dir: String,
    pub history: Vec<MemoryHistoryItem>,
    pub journal_files: Vec<String>,
    pub memory_journal_dir: String,
    pub soul_content: Option<String>,
    pub soul_line_count: usize,
}

/// One selectable model entry shown in `/model` and the composer switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMenuItem {
    pub provider_id: String,
    pub provider_name: String,
    pub endpoint: String,
    pub model_name: String,
    pub has_api_key: bool,
    pub active: bool,
}

/// Static commands for the memory, skills and model panels.
pub const MODEL_COMMAND: LocalCommandSpec = LocalCommandSpec {
    name: "/model",
    usage: "/model 关键词",
    description: "快速切换当前模型或管理服务商",
};

/// Action row appended to the `/model` browser to open the 「模型」 settings page.
pub const MODEL_SETTINGS_COMMAND: LocalCommandSpec = LocalCommandSpec {
    name: "/model-settings",
    usage: "设置",
    description: "打开「模型」设置页管理服务商与模型列表",
};

/// Static commands for the memory and skills panels.
pub const MEMORY_SKILL_COMMANDS: [LocalCommandSpec; 2] = [
    LocalCommandSpec {
        name: "/memory",
        usage: "/memory",
        description: "查看与管理长期记忆",
    },
    LocalCommandSpec {
        name: "/skills",
        usage: "/skills 关键词",
        description: "查看并搜索可用公共技能（~/.agents/skills）",
    },
];

/// Action row appended to the `/skills ` public skill browser to open the
/// 「记忆与技能」 settings page.
pub const SKILLS_SETTINGS_COMMAND: LocalCommandSpec = LocalCommandSpec {
    name: "/skills-settings",
    usage: "设置",
    description: "打开「记忆与技能」设置页管理目录",
};

/// A row in the unified slash menu: built-in command, matching session, model or skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashMenuEntry {
    Command(LocalCommandSpec),
    Session(ResumeSession),
    Model(ModelMenuItem),
    OpenModelSettings,
    Skill(SkillMenuItem),
    OpenSkillsSettings,
}

/// Filter built-in commands, `/resume` sessions, `/model` entries and
/// discovered skills for the current composer draft.
pub fn slash_menu_entries(
    input: &str,
    sessions: &[ResumeSession],
    skills: &[SkillMenuItem],
) -> Vec<SlashMenuEntry> {
    slash_menu_entries_with_models(input, sessions, skills, &[])
}

/// Filter built-in commands, `/resume` sessions, `/model` entries and
/// discovered skills for the current composer draft.
///
/// Ordering:
/// - bare `/` lists built-in commands (`/new`, `/resume`, `/model`, `/memory`,
///   `/skills`) first, then every `~/.metis/skills` skill; public
///   `~/.agents/skills` entries stay out of the top-level menu
/// - `/resume ...` keeps the classic `command_menu_entries` behavior
/// - `/model` and `/model <query>` browse configured models across all
///   providers and always end with the model settings shortcut
/// - `/skills ` and `/skills <query>` browse public skills (non-`MetisHome`)
///   and always end with the settings shortcut
/// - other drafts list prefix-matching commands, then `MetisHome` skills whose
///   name starts with the typed token, then ones whose description contains it
pub fn slash_menu_entries_with_models(
    input: &str,
    sessions: &[ResumeSession],
    skills: &[SkillMenuItem],
    models: &[ModelMenuItem],
) -> Vec<SlashMenuEntry> {
    if !input.starts_with('/') {
        return Vec::new();
    }
    if is_resume_command_input(input) {
        return command_menu_entries(input, sessions)
            .into_iter()
            .map(|entry| match entry {
                CommandEntry::Command(spec) => SlashMenuEntry::Command(spec),
                CommandEntry::Session(session) => SlashMenuEntry::Session(session),
            })
            .collect();
    }
    if is_model_command_input(input) {
        return model_browser_entries(input, models);
    }
    if is_skills_command_input(input) {
        return public_skills_browser_entries(input, skills);
    }
    let home_skills: Vec<&SkillMenuItem> = skills
        .iter()
        .filter(|skill| skill.source == SkillSourceKind::MetisHome && skill.enabled)
        .collect();
    let trimmed = input.trim();
    if trimmed == "/" {
        let mut entries: Vec<SlashMenuEntry> = LOCAL_COMMANDS
            .iter()
            .chain(std::iter::once(&MODEL_COMMAND))
            .chain(MEMORY_SKILL_COMMANDS.iter())
            .copied()
            .map(SlashMenuEntry::Command)
            .collect();
        entries.extend(home_skills.into_iter().cloned().map(SlashMenuEntry::Skill));
        return entries;
    }
    let remainder = input[1..].trim_start();
    let mut tokens = remainder.splitn(2, char::is_whitespace);
    let raw_name = tokens.next().unwrap_or("");
    if raw_name.is_empty() {
        return Vec::new();
    }
    let typed = raw_name.to_lowercase();
    let mut entries = Vec::new();
    for spec in LOCAL_COMMANDS
        .iter()
        .chain(std::iter::once(&MODEL_COMMAND))
        .chain(MEMORY_SKILL_COMMANDS.iter())
    {
        let command_name = spec.name.trim_start_matches('/');
        if command_name.to_lowercase().starts_with(&typed) {
            entries.push(SlashMenuEntry::Command(*spec));
        }
    }
    let mut name_matched: BTreeSet<&str> = BTreeSet::new();
    for skill in &home_skills {
        if skill.name.to_lowercase().starts_with(&typed) {
            name_matched.insert(skill.name.as_str());
            entries.push(SlashMenuEntry::Skill((*skill).clone()));
        }
    }
    for skill in &home_skills {
        if name_matched.contains(skill.name.as_str()) {
            continue;
        }
        if skill.description.to_lowercase().contains(&typed) {
            entries.push(SlashMenuEntry::Skill((*skill).clone()));
        }
    }
    entries
}

pub fn is_model_command_input(input: &str) -> bool {
    let trimmed = input.trim_start();
    let Some(prefix) = trimmed.get(..6) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("/model") {
        return false;
    }
    trimmed
        .get(6..)
        .unwrap_or("")
        .chars()
        .next()
        .is_none_or(char::is_whitespace)
}

/// Filter configured models for `/model` and `/model <query>`, ranking by
/// short-name prefix, full-name prefix, model substring, then provider match,
/// followed by the model settings action row.
pub fn filter_model_menu_items(models: &[ModelMenuItem], query: &str) -> Vec<ModelMenuItem> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return models.to_vec();
    }
    let mut ranked: Vec<(u8, usize, &ModelMenuItem)> = Vec::new();
    for (index, item) in models.iter().enumerate() {
        let short = model_short_name(&item.model_name, 128).to_lowercase();
        let full = item.model_name.to_lowercase();
        let provider = item.provider_name.to_lowercase();
        let endpoint = item.endpoint.to_lowercase();
        let rank = if short.starts_with(&needle) {
            0
        } else if full.starts_with(&needle) {
            1
        } else if full.contains(&needle) {
            2
        } else if provider.contains(&needle) || endpoint.contains(&needle) {
            3
        } else {
            continue;
        };
        ranked.push((rank, index, item));
    }
    ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
    ranked
        .into_iter()
        .map(|(_, _, item)| item.clone())
        .collect()
}

fn model_browser_entries(input: &str, models: &[ModelMenuItem]) -> Vec<SlashMenuEntry> {
    let trimmed = input.trim_start();
    let query = trimmed.get(6..).unwrap_or("").trim();
    let mut entries: Vec<SlashMenuEntry> = filter_model_menu_items(models, query)
        .into_iter()
        .map(SlashMenuEntry::Model)
        .collect();
    entries.push(SlashMenuEntry::OpenModelSettings);
    entries
}

fn is_resume_command_input(input: &str) -> bool {
    let Some(rest) = input.strip_prefix("/resume") else {
        return false;
    };
    rest.chars().next().is_none_or(char::is_whitespace)
}

fn is_skills_command_input(input: &str) -> bool {
    let Some(rest) = input.strip_prefix("/skills") else {
        return false;
    };
    rest.chars().next().is_some_and(char::is_whitespace)
}

/// Public skills offered inside `/skills <query>`: everything that does not
/// live in `~/.metis/skills`, ranked by name prefix, name substring and
/// description substring (all case-insensitive), followed by the settings row.
fn public_skills_browser_entries(input: &str, skills: &[SkillMenuItem]) -> Vec<SlashMenuEntry> {
    let query = input
        .strip_prefix("/skills")
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let public: Vec<&SkillMenuItem> = skills
        .iter()
        .filter(|skill| skill.source != SkillSourceKind::MetisHome && skill.enabled)
        .collect();
    let mut entries: Vec<SlashMenuEntry> = Vec::new();
    if query.is_empty() {
        entries.extend(public.into_iter().cloned().map(SlashMenuEntry::Skill));
    } else {
        let mut ranked: Vec<(u8, usize, &SkillMenuItem)> = Vec::new();
        for (index, skill) in public.iter().enumerate() {
            let name = skill.name.to_lowercase();
            let rank = if name.starts_with(&query) {
                0
            } else if name.contains(&query) {
                1
            } else if skill.description.to_lowercase().contains(&query) {
                2
            } else {
                continue;
            };
            ranked.push((rank, index, skill));
        }
        ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
        entries.extend(
            ranked
                .into_iter()
                .map(|(_, _, skill)| SlashMenuEntry::Skill((*skill).clone())),
        );
    }
    entries.push(SlashMenuEntry::OpenSkillsSettings);
    entries
}

/// Recognize a `/skill-name [request]` invocation at the start of the input.
///
/// Built-in command names always win over a skill with the same name, `//`
/// escapes the slash, and mid-sentence slashes never trigger. Both Metis-home
/// and public (`~/.agents/skills`) skills are recognized.
pub fn parse_skill_invocation<'a>(
    input: &'a str,
    skills: &'a [SkillMenuItem],
) -> Option<(&'a SkillMenuItem, &'a str)> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') || trimmed.starts_with("//") {
        return None;
    }
    let body = &trimmed[1..];
    let (raw_name, rest) = match body.find(char::is_whitespace) {
        Some(index) => (&body[..index], &body[index..]),
        None => (body, ""),
    };
    if raw_name.is_empty() {
        return None;
    }
    let lower = raw_name.to_lowercase();
    let builtin_conflict = LOCAL_COMMANDS
        .iter()
        .chain(std::iter::once(&MODEL_COMMAND))
        .chain(MEMORY_SKILL_COMMANDS.iter())
        .any(|spec| spec.name.trim_start_matches('/').to_lowercase() == lower)
        || SKILLS_SETTINGS_COMMAND
            .name
            .trim_start_matches('/')
            .eq_ignore_ascii_case(&lower)
        || MODEL_SETTINGS_COMMAND
            .name
            .trim_start_matches('/')
            .eq_ignore_ascii_case(&lower);
    if builtin_conflict {
        return None;
    }
    let skill = skills
        .iter()
        .find(|skill| skill.enabled && skill.name.to_lowercase() == lower)?;
    Some((skill, rest.trim()))
}

/// Build the user message sent when a `/skill` invocation is submitted.
pub fn format_skill_invocation_prompt(skill: &SkillMenuItem, user_request: &str) -> String {
    let request = user_request.trim();
    let skill_file = skill.skill_file.trim();
    let name = skill.name.trim();
    if request.is_empty() {
        format!(
            "请先使用 builtin__read_file 读取技能文件 `{skill_file}`（技能：{name}），然后说明该技能的作用以及如何应用。"
        )
    } else {
        format!(
            "请先使用 builtin__read_file 读取技能文件 `{skill_file}`（技能：{name}），严格按其中的说明完成以下请求：\n\n{request}"
        )
    }
}

/// Collapse whitespace and newlines into single spaces, then truncate to at
/// most `max_chars` characters with a trailing `…`.
pub fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let max_chars = max_chars.max(1);
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut short: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    short.push('…');
    short
}

/// Visual preview states selectable from the "more" menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoState {
    Empty,
    Resume,
    LongDraft,
    Running,
    Images,
    About,
}

impl DemoState {
    pub const ALL: [DemoState; 6] = [
        DemoState::Empty,
        DemoState::Resume,
        DemoState::LongDraft,
        DemoState::Running,
        DemoState::Images,
        DemoState::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DemoState::Empty => "空会话",
            DemoState::Resume => "续聊",
            DemoState::LongDraft => "长草稿",
            DemoState::Running => "运行中",
            DemoState::Images => "图片附件",
            DemoState::About => "关于",
        }
    }

    pub fn next(self) -> Self {
        match self {
            DemoState::Empty => DemoState::Resume,
            DemoState::Resume => DemoState::LongDraft,
            DemoState::LongDraft => DemoState::Running,
            DemoState::Running => DemoState::Images,
            DemoState::Images => DemoState::About,
            DemoState::About => DemoState::Empty,
        }
    }

    pub fn from_cli_arg(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "empty" | "0" => Some(DemoState::Empty),
            "resume" | "continuation" | "1" => Some(DemoState::Resume),
            "long-draft" | "longdraft" | "draft" | "2" => Some(DemoState::LongDraft),
            "running" | "streaming" | "3" => Some(DemoState::Running),
            "images" | "image" | "attachments" | "4" => Some(DemoState::Images),
            "about" | "5" => Some(DemoState::About),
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
    pub attachments: Vec<ImageAttachment>,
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
            attachments: Vec::new(),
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
            attachments: Vec::new(),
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
            attachments: Vec::new(),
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

/// Accept every delta immediately, but request at most one repaint between
/// two GPUI renders. A translation and a chat can share that repaint.
#[derive(Default)]
pub struct StreamRefresh {
    pending: bool,
    chat_changed: bool,
}

impl StreamRefresh {
    pub fn chat_delta(&mut self, messages: &mut [DisplayMessage], id: &str, delta: &str) -> bool {
        let Some(message) = messages.iter_mut().rev().find(|m| m.id == id) else {
            return false;
        };
        message.content.push_str(delta);
        message.streaming = true;
        self.chat_changed = true;
        self.request()
    }

    pub fn request(&mut self) -> bool {
        !std::mem::replace(&mut self.pending, true)
    }

    /// Return whether chat scroll position needs attention on this render.
    pub fn begin_render(&mut self) -> bool {
        std::mem::take(self).chat_changed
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
    fn toolbar_focus_cycles_in_visual_order_and_wraps() {
        let mut focus = ToolbarFocusState::new();
        assert_eq!(focus.focused(), None);
        focus.focus_next();
        assert!(focus.is_focused(ComposerToolbarControl::Plus));
        focus.focus_next();
        assert!(focus.is_focused(ComposerToolbarControl::AccessMode));
        focus.focus_next();
        assert!(focus.is_focused(ComposerToolbarControl::Workspace));
        focus.focus_next();
        assert!(focus.is_focused(ComposerToolbarControl::Plus));

        focus.focus_previous();
        assert!(focus.is_focused(ComposerToolbarControl::Workspace));
        focus.focus_previous();
        assert!(focus.is_focused(ComposerToolbarControl::AccessMode));
        focus.focus_previous();
        assert!(focus.is_focused(ComposerToolbarControl::Plus));
        assert_eq!(
            ComposerToolbarControl::Plus.previous(),
            ComposerToolbarControl::Workspace
        );
        focus.clear();
        assert_eq!(focus.focused(), None);
        focus.focus_previous();
        assert!(focus.is_focused(ComposerToolbarControl::Workspace));
    }

    #[test]
    fn workspace_menu_navigation_skips_disabled_actions() {
        // Unavailable root: relocate and pick are enabled, restore is disabled.
        assert_eq!(
            WorkspaceMenuAction::Relocate.next(true, false),
            WorkspaceMenuAction::PickFolder
        );
        assert_eq!(
            WorkspaceMenuAction::PickFolder.next(true, false),
            WorkspaceMenuAction::Relocate
        );
        assert_eq!(
            WorkspaceMenuAction::Relocate.previous(true, false),
            WorkspaceMenuAction::PickFolder
        );
        // Available root: relocate is hidden/disabled; pick <-> restore.
        assert_eq!(
            WorkspaceMenuAction::PickFolder.next(false, true),
            WorkspaceMenuAction::RestoreDefault
        );
        assert_eq!(
            WorkspaceMenuAction::RestoreDefault.next(false, true),
            WorkspaceMenuAction::PickFolder
        );
        assert_eq!(
            WorkspaceMenuAction::PickFolder.previous(false, true),
            WorkspaceMenuAction::RestoreDefault
        );
        assert_eq!(
            WorkspaceMenuAction::PickFolder.next(false, false),
            WorkspaceMenuAction::PickFolder
        );
        assert_eq!(
            WorkspaceMenuAction::PickFolder.previous(false, false),
            WorkspaceMenuAction::PickFolder
        );
        // Relocate disabled (available root or active run) is skipped as well.
        assert_eq!(
            WorkspaceMenuAction::Relocate.next(false, false),
            WorkspaceMenuAction::PickFolder
        );
        assert_eq!(
            WorkspaceMenuAction::Relocate.previous(false, false),
            WorkspaceMenuAction::PickFolder
        );
        assert_eq!(
            WorkspaceMenuAction::from_index(WorkspaceMenuAction::RELOCATE_INDEX),
            WorkspaceMenuAction::Relocate
        );
        assert_eq!(
            WorkspaceMenuAction::from_index(WorkspaceMenuAction::PICK_FOLDER_INDEX),
            WorkspaceMenuAction::PickFolder
        );
        assert_eq!(
            WorkspaceMenuAction::from_index(WorkspaceMenuAction::RESTORE_DEFAULT_INDEX),
            WorkspaceMenuAction::RestoreDefault
        );
        assert_eq!(
            WorkspaceMenuAction::from_index(99),
            WorkspaceMenuAction::PickFolder
        );
    }

    #[test]
    fn workspace_labels_and_tooltips_cover_default_custom_and_unavailable() {
        let default_root = std::path::Path::new(r"C:\Users\demo\.metis\workspace");
        assert_eq!(
            workspace_display_label(default_root, true, true),
            "默认工作区"
        );
        let custom_root = std::path::Path::new(r"C:\Projects\alpha");
        assert_eq!(workspace_display_label(custom_root, false, true), "alpha");
        assert_eq!(
            workspace_display_label(custom_root, false, false),
            "工作区不可用"
        );
        let default_tip = workspace_tooltip(default_root, true, true);
        assert!(default_tip.contains(&default_root.display().to_string()));
        assert!(default_tip.contains("默认"));
        let custom_tip = workspace_tooltip(custom_root, false, true);
        assert!(custom_tip.contains(&custom_root.display().to_string()));
        let missing_tip = workspace_tooltip(custom_root, false, false);
        assert!(missing_tip.contains(&custom_root.display().to_string()));
        assert!(missing_tip.contains("工作区不可用"));
        assert!(!missing_tip.contains("默认"));
        assert_eq!(
            workspace_tooltip(std::path::Path::new(""), false, false),
            "选择会话工作区文件夹"
        );
    }

    #[test]
    fn wrap_workspace_path_prefers_separators_and_hard_breaks_long_segments() {
        assert_eq!(wrap_workspace_path(r"C:\a\b", 20), r"C:\a\b");
        let wrapped = wrap_workspace_path(r"C:\Projects\metis-desktop", 20);
        assert_eq!(wrapped, "C:\\Projects\\\nmetis-desktop");
        // Every original character is preserved in order.
        let path = r"C:\Users\demo\very-long-segment-without-breaks\workspace";
        let wrapped = wrap_workspace_path(path, 14);
        for line in wrapped.lines() {
            assert!(line.chars().count() <= 14, "line too long: {line}");
        }
        let joined = wrapped.replace('\n', "");
        assert_eq!(joined, path);
        let hard = wrap_workspace_path("abcdefghijkl", 5);
        assert_eq!(hard, "abcde\nfghij\nkl");
    }

    #[test]
    fn esc_priority_prefers_ime_then_menu_then_card_then_hide() {
        assert_eq!(
            resolve_esc(EscContext {
                ime_composing: true,
                command_menu_open: true,
                image_preview_open: false,
                temporary_card_open: true,
                edit_message_open: true,
                ime_commit_guard: false,
            }),
            EscOutcome::ImeConsumed
        );
        assert_eq!(
            resolve_esc(EscContext {
                ime_composing: false,
                command_menu_open: true,
                image_preview_open: true,
                temporary_card_open: true,
                edit_message_open: true,
                ime_commit_guard: false,
            }),
            EscOutcome::CloseCommandMenu
        );
        assert_eq!(
            resolve_esc(EscContext {
                ime_composing: false,
                command_menu_open: false,
                image_preview_open: false,
                temporary_card_open: true,
                edit_message_open: true,
                ime_commit_guard: false,
            }),
            EscOutcome::CloseTemporaryCard
        );
        assert_eq!(
            resolve_esc(EscContext {
                image_preview_open: true,
                temporary_card_open: true,
                edit_message_open: true,
                ..Default::default()
            }),
            EscOutcome::CloseImagePreview
        );
        assert_eq!(
            resolve_esc(EscContext {
                edit_message_open: true,
                ..Default::default()
            }),
            EscOutcome::CancelEditMessage
        );
        assert_eq!(
            resolve_esc(EscContext {
                edit_message_open: true,
                ime_commit_guard: true,
                ..Default::default()
            }),
            EscOutcome::ImeConsumed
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
    fn edit_esc_submit_gate_and_footer_hint_rules() {
        use metis_core::FileSource;

        let mut editing = EditingUserMessage {
            session_id: "s1".into(),
            message_id: "u1".into(),
            original_content: "原提问".into(),
            attachments: Vec::new(),
            submitting: false,
            request_id: 1,
        };
        // Idle edit card: Esc cancels the edit (and never reaches HideWindow
        // because `edit_message_open` resolves to `CancelEditMessage`).
        assert!(should_cancel_edit_on_esc(Some(&editing)));
        assert_eq!(
            resolve_esc(EscContext {
                edit_message_open: true,
                ..Default::default()
            }),
            EscOutcome::CancelEditMessage
        );
        // Submitting edit card: Esc is swallowed so backend errors/success
        // for this request are not discarded; the card must not resolve to
        // `HideWindow` either (`edit_message_open` stays true).
        editing.submitting = true;
        assert!(!should_cancel_edit_on_esc(Some(&editing)));
        assert_eq!(
            resolve_esc(EscContext {
                edit_message_open: true,
                ..Default::default()
            }),
            EscOutcome::CancelEditMessage
        );
        assert!(!should_cancel_edit_on_esc(None));

        // Attachment classification: workspace refs are stripped when their
        // token disappears; pasted images and external files remain.
        let workspace_att = ImageAttachment {
            source: Some(FileSource::Workspace {
                root: std::path::PathBuf::from("C:/ws"),
                relative: "src/main.rs".into(),
            }),
            id: "ws-1".into(),
            number: 1,
            mime_type: "application/x-metis-reference".into(),
            width: 0,
            height: 0,
            bytes: Vec::new(),
            reference: None,
        };
        let image_att = ImageAttachment {
            source: None,
            id: "img-1".into(),
            number: 1,
            mime_type: "image/png".into(),
            width: 10,
            height: 10,
            bytes: vec![1],
            reference: None,
        };
        let external_att = ImageAttachment {
            source: Some(FileSource::External("notes.txt".into())),
            id: "ext-1".into(),
            number: 2,
            mime_type: "text/plain".into(),
            width: 0,
            height: 0,
            bytes: b"hello".to_vec(),
            reference: None,
        };
        assert!(!edit_has_non_workspace_attachments(&[]));
        assert!(!edit_has_non_workspace_attachments(std::slice::from_ref(
            &workspace_att
        )));
        assert!(edit_has_non_workspace_attachments(&[
            workspace_att.clone(),
            image_att.clone()
        ]));
        assert!(edit_has_non_workspace_attachments(std::slice::from_ref(
            &external_att
        )));

        // Resend button enabled state.
        assert!(edit_can_submit("修订内容", false, false));
        assert!(!edit_can_submit("", false, false));
        assert!(!edit_can_submit("   \n ", false, false));
        assert!(edit_can_submit("", true, false));
        assert!(edit_can_submit("   ", true, false));
        assert!(!edit_can_submit("修订内容", true, true));
        assert!(!edit_can_submit("", true, true));

        // Footer hint label across minimum, threshold and default widths.
        // 360px window: bubble is (360 - 40) * 0.88 = 281.6px (< 320px), and its
        // inner text width is 281.6 - 26 = 255.6px.
        assert_eq!(edit_footer_hint(255.6), "Enter 重发");
        assert_eq!(edit_footer_hint(319.99), "Enter 重发");
        assert_eq!(edit_footer_hint(320.0), "Enter 重发 · Esc 取消");
        assert_eq!(edit_footer_hint(387.2), "Enter 重发 · Esc 取消");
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
    fn one_refresh_per_render_preserves_every_delta_and_translation_scroll_rules() {
        let mut gate = StreamRefresh::default();
        let mut rows = vec![
            DisplayMessage::user("q", "问题"),
            DisplayMessage::assistant("a", ""),
        ];
        assert!(!gate.chat_delta(&mut rows, "missing", "stale"));
        assert!(gate.request()); // translation first
        assert!(!gate.begin_render());
        for frame in 0..32 {
            for i in 0..16 {
                assert_eq!(gate.chat_delta(&mut rows, "a", "字🙂"), i == 0);
                assert!(!gate.request()); // translation can share this repaint
            }
            assert_eq!(rows[1].content, "字🙂".repeat((frame + 1) * 16));
            assert!(gate.begin_render());
        }
        assert!(rows[1].streaming);
        assert_eq!(rows[0].content, "问题");
        assert!(gate.request());
        assert!(!gate.chat_delta(&mut rows, "a", "结尾"));
        assert!(gate.begin_render());
        assert!(!gate.begin_render());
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
        assert_eq!(DemoState::from_cli_arg("about"), Some(DemoState::About));
        assert_eq!(DemoState::from_cli_arg("5"), Some(DemoState::About));
        assert_eq!(DemoState::About.label(), "关于");
        assert_eq!(DemoState::from_cli_arg("nope"), None);
        assert_eq!(FICTIONAL_LONG_DRAFT.lines().count(), 11);
    }

    fn sample_skills() -> Vec<SkillMenuItem> {
        vec![
            SkillMenuItem {
                name: "pdf-tools".into(),
                description: "Extract tables from PDF files".into(),
                source: SkillSourceKind::MetisHome,
                skill_file: "/home/.metis/skills/pdf-tools/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
            SkillMenuItem {
                name: "docx".into(),
                description: "Create and convert PDF or Word documents".into(),
                source: SkillSourceKind::SharedAgents,
                skill_file: "/home/.agents/skills/docx/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
            SkillMenuItem {
                name: "resume-helper".into(),
                description: "Polish a resume".into(),
                source: SkillSourceKind::Custom,
                skill_file: "/tmp/skills/resume-helper/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
        ]
    }

    #[test]
    fn skill_source_badges_and_default_snapshot() {
        assert_eq!(SkillSourceKind::MetisHome.badge_label(), "Metis");
        assert_eq!(SkillSourceKind::SharedAgents.badge_label(), "~/.agents");
        assert_eq!(SkillSourceKind::Custom.badge_label(), "自定义");
        let snapshot = MemorySkillsSnapshot::default();
        assert!(snapshot.skills.is_empty());
        assert!(snapshot.memory_facts.is_empty());
        assert!(snapshot.history.is_empty());
        assert!(!snapshot.has_soul);
        assert_eq!(MEMORY_SKILL_COMMANDS.len(), 2);
        assert_eq!(MEMORY_SKILL_COMMANDS[0].name, "/memory");
        assert_eq!(MEMORY_SKILL_COMMANDS[0].description, "查看与管理长期记忆");
        assert_eq!(MEMORY_SKILL_COMMANDS[1].name, "/skills");
        assert_eq!(MEMORY_SKILL_COMMANDS[1].usage, "/skills 关键词");
        assert_eq!(
            MEMORY_SKILL_COMMANDS[1].description,
            "查看并搜索可用公共技能（~/.agents/skills）"
        );
        assert_eq!(SKILLS_SETTINGS_COMMAND.name, "/skills-settings");
        assert_eq!(SKILLS_SETTINGS_COMMAND.usage, "设置");
        assert_eq!(
            SKILLS_SETTINGS_COMMAND.description,
            "打开「记忆与技能」设置页管理目录"
        );
    }

    #[test]
    fn slash_menu_bare_slash_lists_builtin_commands_then_metis_skills_only() {
        let sessions = fictional_resume_sessions();
        let skills = sample_skills();
        let entries = slash_menu_entries("/", &sessions, &skills);
        assert_eq!(entries.len(), 5 + 1);
        assert!(matches!(&entries[0], SlashMenuEntry::Command(c) if c.name == "/new"));
        assert!(matches!(&entries[1], SlashMenuEntry::Command(c) if c.name == "/resume"));
        assert!(matches!(&entries[2], SlashMenuEntry::Command(c) if c.name == "/model"));
        assert!(matches!(&entries[3], SlashMenuEntry::Command(c) if c.name == "/memory"));
        assert!(matches!(&entries[4], SlashMenuEntry::Command(c) if c.name == "/skills"));
        assert!(matches!(&entries[5], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));
        // Public ~/.agents/skills and custom skills must never leak into `/`.
        assert!(
            entries
                .iter()
                .all(|entry| !matches!(entry, SlashMenuEntry::Skill(s) if s.name != "pdf-tools"))
        );
        // Bare slash with trailing whitespace behaves the same.
        assert_eq!(slash_menu_entries("/  ", &sessions, &skills), entries);
    }

    #[test]
    fn slash_menu_model_browser_filters_by_model_and_provider() {
        let sessions = fictional_resume_sessions();
        let skills = sample_skills();
        let models = vec![
            ModelMenuItem {
                provider_id: "local".into(),
                provider_name: "本地代理".into(),
                endpoint: "http://127.0.0.1:3425/v1".into(),
                model_name: "opencode-go/deepseek-v4.1-flash".into(),
                has_api_key: true,
                active: true,
            },
            ModelMenuItem {
                provider_id: "local".into(),
                provider_name: "本地代理".into(),
                endpoint: "http://127.0.0.1:3425/v1".into(),
                model_name: "opencode-go/claude-sonnet-4".into(),
                has_api_key: true,
                active: false,
            },
            ModelMenuItem {
                provider_id: "openai".into(),
                provider_name: "OpenAI".into(),
                endpoint: "https://api.openai.com/v1".into(),
                model_name: "gpt-4.1".into(),
                has_api_key: true,
                active: false,
            },
        ];

        // Prefix `/mo` matches `/model` command.
        let prefix = slash_menu_entries_with_models("/mo", &sessions, &skills, &models);
        assert_eq!(prefix.len(), 1);
        assert!(matches!(&prefix[0], SlashMenuEntry::Command(c) if c.name == "/model"));

        // `/model` and `/model ` list all models plus settings row.
        let all = slash_menu_entries_with_models("/model", &sessions, &skills, &models);
        assert_eq!(all.len(), 4);
        assert!(matches!(&all[0], SlashMenuEntry::Model(m) if m.active));
        assert!(matches!(&all[3], SlashMenuEntry::OpenModelSettings));
        assert_eq!(
            slash_menu_entries_with_models("/model ", &sessions, &skills, &models),
            all
        );

        // Short-name match works across vendor prefix (`opencode-go/deepseek-...`).
        let deep = slash_menu_entries_with_models("/model deep", &sessions, &skills, &models);
        assert_eq!(deep.len(), 2);
        assert!(matches!(&deep[0], SlashMenuEntry::Model(m) if m.model_name.contains("deepseek")));
        assert!(matches!(&deep[1], SlashMenuEntry::OpenModelSettings));

        // Provider name match works too.
        let by_provider =
            slash_menu_entries_with_models("/model openai", &sessions, &skills, &models);
        assert_eq!(by_provider.len(), 2);
        assert!(matches!(&by_provider[0], SlashMenuEntry::Model(m) if m.model_name == "gpt-4.1"));

        // No match still keeps settings reachable.
        let none =
            slash_menu_entries_with_models("/model nonexistent", &sessions, &skills, &models);
        assert_eq!(none.len(), 1);
        assert!(matches!(&none[0], SlashMenuEntry::OpenModelSettings));

        // Regression: multi-byte UTF-8 text crossing byte offset 6 must never panic.
        assert!(!is_model_command_input("Metis的配置文件有什么特别的吗？"));
        assert!(!is_model_command_input("你好世界"));
        assert!(!is_model_command_input("/model的"));
        assert!(is_model_command_input("/MoDeL"));
        assert!(is_model_command_input("  /MoDeL deepseek"));
    }

    #[test]
    fn slash_menu_filters_builtin_commands_by_prefix() {
        let sessions = fictional_resume_sessions();
        let skills = sample_skills();

        let new_only = slash_menu_entries("/ne", &sessions, &skills);
        assert_eq!(new_only.len(), 1);
        assert!(matches!(&new_only[0], SlashMenuEntry::Command(c) if c.name == "/new"));

        let memory_only = slash_menu_entries("/mem", &sessions, &skills);
        assert_eq!(memory_only.len(), 1);
        assert!(matches!(&memory_only[0], SlashMenuEntry::Command(c) if c.name == "/memory"));

        let skills_only = slash_menu_entries("/skills", &sessions, &skills);
        assert_eq!(skills_only.len(), 1);
        assert!(matches!(&skills_only[0], SlashMenuEntry::Command(c) if c.name == "/skills"));

        assert!(slash_menu_entries("/zzz", &sessions, &skills).is_empty());
        assert!(slash_menu_entries("普通消息 /memory", &sessions, &skills).is_empty());
        assert!(slash_menu_entries(" /memory", &sessions, &skills).is_empty());
    }

    #[test]
    fn slash_menu_prefix_filter_excludes_public_and_custom_skills() {
        let sessions = fictional_resume_sessions();
        let skills = sample_skills();

        // "docx" is SharedAgents and "resume-helper" is Custom: neither may
        // appear in the top-level slash menu.
        assert!(slash_menu_entries("/docx", &sessions, &skills).is_empty());
        assert!(slash_menu_entries("/resume-helper", &sessions, &skills).is_empty());

        // A Metis-home skill still matches by name prefix and description.
        let exact = slash_menu_entries("/pdf-tools", &sessions, &skills);
        assert_eq!(exact.len(), 1);
        assert!(matches!(&exact[0], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));

        let upper = slash_menu_entries("/TABLES", &sessions, &skills);
        assert_eq!(upper.len(), 1);
        assert!(matches!(&upper[0], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));

        let mixed = slash_menu_entries("/PDF-T", &sessions, &skills);
        assert_eq!(mixed.len(), 1);
        assert!(matches!(&mixed[0], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));
    }

    #[test]
    fn slash_menu_orders_name_prefix_before_description_matches() {
        let sessions = fictional_resume_sessions();
        let skills = vec![
            SkillMenuItem {
                name: "alpha".into(),
                description: "contains PDF converter".into(),
                source: SkillSourceKind::MetisHome,
                skill_file: "/home/.metis/skills/alpha/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
            SkillMenuItem {
                name: "pdf-tools".into(),
                description: "name prefix".into(),
                source: SkillSourceKind::MetisHome,
                skill_file: "/home/.metis/skills/pdf-tools/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
        ];

        let entries = slash_menu_entries("/pdf", &sessions, &skills);
        assert_eq!(entries.len(), 2);
        assert!(matches!(&entries[0], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));
        assert!(matches!(&entries[1], SlashMenuEntry::Skill(s) if s.name == "alpha"));

        // The exact name match is not duplicated by the description pass.
        let exact = slash_menu_entries("/pdf-tools", &sessions, &skills);
        assert_eq!(exact.len(), 1);
        assert!(matches!(&exact[0], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));
    }

    #[test]
    fn slash_menu_skills_browser_lists_public_skills_then_settings() {
        let sessions = fictional_resume_sessions();
        let skills = sample_skills();

        // Empty query lists every non-MetisHome skill, then the settings row.
        let all = slash_menu_entries("/skills ", &sessions, &skills);
        assert_eq!(all.len(), 3);
        assert!(matches!(&all[0], SlashMenuEntry::Skill(s) if s.name == "docx"));
        assert!(matches!(&all[1], SlashMenuEntry::Skill(s) if s.name == "resume-helper"));
        assert!(matches!(&all[2], SlashMenuEntry::OpenSkillsSettings));

        // Name prefix match.
        let by_name = slash_menu_entries("/skills docx", &sessions, &skills);
        assert_eq!(by_name.len(), 2);
        assert!(matches!(&by_name[0], SlashMenuEntry::Skill(s) if s.name == "docx"));
        assert!(matches!(&by_name[1], SlashMenuEntry::OpenSkillsSettings));

        // Description match, case-insensitive.
        let by_description = slash_menu_entries("/skills POLISH", &sessions, &skills);
        assert_eq!(by_description.len(), 2);
        assert!(
            matches!(&by_description[0], SlashMenuEntry::Skill(s) if s.name == "resume-helper")
        );
        assert!(matches!(
            &by_description[1],
            SlashMenuEntry::OpenSkillsSettings
        ));

        // Even with no matches the settings row keeps Settings reachable.
        let no_match = slash_menu_entries("/skills 不存在", &sessions, &skills);
        assert_eq!(no_match.len(), 1);
        assert!(matches!(&no_match[0], SlashMenuEntry::OpenSkillsSettings));

        // Metis-home skills never appear inside the public browser either.
        let pdf = slash_menu_entries("/skills pdf-tools", &sessions, &skills);
        assert_eq!(pdf.len(), 1);
        assert!(matches!(&pdf[0], SlashMenuEntry::OpenSkillsSettings));
    }

    #[test]
    fn slash_menu_skills_query_orders_prefix_substring_then_description() {
        let sessions = fictional_resume_sessions();
        let skills = vec![
            SkillMenuItem {
                name: "other".into(),
                description: "handles PDF export".into(),
                source: SkillSourceKind::SharedAgents,
                skill_file: "/home/.agents/skills/other/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
            SkillMenuItem {
                name: "my-pdf".into(),
                description: "substring match".into(),
                source: SkillSourceKind::SharedAgents,
                skill_file: "/home/.agents/skills/my-pdf/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
            SkillMenuItem {
                name: "pdf-tools".into(),
                description: "prefix match".into(),
                source: SkillSourceKind::SharedAgents,
                skill_file: "/home/.agents/skills/pdf-tools/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
        ];

        let entries = slash_menu_entries("/skills pdf", &sessions, &skills);
        assert_eq!(entries.len(), 4);
        assert!(matches!(&entries[0], SlashMenuEntry::Skill(s) if s.name == "pdf-tools"));
        assert!(matches!(&entries[1], SlashMenuEntry::Skill(s) if s.name == "my-pdf"));
        assert!(matches!(&entries[2], SlashMenuEntry::Skill(s) if s.name == "other"));
        assert!(matches!(&entries[3], SlashMenuEntry::OpenSkillsSettings));
    }

    #[test]
    fn slash_menu_resume_keeps_command_menu_behavior() {
        let sessions = fictional_resume_sessions();
        let mut skills = sample_skills();
        skills.push(SkillMenuItem {
            name: "resume-helper".into(),
            description: "Polish a resume (Metis home)".into(),
            source: SkillSourceKind::MetisHome,
            skill_file: "/home/.metis/skills/resume-helper/SKILL.md".into(),
            skill_dir: String::new(),
            enabled: true,
            version: None,
            allowed_tools: None,
            has_references: false,
            has_templates: false,
            has_scripts: false,
        });

        let all = slash_menu_entries("/resume", &sessions, &skills);
        assert_eq!(all.len(), 1 + sessions.len());
        assert!(matches!(&all[0], SlashMenuEntry::Command(c) if c.name == "/resume"));
        assert!(
            all[1..]
                .iter()
                .all(|entry| matches!(entry, SlashMenuEntry::Session(_)))
        );

        let search = slash_menu_entries("/resume FOF", &sessions, &skills);
        assert_eq!(search.len(), 1);
        assert!(matches!(&search[0], SlashMenuEntry::Session(s) if s.id == "session-fof"));

        assert!(slash_menu_entries("/resume 不存在", &sessions, &skills).is_empty());

        // A Metis-home skill whose name merely starts with "resume" still completes.
        let skill_entry = slash_menu_entries("/resume-helper", &sessions, &skills);
        assert_eq!(skill_entry.len(), 1);
        assert!(matches!(&skill_entry[0], SlashMenuEntry::Skill(s) if s.name == "resume-helper"));
    }

    #[test]
    fn parse_skill_invocation_matches_name_and_rest() {
        let skills = sample_skills();

        let (skill, rest) = parse_skill_invocation("/pdf-tools extract tables", &skills).unwrap();
        assert_eq!(skill.name, "pdf-tools");
        assert_eq!(rest, "extract tables");

        let (skill, rest) = parse_skill_invocation("  /PDF-TOOLS", &skills).unwrap();
        assert_eq!(skill.name, "pdf-tools");
        assert_eq!(rest, "");

        let (skill, rest) = parse_skill_invocation("/Docx 合并  两个文档 \n", &skills).unwrap();
        assert_eq!(skill.name, "docx");
        assert_eq!(rest, "合并  两个文档");
        assert_eq!(skill.source, SkillSourceKind::SharedAgents);
    }

    #[test]
    fn parse_skill_invocation_accepts_metis_home_and_public_skills() {
        let skills = sample_skills();
        for (input, expected) in [
            ("/pdf-tools", "pdf-tools"),
            ("/docx", "docx"),
            ("/resume-helper", "resume-helper"),
        ] {
            let (skill, rest) = parse_skill_invocation(input, &skills).expect("recognized");
            assert_eq!(skill.name, expected);
            assert_eq!(rest, "");
        }
    }

    #[test]
    fn parse_skill_invocation_rejects_builtins_and_non_invocations() {
        let skills = vec![
            SkillMenuItem {
                name: "memory".into(),
                description: "fake memory skill".into(),
                source: SkillSourceKind::Custom,
                skill_file: "/tmp/memory/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
            SkillMenuItem {
                name: "pdf-tools".into(),
                description: "Extract tables from PDF files".into(),
                source: SkillSourceKind::MetisHome,
                skill_file: "/home/.metis/skills/pdf-tools/SKILL.md".into(),
                skill_dir: String::new(),
                enabled: true,
                version: None,
                allowed_tools: None,
                has_references: false,
                has_templates: false,
                has_scripts: false,
            },
        ];

        assert!(parse_skill_invocation("/new hello", &skills).is_none());
        assert!(parse_skill_invocation("/resume", &skills).is_none());
        assert!(parse_skill_invocation("/memory list", &skills).is_none());
        assert!(parse_skill_invocation("/skills", &skills).is_none());
        assert!(parse_skill_invocation("/skills-settings", &skills).is_none());
        assert!(parse_skill_invocation("/unknown args", &skills).is_none());
        assert!(parse_skill_invocation("hello /pdf-tools", &skills).is_none());
        assert!(parse_skill_invocation("//pdf-tools", &skills).is_none());
        assert!(parse_skill_invocation("/", &skills).is_none());
        assert!(parse_skill_invocation("", &skills).is_none());
    }

    #[test]
    fn format_skill_invocation_prompt_reads_file_first() {
        let skills = sample_skills();
        let skill = &skills[0];

        let prompt = format_skill_invocation_prompt(skill, "  提取第三页表格  ");
        assert!(prompt.contains("builtin__read_file"));
        assert!(prompt.contains(skill.skill_file.as_str()));
        assert!(prompt.contains("提取第三页表格"));
        assert!(prompt.contains(skill.name.as_str()));

        let empty = format_skill_invocation_prompt(skill, "   ");
        assert!(empty.contains("builtin__read_file"));
        assert!(empty.contains(skill.skill_file.as_str()));
        assert!(!empty.contains("提取第三页表格"));
    }

    #[test]
    fn truncate_single_line_collapses_whitespace_and_truncates_safely() {
        assert_eq!(truncate_single_line("", 10), "");
        assert_eq!(truncate_single_line("   \n\t  ", 10), "");
        assert_eq!(
            truncate_single_line("  第一行\n\n第二行\t 第三列  ", 40),
            "第一行 第二行 第三列"
        );
        assert_eq!(truncate_single_line("short text", 20), "short text");
        assert_eq!(truncate_single_line("exactly ten", 11), "exactly ten");

        let cut = truncate_single_line("abcdefghij", 5);
        assert_eq!(cut, "abcd…");
        assert_eq!(cut.chars().count(), 5);

        // Multi-byte characters never panic and stay on a char boundary.
        let cjk = truncate_single_line("记忆与技能面板测试文字", 4);
        assert_eq!(cjk, "记忆与…");
        assert_eq!(cjk.chars().count(), 4);
        assert_eq!(truncate_single_line("记忆与技能", 1), "…");
        assert_eq!(truncate_single_line("abc def", 0), "…");
    }

    #[test]
    fn disabled_skills_are_hidden_from_menus_and_invocation() {
        let sessions: Vec<ResumeSession> = Vec::new();
        let mut skills = sample_skills();
        skills[0].enabled = false;
        skills[1].enabled = false;

        let bare = slash_menu_entries("/", &sessions, &skills);
        assert!(bare.iter().any(|entry| matches!(
            entry,
            SlashMenuEntry::Command(spec) if spec.name == "/skills"
        )));
        assert!(
            !bare
                .iter()
                .any(|entry| matches!(entry, SlashMenuEntry::Skill(_)))
        );
        assert!(slash_menu_entries("/pdf", &sessions, &skills).is_empty());

        let shared = slash_menu_entries("/skills ", &sessions, &skills);
        assert!(!shared.iter().any(|entry| matches!(
            entry,
            SlashMenuEntry::Skill(skill) if skill.name == "docx"
        )));
        assert!(
            shared
                .iter()
                .any(|entry| matches!(entry, SlashMenuEntry::OpenSkillsSettings))
        );
        assert!(
            slash_menu_entries("/skills docx", &sessions, &skills)
                .iter()
                .all(|entry| !matches!(
                    entry,
                    SlashMenuEntry::Skill(skill) if skill.name == "docx"
                ))
        );

        assert!(parse_skill_invocation("/pdf-tools extract", &skills).is_none());
        assert!(parse_skill_invocation("/PDF-TOOLS extract", &skills).is_none());
        assert!(parse_skill_invocation("/docx merge", &skills).is_none());

        skills[0].enabled = true;
        skills[1].enabled = true;
        assert!(parse_skill_invocation("/pdf-tools extract", &skills).is_some());
        assert!(parse_skill_invocation("/docx merge", &skills).is_some());
    }
}
