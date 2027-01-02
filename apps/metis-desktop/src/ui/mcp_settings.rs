//! MCP settings: multi-server list with immediate enable switches, add/edit
//! detail drafts with explicit Streamable HTTP endpoint, token clearing and
//! tool authorization delegated to `mcp_tools.rs`.

use std::collections::{HashMap, HashSet};

use super::settings_ui::{
    ButtonTone, NoticeTone, action_button_shell, caption, card, entry, footer, heading, lines,
    link, notice_line, row, scroll_body, toggle_switch,
};
use super::text_layout;
use super::*;
use crate::backend::{
    McpEnvInput, McpSettingsInput, McpStateView, McpTestReport, McpView, parse_tool_list,
};
use gpui::{Div, Hsla};
use icons::UiIcon;
use metis_core::{ImportedMcpServer, McpImportIssue, McpTransportKind, parse_mcp_servers_json};

use metis_core::MAGPIE_MCP_URL;

const DEFAULT_MCP_NAME: &str = "magpie";
const MAGPIE_DOCS_URL: &str = "https://usemagpie.ai/docs/zh/mcp-router";

fn normalize_mcp_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_MCP_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

fn push_identity_part(buf: &mut Vec<u8>, part: &str) {
    buf.extend_from_slice(part.len().to_string().as_bytes());
    buf.push(b':');
    buf.extend_from_slice(part.as_bytes());
    buf.push(b'|');
}

fn fnv1a_identity(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Non-reversible FNV-1a digest of the full execution identity (HTTP URL, or
/// stdio command + exact argv + cwd + env keys and values). Digests only mean
/// target structs never hold secret values and its `Debug` cannot leak them.
fn input_identity(input: &McpSettingsInput) -> u64 {
    let mut buf = Vec::new();
    match input.transport {
        McpTransportKind::Http => {
            buf.push(1);
            push_identity_part(&mut buf, input.endpoint.trim());
        }
        McpTransportKind::Stdio => {
            buf.push(2);
            push_identity_part(&mut buf, input.command.trim());
            for arg in &input.args {
                push_identity_part(&mut buf, arg);
            }
            push_identity_part(&mut buf, input.cwd.trim());
            for row in &input.env {
                push_identity_part(&mut buf, row.key.trim());
                push_identity_part(&mut buf, &row.value);
            }
        }
    }
    fnv1a_identity(&buf)
}

fn view_identity(view: &McpView) -> u64 {
    let input = McpSettingsInput {
        transport: view.transport,
        endpoint: view.endpoint.clone(),
        command: view.command.clone(),
        args: view.args.clone(),
        cwd: view.cwd.clone(),
        env: view
            .env
            .iter()
            .map(|env| McpEnvInput {
                key: env.key.clone(),
                value: String::new(),
            })
            .collect(),
        ..McpSettingsInput::default()
    };
    input_identity(&input)
}

/// Discovered catalogs are cached per saved server and execution identity so
/// a draft test can never leak tools into another server's saved cache.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CatalogKey {
    server: String,
    identity: u64,
}

impl CatalogKey {
    fn from_view(view: &McpView) -> Self {
        Self {
            server: view.server_name.clone(),
            identity: view_identity(view),
        }
    }
}

/// Normalized `(server name, execution identity)` a test or displayed catalog
/// belongs to. Late reports for a previous command/argv/cwd/URL are ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CatalogTarget {
    name: String,
    identity: u64,
}

impl CatalogTarget {
    fn from_input(input: &McpSettingsInput) -> Self {
        Self {
            name: normalize_mcp_name(&input.server_name),
            identity: input_identity(input),
        }
    }

    #[cfg(test)]
    fn from_draft(name: &str, endpoint: &str) -> Self {
        Self::from_input(&McpSettingsInput {
            server_name: name.to_string(),
            endpoint: endpoint.to_string(),
            ..McpSettingsInput::default()
        })
    }

    fn cache_key(&self) -> CatalogKey {
        CatalogKey {
            server: self.name.clone(),
            identity: self.identity,
        }
    }
}

#[derive(Clone, Debug)]
struct TestTarget {
    target: CatalogTarget,
    cache_key: Option<CatalogKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CatalogDiff {
    added: usize,
    removed: usize,
}

/// How a connection test ended, keeping "connected but not authorized yet"
/// and "connected with missing whitelist tools" distinct from failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestOutcome {
    Connected,
    ConnectedNoAuthorized,
    MissingTools(usize),
    Failed,
}

impl TestOutcome {
    fn accepts_catalog(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

fn classify_mcp_test(report: &McpTestReport) -> TestOutcome {
    // Older/alternate backend revisions reported `ok = false` when the
    // whitelist was empty or pointed at missing tools even though discovery
    // succeeded and `catalog` is populated. A non-empty catalog proves the
    // server answered, so such reports are still usable; an empty one stays a
    // failed connection/refresh.
    if !report.ok {
        if report.catalog.is_empty() {
            return TestOutcome::Failed;
        }
        return match &report.state {
            McpStateView::Degraded {
                missing_whitelist, ..
            } if !missing_whitelist.is_empty() => {
                TestOutcome::MissingTools(missing_whitelist.len())
            }
            McpStateView::Connected { allowed_tools, .. } if !allowed_tools.is_empty() => {
                TestOutcome::Connected
            }
            _ => TestOutcome::ConnectedNoAuthorized,
        };
    }
    match &report.state {
        McpStateView::Connected { allowed_tools, .. } => {
            if allowed_tools.is_empty() {
                TestOutcome::ConnectedNoAuthorized
            } else {
                TestOutcome::Connected
            }
        }
        McpStateView::Degraded {
            missing_whitelist,
            allowed_tools,
            ..
        } => {
            if !missing_whitelist.is_empty() {
                TestOutcome::MissingTools(missing_whitelist.len())
            } else if allowed_tools.is_empty() {
                TestOutcome::ConnectedNoAuthorized
            } else {
                TestOutcome::Connected
            }
        }
        _ => TestOutcome::Connected,
    }
}

fn catalog_diff(old: &[(String, String)], new: &[(String, String)]) -> CatalogDiff {
    let old_names: HashSet<&str> = old.iter().map(|(name, _)| name.as_str()).collect();
    let new_names: HashSet<&str> = new.iter().map(|(name, _)| name.as_str()).collect();
    CatalogDiff {
        added: new_names.difference(&old_names).count(),
        removed: old_names.difference(&new_names).count(),
    }
}

fn validate_selected_tools(selected: &[String]) -> Result<(), String> {
    for name in selected {
        let parsed = parse_tool_list(name);
        if parsed.len() != 1 || parsed.first().map(String::as_str) != Some(name.as_str()) {
            return Err(format!(
                "已选工具「{name}」无法安全还原为单个白名单名称（可能包含空白或分隔符），请先移除不可用名称"
            ));
        }
    }
    Ok(())
}

fn should_auto_refresh_on_open(view: &McpView, cached: bool) -> bool {
    matches!(view.status, McpStateView::Connected { .. }) && !cached
}

fn report_applies_to_target(tested: &CatalogTarget, current: &CatalogTarget) -> bool {
    tested == current
}

fn catalog_belongs_to(origin: Option<&CatalogTarget>, current: &CatalogTarget) -> bool {
    origin == Some(current)
}

/// A test only writes to a saved server's cache when it targets that exact
/// saved server/endpoint with no credential change; temporary drafts never do.
fn env_rows_match_saved(rows: &[McpEnvInput], saved_env: &[crate::backend::McpEnvView]) -> bool {
    if rows.iter().any(|row| !row.value.is_empty()) {
        return false;
    }
    let mut row_keys: Vec<&str> = rows.iter().map(|row| row.key.trim()).collect();
    row_keys.sort_unstable();
    row_keys.dedup();
    let mut saved_keys: Vec<&str> = saved_env.iter().map(|env| env.key.as_str()).collect();
    saved_keys.sort_unstable();
    row_keys == saved_keys
}

fn catalog_cache_key(
    original: Option<&str>,
    saved_view: Option<&McpView>,
    input: &McpSettingsInput,
) -> Option<CatalogKey> {
    let original = original?;
    let saved = saved_view?;
    if saved.server_name != original || saved.transport != input.transport {
        return None;
    }
    if normalize_mcp_name(&input.server_name) != saved.server_name {
        return None;
    }
    match input.transport {
        McpTransportKind::Http => {
            if input.endpoint.trim() != saved.endpoint.trim() {
                return None;
            }
            if !input.bearer_token.trim().is_empty() || input.clear_token {
                return None;
            }
        }
        McpTransportKind::Stdio => {
            if input.command.trim() != saved.command.trim()
                || input.args != saved.args
                || input.cwd.trim() != saved.cwd.trim()
                || !env_rows_match_saved(&input.env, &saved.env)
            {
                return None;
            }
        }
    }
    Some(CatalogKey::from_view(saved))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LeaveTo {
    #[default]
    Home,
    Exit,
    Tab(SettingsTab),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Popup {
    #[default]
    None,
    Options,
    Delete,
    Leave(LeaveTo),
    ImportJson,
    TrustTest,
    TrustEnable,
}

/// Editable configuration signature used to detect real server changes
/// without reacting to status-only snapshot updates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct McpSignature {
    name: String,
    transport: McpTransportKind,
    endpoint: String,
    has_token: bool,
    command: String,
    args: Vec<String>,
    cwd: String,
    env_keys: Vec<String>,
    env_has_values: Vec<bool>,
    tools: Vec<String>,
    enabled: bool,
}

impl McpSignature {
    fn from_view(view: &McpView) -> Self {
        Self {
            name: view.server_name.clone(),
            transport: view.transport,
            endpoint: view.endpoint.trim().to_string(),
            has_token: view.has_token,
            command: view.command.trim().to_string(),
            args: view.args.clone(),
            cwd: view.cwd.trim().to_string(),
            env_keys: sorted_env_keys(view.env.iter().map(|env| env.key.as_str())),
            env_has_values: sorted_env_flags(
                view.env
                    .iter()
                    .map(|env| (env.key.as_str(), env.has_value))
                    .collect(),
            ),
            tools: normalized_tools(&view.allowed_tools),
            enabled: view.enabled,
        }
    }
}

fn sorted_env_keys<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut keys: Vec<String> = keys.map(str::to_string).collect();
    keys.sort();
    keys
}

fn sorted_env_flags(mut pairs: Vec<(&str, bool)>) -> Vec<bool> {
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs.into_iter().map(|(_, flag)| flag).collect()
}

fn normalized_tools(tools: &[String]) -> Vec<String> {
    let mut out: Vec<String> = tools
        .iter()
        .map(|tool| tool.trim().to_string())
        .filter(|tool| !tool.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Tracks the single in-flight connection test so late results from an older
/// request id or a previous target can never overwrite current state.
#[derive(Debug, Default)]
pub(super) struct TestGate {
    active: Option<u64>,
}

impl TestGate {
    pub(super) fn begin(&mut self, request_id: u64) {
        self.active = Some(request_id);
    }

    pub(super) fn accept(&mut self, request_id: u64) -> bool {
        if self.active == Some(request_id) {
            self.active = None;
            true
        } else {
            false
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.active = None;
    }

    pub(super) fn pending(&self) -> bool {
        self.active.is_some()
    }
}

#[derive(Default)]
pub(super) struct Panel {
    pub(super) detail: bool,
    pub(super) popup: Popup,
    pub(super) reveal: bool,
    pub(super) reveal_env: bool,
    pub(super) transport: McpTransportKind,
    pub(super) arg_count: usize,
    pub(super) env_count: usize,
    pub(super) saving: bool,
    leave_after_save: Option<LeaveTo>,
    clear_token: bool,
    pub(super) disabled_expanded: bool,
    /// Optimistic target for the single in-flight row switch.
    toggle_pending: Option<(String, bool)>,
    baseline: Option<McpSignature>,
    awaiting_snapshot: bool,
    catalogs: HashMap<CatalogKey, Vec<(String, String)>>,
    catalog_origin: Option<CatalogTarget>,
    catalog_diff: Option<CatalogDiff>,
    pending_test: Option<TestTarget>,
    pending_delete: Option<String>,
    pending_save: Option<McpSettingsInput>,
    import_candidates: Vec<ImportedMcpServer>,
    import_issues: Vec<McpImportIssue>,
    import_selected: Option<usize>,
    pending_trust_name: Option<String>,
}

impl Panel {
    pub fn accepts(&self, field: FieldId) -> bool {
        if self.saving {
            return false;
        }
        if self.popup == Popup::ImportJson {
            return field == FieldId::McpImportJson;
        }
        if self.popup != Popup::None || !self.detail {
            return false;
        }
        if !matches!(
            field,
            FieldId::McpServerName
                | FieldId::McpEndpoint
                | FieldId::McpToken
                | FieldId::McpAllowedTools
                | FieldId::McpCommand
                | FieldId::McpCwd
                | FieldId::McpArg(_)
                | FieldId::McpEnvKey(_)
                | FieldId::McpEnvValue(_)
        ) {
            return false;
        }
        match field.mcp_dynamic_index() {
            Some((0, index)) => index < self.arg_count,
            Some((1, index)) | Some((2, index)) => index < self.env_count,
            _ => true,
        }
    }
}

fn icon(kind: UiIcon) -> AnyElement {
    icons::render_ui_icon(kind, 20., 14., text_secondary())
}

fn form_label(label: impl Into<String>) -> Div {
    div()
        .text_size(px(13.0))
        .font_family(UI_FONT)
        .text_color(text_primary())
        .child(label.into())
}

/// Glyph-measured ellipsis using the real text system so long strings end at a
/// character boundary with `…` instead of hard-clipping half a glyph (GPUI's
/// `.truncate()` skips re-truncating nowrap text measured under MaxContent).
fn ellipsize_to_width(window: &Window, text: &str, budget: f32, color: Hsla) -> String {
    let budget = budget.max(24.0);
    let width_of = |s: &str| -> f32 {
        let runs = text_layout::uniform_runs(s, gpui::font(UI_FONT), color);
        window
            .text_system()
            .shape_text(s.to_string().into(), px(12.0), &runs, None, None)
            .ok()
            .and_then(|mut lines| {
                if lines.is_empty() {
                    None
                } else {
                    Some(lines.remove(0))
                }
            })
            .map(|line| f32::from(line.width()))
            .unwrap_or(0.0)
    };
    if width_of(text) <= budget {
        return text.to_string();
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(ix, _)| ix)
        .chain(std::iter::once(text.len()))
        .collect();
    let (mut lo, mut hi) = (0usize, boundaries.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if width_of(&format!("{}…", &text[..boundaries[mid]])) <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    format!("{}…", &text[..boundaries[lo]])
}

/// Kinsoku-wrapped caption built on `text_layout` so CJK commas/closers never
/// start a visual line (`text_layout` shapes real glyph advances and applies
/// the shared `compute_wrap_breaks` rules).
fn kinsoku_text(text: &str, color: Hsla, wrap_width: f32, window: &Window) -> Div {
    let runs = text_layout::uniform_runs(text, gpui::font(UI_FONT), color);
    let layout = text_layout::layout_text(
        window,
        text.to_string().into(),
        px(12.),
        &runs,
        px(wrap_width.max(80.0)),
        px(18.),
    );
    let mut col = div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .font_family(UI_FONT)
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(color);
    for entry in &layout.entries {
        let slice = &text[entry.start..entry.end];
        col = col.child(
            div()
                .w_full()
                .h(px(18.))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(if slice.is_empty() {
                    " ".to_string()
                } else {
                    slice.to_string()
                }),
        );
    }
    col
}

fn kinsoku_notice(text: &str, tone: NoticeTone, wrap_width: f32, window: &Window) -> Div {
    let color = match tone {
        NoticeTone::Info => text_secondary(),
        NoticeTone::Error => danger(),
        NoticeTone::Warning => warning(),
    };
    kinsoku_text(text, color, wrap_width, window).flex_none()
}

fn short_status_label(status: &McpStateView) -> &'static str {
    match status {
        McpStateView::NotConfigured => "未配置",
        McpStateView::Disconnected => "未连接",
        McpStateView::Connecting => "连接中…",
        McpStateView::Connected { .. } => "已连接",
        McpStateView::Degraded { .. } => "降级",
        McpStateView::AwaitingTrust => "待确认运行",
    }
}

fn status_color(status: &McpStateView) -> Hsla {
    match status {
        McpStateView::Connected { .. } => success(),
        McpStateView::Degraded { .. } => danger(),
        McpStateView::Connecting | McpStateView::AwaitingTrust => warning(),
        McpStateView::NotConfigured | McpStateView::Disconnected => text_muted(),
    }
}

/// `(authorized, total)` where total comes from the live status when
/// connected, otherwise from the cached discovered catalog for the server.
fn tool_counts(view: &McpView, cached: Option<&Vec<(String, String)>>) -> (usize, Option<usize>) {
    let authorized = view.allowed_tools.len();
    let total = match &view.status {
        McpStateView::Connected {
            advertised_count, ..
        } if *advertised_count > 0 => Some(*advertised_count),
        _ => cached
            .map(|catalog| catalog.len())
            .filter(|count| *count > 0),
    };
    (authorized, total)
}

fn counts_label(authorized: usize, total: Option<usize>) -> String {
    match total {
        Some(total) => format!("已授权 {authorized}/{total}"),
        None => format!("已授权 {authorized} · 未获取"),
    }
}

fn leave_save_label(to: LeaveTo) -> &'static str {
    match to {
        LeaveTo::Home => "保存并返回",
        LeaveTo::Exit => "保存并关闭",
        LeaveTo::Tab(_) => "保存并切换",
    }
}

/// Only Streamable HTTP endpoints are supported.
fn validate_http_endpoint(endpoint: &str) -> Result<(), String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err("请填写 MCP HTTP Endpoint URL（例如 http://127.0.0.1:8787/mcp）".to_string());
    }
    if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
        return Err("仅支持 Streamable HTTP：Endpoint 需以 http:// 或 https:// 开头".to_string());
    }
    Ok(())
}

impl MetisView {
    // ----- State transitions -------------------------------------------------

    fn clear_mcp_test_state(&mut self) {
        self.mcp_test_gate.invalidate();
        self.mcp_panel.pending_test = None;
        self.mcp_test_result = None;
    }

    fn clear_mcp_catalog_display(&mut self) {
        self.mcp_catalog.clear();
        self.mcp_panel.catalog_origin = None;
        self.mcp_panel.catalog_diff = None;
        self.mcp_expanded.clear();
        self.mcp_only_selected = false;
    }

    fn clear_saved_catalogs_for_original(&mut self) {
        if let Some(original) = self.mcp_original.as_deref() {
            self.mcp_panel
                .catalogs
                .retain(|key, _| key.server != original);
        }
    }

    fn invalidate_mcp_catalog(&mut self, drop_saved_cache: bool) {
        self.clear_mcp_catalog_display();
        self.clear_mcp_test_state();
        if drop_saved_cache {
            self.clear_saved_catalogs_for_original();
        }
    }

    fn current_mcp_target(&self) -> CatalogTarget {
        CatalogTarget::from_input(&self.mcp_settings_input())
    }

    pub(super) fn mcp_dynamic_field_in_use(&self, kind: u8, index: usize) -> bool {
        if !self.mcp_panel.detail
            || self.mcp_panel.transport != McpTransportKind::Stdio
            || self.mcp_panel.popup != Popup::None
        {
            return false;
        }
        let count = if kind == 0 {
            self.mcp_panel.arg_count
        } else {
            self.mcp_panel.env_count
        };
        index < count
    }

    /// Close the active MCP popup (Esc, close button, backdrop click, or
    /// post-action close) and wipe transient secret material held by the JSON
    /// import box and candidate list.
    pub(super) fn close_mcp_popup(&mut self) {
        let closing = self.mcp_panel.popup;
        self.mcp_panel.popup = Popup::None;
        if closing == Popup::None {
            return;
        }
        self.set_field_text(FieldId::McpImportJson, "");
        self.mcp_panel.import_candidates.clear();
        self.mcp_panel.import_issues.clear();
        self.mcp_panel.import_selected = None;
        self.mcp_panel.pending_trust_name = None;
        self.settings_error = None;
        if closing == Popup::ImportJson {
            self.settings_info = None;
        }
        if self.active_field == FieldId::McpImportJson
            || (!self.field_accepts_input(self.active_field)
                && self.active_field != FieldId::Composer)
        {
            self.active_field = if self.mcp_panel.detail {
                FieldId::McpServerName
            } else {
                FieldId::Composer
            };
        }
    }

    fn clear_mcp_dynamic_fields(&mut self, from_arg: usize, from_env: usize) {
        for index in from_arg..FieldId::MAX_MCP_EDIT_ROWS {
            self.set_field_text(FieldId::McpArg(index), "");
        }
        for index in from_env..FieldId::MAX_MCP_EDIT_ROWS {
            self.set_field_text(FieldId::McpEnvKey(index), "");
            self.set_field_text(FieldId::McpEnvValue(index), "");
        }
    }

    fn reset_mcp_draft(&mut self) {
        self.clear_mcp_dynamic_fields(0, 0);
        self.mcp_panel.reveal = false;
        self.mcp_panel.reveal_env = false;
        self.mcp_panel.transport = McpTransportKind::Http;
        self.mcp_panel.arg_count = 0;
        self.mcp_panel.env_count = 0;
        self.mcp_panel.import_candidates.clear();
        self.mcp_panel.import_issues.clear();
        self.mcp_panel.import_selected = None;
        self.mcp_panel.pending_trust_name = None;
        self.mcp_panel.clear_token = false;
        self.mcp_panel.baseline = None;
        self.mcp_panel.awaiting_snapshot = false;
        self.mcp_panel.pending_save = None;
        self.mcp_panel.pending_delete = None;
        self.mcp_panel.leave_after_save = None;
        self.mcp_original = None;
        self.mcp_selected.clear();
        self.clear_mcp_catalog_display();
        self.clear_mcp_test_state();
        self.set_field_text(FieldId::McpServerName, "");
        self.set_field_text(FieldId::McpEndpoint, "");
        self.set_field_text(FieldId::McpToken, "");
        self.set_field_text(FieldId::McpAllowedTools, "");
        self.set_field_text(FieldId::McpCommand, "");
        self.set_field_text(FieldId::McpCwd, "");
        self.set_field_text(FieldId::McpImportJson, "");
        self.mcp_enabled_input = true;
    }

    /// Clear every MCP draft/test state while leaving settings open.
    pub(super) fn mcp_reset_inactive(&mut self) {
        self.reset_mcp_draft();
        self.mcp_panel.detail = false;
        self.mcp_panel.popup = Popup::None;
        self.mcp_panel.saving = false;
        self.mcp_panel.disabled_expanded = self
            .snapshot
            .mcp_servers
            .iter()
            .any(|view| !view.enabled && view.endpoint == MAGPIE_MCP_URL);
        self.mcp_panel.toggle_pending = None;
    }

    pub(super) fn open_mcp_home(&mut self) {
        self.mcp_reset_inactive();
        self.settings_dirty = false;
        self.settings_error = None;
        self.settings_info = None;
        self.active_field = FieldId::Composer;
    }

    fn mcp_load_view(&mut self, view: &McpView) {
        self.mcp_panel.transport = view.transport;
        self.mcp_panel.arg_count = view.args.len().min(FieldId::MAX_MCP_EDIT_ROWS);
        self.mcp_panel.env_count = view.env.len().min(FieldId::MAX_MCP_EDIT_ROWS);
        self.clear_mcp_dynamic_fields(self.mcp_panel.arg_count, self.mcp_panel.env_count);
        self.set_field_text(FieldId::McpServerName, &view.server_name);
        self.set_field_text(FieldId::McpEndpoint, &view.endpoint);
        self.set_field_text(FieldId::McpCommand, &view.command);
        self.set_field_text(FieldId::McpCwd, &view.cwd);
        for (index, arg) in view.args.iter().take(self.mcp_panel.arg_count).enumerate() {
            self.set_field_text(FieldId::McpArg(index), arg);
        }
        for (index, env) in view.env.iter().take(self.mcp_panel.env_count).enumerate() {
            self.set_field_text(FieldId::McpEnvKey(index), &env.key);
            self.set_field_text(FieldId::McpEnvValue(index), "");
        }
        self.set_field_text(FieldId::McpToken, "");
        self.set_field_text(FieldId::McpAllowedTools, "");
        self.mcp_selected = view.allowed_tools.clone();
        let cache_key = CatalogKey::from_view(view);
        let cached = self.mcp_panel.catalogs.get(&cache_key).cloned();
        let has_cached = cached.is_some();
        self.mcp_catalog = cached.unwrap_or_default();
        self.mcp_panel.catalog_origin = if has_cached {
            Some(CatalogTarget {
                name: view.server_name.clone(),
                identity: cache_key.identity,
            })
        } else {
            None
        };
        self.mcp_panel.catalog_diff = None;
        self.mcp_expanded.clear();
        self.mcp_only_selected = false;
        self.mcp_panel.reveal = false;
        self.mcp_panel.reveal_env = false;
        self.mcp_panel.clear_token = false;
        self.mcp_enabled_input = view.enabled;
        self.mcp_panel.baseline = Some(McpSignature::from_view(view));
        self.mcp_panel.awaiting_snapshot = false;
        self.clear_mcp_test_state();
    }

    pub(super) fn open_mcp_detail(
        &mut self,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mcp_panel.saving {
            return;
        }
        let mut auto_refresh = false;
        if let Some(name) = name {
            let Some(view) = self
                .snapshot
                .mcp_servers
                .iter()
                .find(|view| view.server_name == name)
                .cloned()
            else {
                return;
            };
            let cached = self
                .mcp_panel
                .catalogs
                .contains_key(&CatalogKey::from_view(&view));
            auto_refresh = should_auto_refresh_on_open(&view, cached);
            self.reset_mcp_draft();
            self.mcp_panel.detail = true;
            self.mcp_panel.popup = Popup::None;
            self.mcp_panel.saving = false;
            self.mcp_original = Some(name.clone());
            self.mcp_load_view(&view);
            if let Some((pending_name, pending_enabled)) = &self.mcp_panel.toggle_pending
                && pending_name == &name
            {
                self.mcp_enabled_input = *pending_enabled;
            }
            self.active_field = match view.transport {
                McpTransportKind::Http => FieldId::McpEndpoint,
                McpTransportKind::Stdio => FieldId::McpCommand,
            };
        } else {
            self.reset_mcp_draft();
            self.mcp_panel.detail = true;
            self.mcp_panel.popup = Popup::None;
            self.mcp_panel.saving = false;
            self.mcp_enabled_input = true;
            self.active_field = FieldId::McpServerName;
        }
        self.settings_dirty = false;
        self.settings_error = None;
        self.settings_info = None;
        window.focus(&self.focus_handle);
        if auto_refresh {
            self.mcp_run_test(cx);
        }
        cx.notify();
    }

    pub(super) fn sync_mcp_fields_from_snapshot(&mut self) {
        if self.settings_tab != SettingsTab::Mcp || self.settings_dirty || !self.mcp_panel.detail {
            return;
        }
        let Some(original) = self.mcp_original.clone() else {
            // New-server drafts are local until Save.
            return;
        };
        let view = self
            .snapshot
            .mcp_servers
            .iter()
            .find(|view| view.server_name == original)
            .cloned();
        match view {
            Some(view) => {
                let signature = McpSignature::from_view(&view);
                if self.mcp_panel.awaiting_snapshot {
                    // Ignore snapshots captured before the just-finished save;
                    // adopt the first one that matches the saved draft.
                    if self.mcp_panel.baseline.as_ref() == Some(&signature) {
                        self.mcp_load_view(&view);
                    }
                } else if self.mcp_panel.baseline.as_ref() != Some(&signature) {
                    self.mcp_load_view(&view);
                }
            }
            None => {
                if !self.mcp_panel.awaiting_snapshot {
                    self.open_mcp_home();
                }
            }
        }
    }

    pub(super) fn mcp_leave_to(&mut self, to: LeaveTo) {
        self.mcp_reset_inactive();
        self.settings_dirty = false;
        self.settings_error = None;
        self.settings_info = None;
        match to {
            LeaveTo::Home => {
                self.settings_tab = SettingsTab::Mcp;
                self.active_field = FieldId::Composer;
            }
            LeaveTo::Tab(tab) => {
                self.settings_tab = tab;
                self.active_field = tab.active_field();
                if tab == SettingsTab::MemorySkills {
                    self.set_field_text(FieldId::MemoryFactInput, "");
                    self.refresh_memory_skills_state();
                }
                self.sync_settings_fields_from_snapshot();
            }
            LeaveTo::Exit => {
                self.close_temporary_card();
            }
        }
    }

    pub(super) fn mcp_settings_back(&mut self, to: LeaveTo) {
        if self.mcp_panel.saving {
            return;
        }
        if self.mcp_panel.popup != Popup::None {
            self.close_mcp_popup();
            return;
        }
        if self.mcp_panel.detail {
            if self.mcp_changed() {
                self.mcp_panel.popup = Popup::Leave(to);
            } else {
                self.mcp_leave_to(to);
            }
        } else if to == LeaveTo::Exit {
            self.close_temporary_card();
        }
    }

    pub(super) fn mcp_try_switch_tab(&mut self, tab: SettingsTab) {
        if self.mcp_panel.saving {
            return;
        }
        if self.mcp_panel.detail && self.mcp_changed() {
            self.mcp_panel.popup = Popup::Leave(LeaveTo::Tab(tab));
        } else {
            self.mcp_leave_to(LeaveTo::Tab(tab));
        }
    }

    pub(super) fn mcp_after_field_changed(&mut self, field: FieldId) {
        if self.settings_tab != SettingsTab::Mcp {
            return;
        }
        if field == FieldId::McpImportJson {
            if self.mcp_panel.popup == Popup::ImportJson {
                self.settings_error = None;
            }
            return;
        }
        if !self.mcp_panel.detail || self.mcp_panel.popup != Popup::None {
            return;
        }
        // The tool search box only filters the local directory; it never
        // changes the draft or invalidates an in-flight test.
        if field == FieldId::McpAllowedTools {
            return;
        }
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info = None;
        match field {
            FieldId::McpToken => {
                if !self.state(FieldId::McpToken).content.is_empty() {
                    self.mcp_panel.clear_token = false;
                }
                self.invalidate_mcp_catalog(true);
            }
            FieldId::McpEndpoint => {
                let had_authorized = !self.mcp_selected.is_empty();
                let had_token_input = !self.state(FieldId::McpToken).content.is_empty();
                let had_clear_token = self.mcp_panel.clear_token;
                let had_catalog =
                    !self.mcp_catalog.is_empty() || self.mcp_panel.catalog_origin.is_some();
                let saved_token = self.mcp_saved_has_token();
                // Grants and typed credentials belong to the old endpoint;
                // never carry them over silently to a new target.
                self.mcp_selected.clear();
                self.set_field_text(FieldId::McpToken, "");
                self.mcp_panel.reveal = false;
                self.mcp_panel.clear_token = false;
                self.invalidate_mcp_catalog(true);
                if had_authorized || had_token_input || had_clear_token || saved_token {
                    self.settings_info = Some(
                        "Endpoint 已更改：原 Token 与已选工具不会沿用，请重新填写并测试连接"
                            .to_string(),
                    );
                } else if had_catalog {
                    self.settings_info =
                        Some("Endpoint 已更改：工具目录已清空，请重新测试连接".to_string());
                }
            }
            FieldId::McpCommand | FieldId::McpCwd | FieldId::McpArg(_) => {
                let had_tools = !self.mcp_selected.is_empty();
                // Execution identity changed: invalidate old whitelist, cached
                // catalog, test state and any in-flight result immediately.
                self.mcp_selected.clear();
                self.invalidate_mcp_catalog(true);
                if had_tools {
                    self.settings_info = Some(
                        "命令或参数已更改：旧工具白名单、目录与测试结果已失效，请重新确认并测试连接"
                            .to_string(),
                    );
                } else {
                    self.settings_info =
                        Some("命令、参数或目录变更后需重新确认才能运行".to_string());
                }
            }
            FieldId::McpEnvKey(_) | FieldId::McpEnvValue(_) => {
                let had_tools = !self.mcp_selected.is_empty();
                self.mcp_selected.clear();
                self.invalidate_mcp_catalog(true);
                if had_tools {
                    self.settings_info =
                        Some("环境变量已更改：旧工具白名单与信任已失效，请重新确认".to_string());
                }
            }
            FieldId::McpServerName => {
                self.clear_mcp_test_state();
                self.mcp_panel.catalog_diff = None;
            }
            _ => {
                self.clear_mcp_test_state();
            }
        }
    }

    fn mcp_changed(&self) -> bool {
        if !self.mcp_panel.detail {
            return false;
        }
        let name = self.state(FieldId::McpServerName).content.trim();
        let endpoint = self.state(FieldId::McpEndpoint).content.trim();
        if self.mcp_panel.transport == McpTransportKind::Http
            && (!self.state(FieldId::McpToken).content.trim().is_empty()
                || self.mcp_panel.clear_token)
        {
            return true;
        }
        let input = self.mcp_settings_input();
        match &self.mcp_panel.baseline {
            Some(baseline) => {
                baseline.name != name
                    || baseline.transport != input.transport
                    || baseline.endpoint != endpoint
                    || baseline.tools != normalized_tools(&self.mcp_selected)
                    || baseline.command != input.command.trim()
                    || baseline.args != input.args
                    || baseline.cwd != input.cwd.trim()
                    || baseline.env_keys
                        != sorted_env_keys(input.env.iter().map(|row| row.key.trim()))
                    || input.env.iter().any(|row| !row.value.is_empty())
            }
            None => {
                !name.is_empty()
                    || !endpoint.is_empty()
                    || !input.command.trim().is_empty()
                    || input.args.iter().any(|arg| !arg.is_empty())
                    || !input.cwd.trim().is_empty()
                    || input
                        .env
                        .iter()
                        .any(|row| !row.key.trim().is_empty() || !row.value.is_empty())
                    || !self.mcp_selected.is_empty()
            }
        }
    }

    fn mcp_saved_has_token(&self) -> bool {
        if self.mcp_panel.awaiting_snapshot {
            return self
                .mcp_panel
                .baseline
                .as_ref()
                .is_some_and(|baseline| baseline.has_token);
        }
        self.mcp_original
            .as_ref()
            .and_then(|original| {
                self.snapshot
                    .mcp_servers
                    .iter()
                    .find(|view| &view.server_name == original)
            })
            .is_some_and(|view| view.has_token)
    }

    fn mcp_can_reuse_env(&self, key: &str) -> bool {
        if self.mcp_panel.transport != McpTransportKind::Stdio {
            return false;
        }
        let Some(original) = self.mcp_original.as_ref() else {
            return false;
        };
        if self.mcp_panel.awaiting_snapshot {
            if let Some(baseline) = &self.mcp_panel.baseline {
                return baseline
                    .env_keys
                    .iter()
                    .zip(baseline.env_has_values.iter())
                    .any(|(k, has)| k == key && *has);
            }
            return false;
        }
        self.snapshot
            .mcp_servers
            .iter()
            .find(|view| &view.server_name == original)
            .is_some_and(|view| {
                view.transport == McpTransportKind::Stdio
                    && view.env.iter().any(|env| env.key == key && env.has_value)
            })
    }

    /// Saved credentials are only reused when the endpoint is unchanged,
    /// matching the backend's credential-carry rule.
    fn mcp_can_reuse_token(&self) -> bool {
        if self.mcp_panel.transport != McpTransportKind::Http {
            return false;
        }
        let Some(original) = self.mcp_original.as_ref() else {
            return false;
        };
        let saved_endpoint = if self.mcp_panel.awaiting_snapshot {
            self.mcp_panel
                .baseline
                .as_ref()
                .map(|baseline| baseline.endpoint.as_str())
        } else {
            self.snapshot
                .mcp_servers
                .iter()
                .find(|view| &view.server_name == original)
                .map(|view| view.endpoint.trim())
        };
        saved_endpoint.is_some_and(|endpoint| {
            !endpoint.is_empty() && endpoint == self.state(FieldId::McpEndpoint).content.trim()
        })
    }

    pub(super) fn mcp_settings_input(&self) -> McpSettingsInput {
        let mut input = McpSettingsInput {
            enabled: self.mcp_enabled_input,
            server_name: self
                .state(FieldId::McpServerName)
                .content
                .trim()
                .to_string(),
            transport: self.mcp_panel.transport,
            allowed_tools: self.mcp_selected.join(", "),
            ..McpSettingsInput::default()
        };
        match self.mcp_panel.transport {
            McpTransportKind::Http => {
                input.endpoint = self.state(FieldId::McpEndpoint).content.trim().to_string();
                input.bearer_token = self.state(FieldId::McpToken).content.trim().to_string();
                input.clear_token = self.mcp_panel.clear_token;
            }
            McpTransportKind::Stdio => {
                input.command = self.state(FieldId::McpCommand).content.trim().to_string();
                input.args = (0..self.mcp_panel.arg_count)
                    .map(|index| self.state(FieldId::McpArg(index)).content.clone())
                    .collect();
                input.cwd = self.state(FieldId::McpCwd).content.trim().to_string();
                input.env = (0..self.mcp_panel.env_count)
                    .map(|index| McpEnvInput {
                        key: self
                            .state(FieldId::McpEnvKey(index))
                            .content
                            .trim()
                            .to_string(),
                        value: self.state(FieldId::McpEnvValue(index)).content.clone(),
                    })
                    .filter(|row| !row.key.is_empty() || !row.value.is_empty())
                    .collect();
            }
        }
        input
    }

    fn mcp_validate_input(&self) -> Result<(), String> {
        match self.mcp_panel.transport {
            McpTransportKind::Http => {
                validate_http_endpoint(&self.state(FieldId::McpEndpoint).content)
            }
            McpTransportKind::Stdio => {
                let input = self.mcp_settings_input();
                if input.command.is_empty() {
                    return Err(
                        "请填写本地程序（command），例如 npx、uvx、python 或完整路径".to_string(),
                    );
                }
                if input.command.chars().any(char::is_control) {
                    return Err("本地程序 command 不能包含换行或控制字符".to_string());
                }
                if input.args.iter().any(|arg| arg.contains('\0')) {
                    return Err("参数 args 不能包含 NUL 字符".to_string());
                }
                if !input.cwd.is_empty()
                    && (input.cwd.chars().any(char::is_control)
                        || !std::path::Path::new(&input.cwd).is_absolute())
                {
                    return Err(
                        "工作目录（cwd）必须是合法的绝对路径，例如 D:\\work\\mcp".to_string()
                    );
                }
                let mut seen = HashSet::new();
                for row in &input.env {
                    if row.key.is_empty() {
                        return Err("环境变量名不能为空；不需要的行请点击「删除」".to_string());
                    }
                    metis_core::validate_env_var_name(&row.key)?;
                    if !seen.insert(row.key.to_ascii_uppercase()) {
                        return Err(format!("环境变量名重复（不区分大小写）：{}", row.key));
                    }
                    if row.value.is_empty() && !self.mcp_can_reuse_env(&row.key) {
                        return Err(format!(
                            "环境变量「{}」尚未保存凭据，请填写值（同名已有变量留空可保留）",
                            row.key
                        ));
                    }
                }
                Ok(())
            }
        }
    }

    fn mcp_switch_transport(&mut self, transport: McpTransportKind, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_panel.transport == transport {
            return;
        }
        self.mcp_panel.transport = transport;
        self.mcp_selected.clear();
        self.invalidate_mcp_catalog(true);
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info =
            Some("已切换传输方式：两侧字段互不混用，原工具白名单已清空".to_string());
        self.active_field = match transport {
            McpTransportKind::Http => FieldId::McpEndpoint,
            McpTransportKind::Stdio => FieldId::McpCommand,
        };
        cx.notify();
    }

    fn mcp_add_arg_row(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_panel.arg_count >= FieldId::MAX_MCP_EDIT_ROWS {
            return;
        }
        let index = self.mcp_panel.arg_count;
        self.mcp_panel.arg_count += 1;
        self.set_field_text(FieldId::McpArg(index), "");
        self.active_field = FieldId::McpArg(index);
        // Appending an argv slot adds a (currently empty) argv element on save;
        // clear prior grants immediately per execution-change policy.
        self.mcp_selected.clear();
        self.invalidate_mcp_catalog(true);
        self.settings_dirty = true;
        self.settings_info = None;
        self.settings_error = None;
        cx.notify();
    }

    fn mcp_remove_arg_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || index >= self.mcp_panel.arg_count {
            return;
        }
        for i in index..self.mcp_panel.arg_count - 1 {
            let next = self.state(FieldId::McpArg(i + 1)).content.clone();
            self.set_field_text(FieldId::McpArg(i), &next);
        }
        let last = self.mcp_panel.arg_count - 1;
        self.set_field_text(FieldId::McpArg(last), "");
        self.mcp_panel.arg_count = last;
        self.mcp_selected.clear();
        self.invalidate_mcp_catalog(true);
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info = None;
        if matches!(self.active_field.mcp_dynamic_index(), Some((0, i)) if i >= last) {
            self.active_field = FieldId::McpCommand;
        }
        cx.notify();
    }

    fn mcp_add_env_row(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_panel.env_count >= FieldId::MAX_MCP_EDIT_ROWS {
            return;
        }
        let index = self.mcp_panel.env_count;
        self.mcp_panel.env_count += 1;
        self.set_field_text(FieldId::McpEnvKey(index), "");
        self.set_field_text(FieldId::McpEnvValue(index), "");
        self.active_field = FieldId::McpEnvKey(index);
        self.mcp_selected.clear();
        self.invalidate_mcp_catalog(true);
        self.settings_dirty = true;
        self.settings_info = None;
        self.settings_error = None;
        cx.notify();
    }

    fn mcp_remove_env_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || index >= self.mcp_panel.env_count {
            return;
        }
        for i in index..self.mcp_panel.env_count - 1 {
            let key = self.state(FieldId::McpEnvKey(i + 1)).content.clone();
            let value = self.state(FieldId::McpEnvValue(i + 1)).content.clone();
            self.set_field_text(FieldId::McpEnvKey(i), &key);
            self.set_field_text(FieldId::McpEnvValue(i), &value);
        }
        let last = self.mcp_panel.env_count - 1;
        self.set_field_text(FieldId::McpEnvKey(last), "");
        self.set_field_text(FieldId::McpEnvValue(last), "");
        self.mcp_panel.env_count = last;
        self.mcp_selected.clear();
        self.invalidate_mcp_catalog(true);
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info =
            Some("已删除该环境变量行：保存成功后将从凭据管理器一并清理不再被引用的值".to_string());
        if matches!(self.active_field.mcp_dynamic_index(), Some((1 | 2, i)) if i >= last) {
            self.active_field = FieldId::McpCommand;
        }
        cx.notify();
    }

    fn mcp_mark_clear_token(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.set_field_text(FieldId::McpToken, "");
        self.mcp_panel.reveal = false;
        self.mcp_panel.clear_token = true;
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info = None;
        self.invalidate_mcp_catalog(true);
        cx.notify();
    }

    fn mcp_keep_token(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.mcp_panel.clear_token = false;
        self.settings_dirty = self.mcp_changed();
        self.settings_error = None;
        self.settings_info = None;
        self.invalidate_mcp_catalog(true);
        cx.notify();
    }

    // ----- Runtime actions ---------------------------------------------------

    fn mcp_toggle_enabled(&mut self, name: String, enabled: bool, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_panel.toggle_pending.is_some() {
            return;
        }
        self.settings_error = None;
        self.settings_info = None;
        if enabled {
            let untrusted_stdio = self
                .snapshot
                .mcp_servers
                .iter()
                .find(|view| view.server_name == name)
                .is_some_and(|view| view.transport == McpTransportKind::Stdio && !view.trusted);
            if untrusted_stdio {
                self.mcp_panel.pending_trust_name = Some(name);
                self.mcp_panel.popup = Popup::TrustEnable;
                cx.notify();
                return;
            }
        }
        match self.runtime.set_mcp_enabled(name.clone(), enabled) {
            Ok(()) => self.mcp_panel.toggle_pending = Some((name, enabled)),
            Err(error) => self.settings_error = Some(error),
        }
        cx.notify();
    }

    fn mcp_draft_matches_saved_trusted_stdio(&self, input: &McpSettingsInput) -> bool {
        if input.transport != McpTransportKind::Stdio {
            return true;
        }
        let Some(original) = self.mcp_original.as_deref() else {
            return false;
        };
        let Some(view) = self
            .snapshot
            .mcp_servers
            .iter()
            .find(|view| view.server_name.eq_ignore_ascii_case(original))
        else {
            return false;
        };
        view.trusted
            && view.transport == McpTransportKind::Stdio
            && input.command.trim() == view.command.trim()
            && input.args == view.args
            && input.cwd.trim() == view.cwd.trim()
            && env_rows_match_saved(&input.env, &view.env)
    }

    fn mcp_run_test(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_test_gate.pending() {
            return;
        }
        self.settings_info = None;
        if let Err(error) = self.mcp_validate_input() {
            self.settings_error = Some(error);
            self.mcp_test_result = None;
            cx.notify();
            return;
        }
        if let Err(error) = validate_selected_tools(&self.mcp_selected) {
            self.settings_error = Some(error);
            self.mcp_test_result = None;
            cx.notify();
            return;
        }
        let input = self.mcp_settings_input();
        if input.transport == McpTransportKind::Stdio
            && !self.mcp_draft_matches_saved_trusted_stdio(&input)
        {
            self.mcp_panel.popup = Popup::TrustTest;
            cx.notify();
            return;
        }
        self.mcp_run_test_inner(false, cx);
    }

    fn mcp_run_test_inner(&mut self, confirm_execution: bool, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_test_gate.pending() {
            return;
        }
        self.settings_info = None;
        if let Err(error) = self.mcp_validate_input() {
            self.settings_error = Some(error);
            self.mcp_test_result = None;
            cx.notify();
            return;
        }
        if let Err(error) = validate_selected_tools(&self.mcp_selected) {
            self.settings_error = Some(error);
            self.mcp_test_result = None;
            cx.notify();
            return;
        }
        let request_id = self.next_request_id();
        let input = self.mcp_settings_input();
        let original = self.mcp_original.clone();
        let saved_view = original.as_ref().and_then(|original| {
            self.snapshot
                .mcp_servers
                .iter()
                .find(|view| &view.server_name == original)
                .cloned()
        });
        let cache_key = catalog_cache_key(original.as_deref(), saved_view.as_ref(), &input);
        let target = CatalogTarget::from_input(&input);
        self.mcp_test_result = None;
        self.mcp_panel.catalog_diff = None;
        match self
            .runtime
            .test_mcp_server_confirmed(request_id, original, input, confirm_execution)
        {
            Ok(()) => {
                self.mcp_test_gate.begin(request_id);
                self.mcp_panel.pending_test = Some(TestTarget { target, cache_key });
                self.settings_error = None;
            }
            Err(error) => {
                self.mcp_test_gate.invalidate();
                self.mcp_panel.pending_test = None;
                self.settings_error = Some(error);
            }
        }
        cx.notify();
    }

    fn mcp_open_trust_enable_saved(&mut self, name: String, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.mcp_panel.pending_trust_name = Some(name);
        self.mcp_panel.popup = Popup::TrustEnable;
        self.settings_error = None;
        self.settings_info = None;
        cx.notify();
    }

    fn mcp_confirm_trust_enable(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.mcp_panel.pending_trust_name.take() else {
            self.close_mcp_popup();
            cx.notify();
            return;
        };
        self.close_mcp_popup();
        match self
            .runtime
            .set_mcp_enabled_confirmed(name.clone(), true, true)
        {
            Ok(()) => {
                self.mcp_panel.toggle_pending = Some((name.clone(), true));
                if self.mcp_original.as_deref() == Some(name.as_str()) {
                    self.mcp_enabled_input = true;
                }
                self.settings_error = None;
                self.settings_info = Some("已确认本地命令，正在启动并刷新状态".to_string());
            }
            Err(error) => {
                self.settings_error = Some(error);
                self.settings_info = None;
            }
        }
        cx.notify();
    }

    fn mcp_save(&mut self, leave: Option<LeaveTo>, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.close_mcp_popup();
        self.settings_info = None;
        if let Err(error) = self.mcp_validate_input() {
            self.settings_error = Some(error);
            cx.notify();
            return;
        }
        if let Err(error) = validate_selected_tools(&self.mcp_selected) {
            self.settings_error = Some(error);
            cx.notify();
            return;
        }
        let input = self.mcp_settings_input();
        let original = self.mcp_original.clone();
        match self.runtime.save_mcp_server(original, input.clone()) {
            Ok(()) => {
                self.mcp_panel.saving = true;
                self.mcp_panel.leave_after_save = leave;
                self.mcp_panel.pending_save = Some(input);
                self.mcp_test_gate.invalidate();
                self.mcp_panel.pending_test = None;
                self.settings_error = None;
            }
            Err(error) => {
                self.settings_error = Some(error);
                self.settings_info = None;
            }
        }
        cx.notify();
    }

    fn mcp_confirm_delete(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.close_mcp_popup();
        let Some(name) = self.mcp_original.clone() else {
            return;
        };
        self.mcp_panel.saving = true;
        self.mcp_panel.pending_delete = Some(name.clone());
        self.mcp_panel.leave_after_save = None;
        self.mcp_panel.pending_save = None;
        self.settings_error = None;
        self.settings_info = None;
        self.clear_mcp_test_state();
        if let Err(error) = self.runtime.delete_mcp_server(name) {
            self.mcp_panel.saving = false;
            self.mcp_panel.pending_delete = None;
            self.settings_error = Some(error);
        }
        cx.notify();
    }

    pub(super) fn handle_mcp_test_report(&mut self, report: McpTestReport) {
        if !self.mcp_test_gate.accept(report.request_id) {
            return;
        }
        let Some(pending) = self.mcp_panel.pending_test.take() else {
            return;
        };
        let current = self.current_mcp_target();
        if !report_applies_to_target(&pending.target, &current) {
            // Late result for a target the draft no longer points at.
            if !catalog_belongs_to(self.mcp_panel.catalog_origin.as_ref(), &current) {
                self.clear_mcp_catalog_display();
            }
            return;
        }
        let outcome = classify_mcp_test(&report);
        if outcome.accepts_catalog() {
            let had_catalog =
                catalog_belongs_to(self.mcp_panel.catalog_origin.as_ref(), &pending.target);
            self.mcp_panel.catalog_diff =
                had_catalog.then(|| catalog_diff(&self.mcp_catalog, &report.catalog));
            let catalog = report.catalog.clone();
            self.mcp_catalog = catalog.clone();
            self.mcp_panel.catalog_origin = Some(pending.target.clone());
            self.mcp_expanded.clear();
            self.mcp_only_selected = false;
            if let Some(key) = pending.cache_key {
                self.mcp_panel.catalogs.insert(key, catalog);
            }
        } else {
            // A failed refresh must not leave a directory from another target
            // or endpoint on screen.
            if !catalog_belongs_to(self.mcp_panel.catalog_origin.as_ref(), &current) {
                self.clear_mcp_catalog_display();
            }
            self.mcp_panel.catalog_diff = None;
        }
        self.mcp_test_result = Some(report);
        self.settings_error = None;
        self.settings_info = None;
    }

    pub(super) fn handle_mcp_save_result(&mut self, result: Result<(), String>) {
        self.mcp_panel.toggle_pending = None;
        if let Some(name) = self.mcp_panel.pending_delete.take() {
            self.mcp_panel.saving = false;
            match result {
                Ok(()) => {
                    self.mcp_reset_inactive();
                    self.mcp_panel.catalogs.retain(|key, _| key.server != name);
                    self.settings_dirty = false;
                    self.settings_error = None;
                    self.settings_info = Some(format!("MCP 服务「{name}」已删除"));
                    self.active_field = FieldId::Composer;
                }
                Err(error) => {
                    self.settings_error = Some(error);
                    self.settings_info = None;
                }
            }
            return;
        }
        if self.mcp_panel.saving {
            self.mcp_panel.saving = false;
            let leave = self.mcp_panel.leave_after_save.take();
            let input = self.mcp_panel.pending_save.take();
            match result {
                Ok(()) => {
                    if let Some(input) = input {
                        self.apply_mcp_save_success(&input);
                    }
                    if let Some(to) = leave {
                        self.mcp_leave_to(to);
                    }
                    self.settings_error = None;
                    self.settings_info = Some("MCP 配置已保存".to_string());
                    self.settings_dirty = false;
                }
                Err(error) => {
                    self.settings_error = Some(error);
                    self.settings_info = None;
                }
            }
            return;
        }
        if let Err(error) = result {
            self.settings_error = Some(error);
            self.settings_info = None;
        }
    }

    fn apply_mcp_save_success(&mut self, input: &McpSettingsInput) {
        let env_pairs: Vec<(&str, bool)> = input
            .env
            .iter()
            .map(|row| {
                (
                    row.key.trim(),
                    !row.value.is_empty() || self.mcp_can_reuse_env(row.key.trim()),
                )
            })
            .collect();
        let sorted_keys = sorted_env_keys(input.env.iter().map(|row| row.key.trim()));
        let sorted_flags = sorted_env_flags(env_pairs);
        let saved_name = if input.server_name.trim().is_empty() {
            DEFAULT_MCP_NAME.to_string()
        } else {
            input.server_name.trim().to_string()
        };
        let old_original = self.mcp_original.replace(saved_name.clone());
        if self.state(FieldId::McpServerName).content.trim() != saved_name {
            self.set_field_text(FieldId::McpServerName, &saved_name);
        }
        let old_view = old_original
            .as_ref()
            .and_then(|old| {
                self.snapshot
                    .mcp_servers
                    .iter()
                    .find(|view| &view.server_name == old)
            })
            .cloned();
        let previous_has_token =
            old_view
                .as_ref()
                .map(|view| view.has_token)
                .unwrap_or_else(|| {
                    self.mcp_panel
                        .baseline
                        .as_ref()
                        .is_some_and(|baseline| baseline.has_token)
                });
        let endpoint = input.endpoint.trim();
        let same_endpoint = old_view
            .as_ref()
            .map(|view| view.endpoint.trim() == endpoint)
            .unwrap_or_else(|| {
                self.mcp_panel
                    .baseline
                    .as_ref()
                    .is_some_and(|baseline| baseline.endpoint == endpoint)
            });
        let had_new_token = !input.bearer_token.trim().is_empty();
        let has_token = if input.clear_token {
            false
        } else if had_new_token {
            true
        } else if old_original.is_some() && same_endpoint {
            previous_has_token
        } else {
            false
        };
        self.set_field_text(FieldId::McpToken, "");
        self.mcp_panel.reveal = false;
        self.mcp_panel.clear_token = false;
        let saved_target = CatalogTarget::from_input(input);
        self.migrate_mcp_catalogs_after_save(old_original.as_deref(), &saved_target);
        let tools = normalized_tools(&self.mcp_selected);
        let env_keys = sorted_keys;
        let env_has_values = sorted_flags;
        self.mcp_panel.baseline = Some(McpSignature {
            name: saved_name,
            transport: input.transport,
            endpoint: endpoint.to_string(),
            has_token,
            command: input.command.trim().to_string(),
            args: input.args.clone(),
            cwd: input.cwd.trim().to_string(),
            env_keys,
            env_has_values,
            tools,
            enabled: input.enabled,
        });
        self.mcp_panel.awaiting_snapshot = true;
        self.settings_dirty = false;
        self.mcp_test_gate.invalidate();
        self.mcp_panel.pending_test = None;
        self.mcp_test_result = None;
        self.sync_mcp_fields_from_snapshot();
    }

    fn migrate_mcp_catalogs_after_save(
        &mut self,
        old_original: Option<&str>,
        target: &CatalogTarget,
    ) {
        let entries: Vec<(CatalogKey, Vec<(String, String)>)> =
            self.mcp_panel.catalogs.drain().collect();
        for (key, catalog) in entries {
            if old_original.is_some_and(|old| key.server == old) {
                // Rename on the same execution identity migrates the cache;
                // identity changes drop old entries because they no longer bind.
                if key.identity == target.identity {
                    self.mcp_panel.catalogs.insert(
                        CatalogKey {
                            server: target.name.clone(),
                            identity: target.identity,
                        },
                        catalog,
                    );
                }
            } else if key.server == target.name && key.identity != target.identity {
                // Saved server changed endpoint/command: stale cache is dropped.
            } else {
                self.mcp_panel.catalogs.insert(key, catalog);
            }
        }
        let adopt_display = self
            .mcp_panel
            .catalog_origin
            .as_ref()
            .is_some_and(|origin| {
                origin == target
                    || old_original
                        .is_some_and(|old| origin.name == old && origin.identity == target.identity)
            });
        if adopt_display {
            self.mcp_panel.catalog_origin = Some(target.clone());
            if !self.mcp_catalog.is_empty() {
                self.mcp_panel
                    .catalogs
                    .insert(target.cache_key(), self.mcp_catalog.clone());
            }
        } else if self.mcp_panel.catalog_origin.is_some() {
            self.clear_mcp_catalog_display();
        }
    }

    // ----- Import & trust popups ---------------------------------------------

    fn mcp_open_import(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.mcp_panel.import_candidates.clear();
        self.mcp_panel.import_issues.clear();
        self.mcp_panel.import_selected = None;
        self.set_field_text(FieldId::McpImportJson, "");
        self.mcp_panel.popup = Popup::ImportJson;
        self.active_field = FieldId::McpImportJson;
        self.settings_error = None;
        self.settings_info = None;
        cx.notify();
    }

    fn mcp_parse_import(&mut self, cx: &mut Context<Self>) {
        let text = self.state(FieldId::McpImportJson).content.clone();
        if text.trim().is_empty() {
            self.settings_error = Some("请先粘贴 MCP JSON 配置".to_string());
            cx.notify();
            return;
        }
        // JSON plaintext never leaves memory or triggers execution/network/save.
        match parse_mcp_servers_json(&text) {
            Ok(outcome) => {
                self.set_field_text(FieldId::McpImportJson, "");
                let count = outcome.servers.len();
                let issue_count = outcome.issues.len();
                self.mcp_panel.import_selected = if count == 1 { Some(0) } else { None };
                self.mcp_panel.import_candidates = outcome.servers;
                self.mcp_panel.import_issues = outcome.issues;
                self.mcp_panel.popup = Popup::ImportJson;
                self.active_field = if count > 0 {
                    self.active_field
                } else {
                    FieldId::McpImportJson
                };
                self.settings_error = None;
                self.settings_info = Some(format!(
                    "解析出 {count} 个候选服务（{issue_count} 条提示）。JSON 输入框已清空；请逐个选择填入草稿，不会自动保存或运行。"
                ));
            }
            Err(message) => {
                self.mcp_panel.import_candidates.clear();
                self.mcp_panel.import_issues.clear();
                self.mcp_panel.import_selected = None;
                self.settings_info = None;
                self.settings_error = Some(message);
            }
        }
        cx.notify();
    }

    fn mcp_apply_selected_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.mcp_panel.import_selected else {
            return;
        };
        let Some(item) = self.mcp_panel.import_candidates.get(index).cloned() else {
            return;
        };
        let name_exists = self
            .snapshot
            .mcp_servers
            .iter()
            .any(|view| view.server_name.eq_ignore_ascii_case(item.name.trim()));
        self.close_mcp_popup();
        self.reset_mcp_draft();
        self.mcp_panel.detail = true;
        self.mcp_original = None;
        self.mcp_panel.transport = item.kind;
        self.set_field_text(FieldId::McpServerName, &item.name);
        self.set_field_text(FieldId::McpEndpoint, &item.endpoint);
        self.set_field_text(FieldId::McpToken, &item.bearer_token);
        self.set_field_text(FieldId::McpCommand, &item.command);
        self.set_field_text(FieldId::McpCwd, item.cwd.as_deref().unwrap_or_default());
        self.mcp_panel.arg_count = item.args.len().min(FieldId::MAX_MCP_EDIT_ROWS);
        for (i, arg) in item.args.iter().take(self.mcp_panel.arg_count).enumerate() {
            self.set_field_text(FieldId::McpArg(i), arg);
        }
        self.mcp_panel.env_count = item.env.len().min(FieldId::MAX_MCP_EDIT_ROWS);
        for (i, (key, value)) in item.env.iter().take(self.mcp_panel.env_count).enumerate() {
            self.set_field_text(FieldId::McpEnvKey(i), key);
            self.set_field_text(FieldId::McpEnvValue(i), value);
        }
        self.mcp_enabled_input = item.enabled;
        self.mcp_selected.clear();
        self.mcp_panel.reveal = false;
        self.mcp_panel.reveal_env = false;
        self.mcp_panel.baseline = None;
        self.settings_dirty = true;
        self.settings_error = None;
        self.settings_info = Some(if name_exists {
            format!(
                "已填入新草稿（未保存、未授权工具、未运行进程）。名称「{}」与现有服务重复：保存不会覆盖已有服务，请改名后保存。",
                item.name
            )
        } else {
            match item.kind {
                McpTransportKind::Stdio => "已填入新草稿（未保存、未授权工具、未运行进程）。本地命令需先确认测试，保存后也不会自动执行。".to_string(),
                McpTransportKind::Http => "已填入新草稿（未保存、未授权工具、未连接）。点击测试连接发现工具，勾选并保存后生效。".to_string(),
            }
        });
        self.active_field = match item.kind {
            McpTransportKind::Http => FieldId::McpEndpoint,
            McpTransportKind::Stdio => FieldId::McpCommand,
        };
        window.focus(&self.focus_handle);
        cx.notify();
    }

    // ----- Rendering ---------------------------------------------------------

    fn mcp_row(
        &mut self,
        slot: &str,
        index: usize,
        view: &McpView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checked = match &self.mcp_panel.toggle_pending {
            Some((name, enabled)) if name == &view.server_name => *enabled,
            _ => view.enabled,
        };
        let cache_key = CatalogKey::from_view(view);
        let cached = self.mcp_panel.catalogs.get(&cache_key);
        let (authorized, total) = tool_counts(view, cached);
        let sub = if view.endpoint == MAGPIE_MCP_URL && !checked {
            "未启用 · 请先在 Magpie 打开 MCP 路由".to_string()
        } else if view.endpoint == MAGPIE_MCP_URL
            && matches!(view.status, McpStateView::Connected { .. })
            && authorized == 0
        {
            "已连接 · 点击选择工具".to_string()
        } else if view.endpoint == MAGPIE_MCP_URL
            && matches!(view.status, McpStateView::Degraded { .. })
        {
            "连接异常 · 点击检查配置并重试".to_string()
        } else {
            format!(
                "{} · {}",
                short_status_label(&view.status),
                counts_label(authorized, total)
            )
        };
        let dot_color = status_color(&view.status);
        let pending = self.mcp_panel.toggle_pending.is_some()
            || self.mcp_panel.saving
            || self.mcp_panel.pending_delete.is_some();
        let toggle_name = view.server_name.clone();
        let toggle_next = !checked;
        let switch = div()
            .id(SharedString::from(format!("mcp-switch-{slot}-{index}")))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .p(px(4.))
            .rounded(px(6.))
            .when(!pending, |el| {
                el.cursor_pointer().hover(|s| s.bg(surface_hover()))
            })
            .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                this.mcp_toggle_enabled(toggle_name.clone(), toggle_next, cx);
            }))
            .child(toggle_switch(checked));
        let name = view.server_name.clone();
        entry(
            SharedString::from(format!("mcp-server-{slot}-{index}")),
            cx,
            move |this, window, cx| this.open_mcp_detail(Some(name.clone()), window, cx),
        )
        .when(index > 0, |el| el.border_t_1().border_color(divider()))
        .child(div().flex_none().size(px(7.)).rounded_full().bg(dot_color))
        .child(lines(view.server_name.clone(), sub))
        .child(switch)
        .into_any_element()
    }

    fn mcp_home(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let servers = self.snapshot.mcp_servers.clone();
        let add = link("add-mcp", cx, |this, window, cx| {
            this.open_mcp_detail(None, window, cx)
        })
        .child(icon(UiIcon::Plus))
        .child("添加");
        let import_btn = action_button_shell(
            "import-mcp-json",
            "粘贴 JSON 导入",
            true,
            ButtonTone::Primary,
        )
        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.mcp_open_import(cx);
        }));
        let recommendation = row()
            .child(
                link("mcp-magpie-docs", cx, |_this, _window, _cx| {
                    let _ = open_external_url(MAGPIE_DOCS_URL);
                })
                .flex_1()
                .min_w(px(0.))
                .px(px(0.))
                .text_size(px(12.))
                .text_color(text_muted())
                .child(div().truncate().child("Magpie 路由设置指南")),
            )
            .child(
                link("download-magpie", cx, |_, _, _| {
                    let _ = open_external_url("https://usemagpie.ai/");
                })
                .child("下载 Magpie"),
            )
            .when(
                !servers.iter().any(|s| {
                    s.server_name.eq_ignore_ascii_case(DEFAULT_MCP_NAME)
                        || s.endpoint == MAGPIE_MCP_URL
                }),
                |el| {
                    el.child(
                        link("add-magpie", cx, |this, window, cx| {
                            this.open_mcp_detail(None, window, cx);
                            this.set_field_text(FieldId::McpServerName, DEFAULT_MCP_NAME);
                            this.set_field_text(FieldId::McpEndpoint, MAGPIE_MCP_URL);
                            this.mcp_enabled_input = false;
                            this.settings_dirty = true;
                        })
                        .child("添加 Magpie"),
                    )
                },
            );
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .w_full()
            .child(recommendation)
            .child(
                row()
                    .mt(px(8.))
                    .child(heading(format!("MCP 服务  {}", servers.len())))
                    .child(import_btn)
                    .child(add),
            );
        if servers.is_empty() {
            let empty = card()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .py(px(26.))
                        .px(px(14.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(text_primary())
                                .child("尚未配置 MCP 服务"),
                        )
                        .child(caption(
                            "支持 Streamable HTTP 或本地 stdio 命令；可点上方「粘贴 JSON 导入」批量解析草稿",
                        )),
                )
                .into_any_element();
            return body.child(empty).into_any_element();
        }
        let mut enabled_list = card();
        let mut enabled_count = 0usize;
        for (index, view) in servers.iter().filter(|view| view.enabled).enumerate() {
            let row_el = self.mcp_row("on", index, view, cx);
            enabled_list = enabled_list.child(row_el);
            enabled_count = index + 1;
        }
        if enabled_count > 0 {
            body = body.child(enabled_list);
        }
        let disabled_views: Vec<&McpView> = servers.iter().filter(|view| !view.enabled).collect();
        if !disabled_views.is_empty() {
            let expanded = self.mcp_panel.disabled_expanded;
            let disabled_count = disabled_views.len();
            let toggle = link("mcp-disabled-toggle", cx, |this, _window, cx| {
                this.mcp_panel.disabled_expanded = !this.mcp_panel.disabled_expanded;
                cx.notify();
            })
            .child(icon(if expanded {
                UiIcon::ChevronDown
            } else {
                UiIcon::ChevronRight
            }))
            .child(format!("已停用 {disabled_count}"));
            body = body.child(row().mt(px(4.)).child(toggle));
            if expanded {
                let mut disabled_list = card();
                for (index, view) in servers.iter().filter(|view| !view.enabled).enumerate() {
                    let row_el = self.mcp_row("off", index, view, cx);
                    disabled_list = disabled_list.child(row_el);
                }
                body = body.child(disabled_list);
            }
        }
        body.into_any_element()
    }

    fn mcp_detail(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let back = link("mcp-back", cx, |this, _window, _cx| {
            this.mcp_settings_back(LeaveTo::Home)
        })
        .child(icon(UiIcon::Back))
        .child("服务列表");
        let is_new = self.mcp_original.is_none();
        let mut title = row().child(heading(if is_new {
            "添加 MCP 服务"
        } else {
            "服务配置"
        }));
        if !is_new {
            title = title.child(
                link("mcp-options", cx, |this, _window, cx| {
                    this.mcp_panel.popup = Popup::Options;
                    cx.notify();
                })
                .child(icon(UiIcon::More)),
            );
        }

        let transport = self.mcp_panel.transport;
        let stdio_btn = action_button_shell(
            "mcp-transport-stdio",
            "本地命令（stdio）",
            true,
            if transport == McpTransportKind::Stdio {
                ButtonTone::Selected
            } else {
                ButtonTone::Secondary
            },
        )
        .flex_1()
        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.mcp_switch_transport(McpTransportKind::Stdio, cx);
        }));
        let http_btn = action_button_shell(
            "mcp-transport-http",
            "Streamable HTTP",
            true,
            if transport == McpTransportKind::Http {
                ButtonTone::Selected
            } else {
                ButtonTone::Secondary
            },
        )
        .flex_1()
        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.mcp_switch_transport(McpTransportKind::Http, cx);
        }));

        let mut fields = card().p(px(12.)).gap(px(7.));
        fields = fields
            .child(form_label("传输类型"))
            .child(
                div()
                    .flex()
                    .w_full()
                    .gap(px(8.))
                    .child(stdio_btn)
                    .child(http_btn),
            )
            .child(form_label("服务名称"))
            .child(self.render_field(FieldId::McpServerName, window, cx));

        match transport {
            McpTransportKind::Http => {
                fields = fields
                    .child(form_label("HTTP Endpoint URL"))
                    .child(self.render_field(FieldId::McpEndpoint, window, cx))
                    .child(caption("仅支持 Streamable HTTP（http:// 或 https://）"));

                let saved_token = self.mcp_saved_has_token();
                let can_reuse_token = self.mcp_can_reuse_token();
                let token_typed = !self.state(FieldId::McpToken).content.is_empty();
                let mut token_label = row().child(form_label("Bearer Token（可选）").flex_1());
                if saved_token && !self.mcp_panel.clear_token && can_reuse_token {
                    token_label = token_label.child(caption("已保存"));
                }
                if token_typed {
                    token_label = token_label.child(
                        link("reveal-mcp-token", cx, |this, _window, cx| {
                            this.mcp_panel.reveal = !this.mcp_panel.reveal;
                            cx.notify();
                        })
                        .child(icon(if self.mcp_panel.reveal {
                            UiIcon::EyeOff
                        } else {
                            UiIcon::Eye
                        })),
                    );
                }
                fields = fields.child(token_label).child(self.render_field(
                    FieldId::McpToken,
                    window,
                    cx,
                ));
                if self.mcp_panel.clear_token {
                    let mut warning_row = row().child(
                        caption("保存后将清除已保存的 Token")
                            .flex_1()
                            .min_w(px(0.))
                            .text_color(warning()),
                    );
                    if can_reuse_token {
                        warning_row = warning_row.child(
                            link("mcp-keep-token", cx, |this, _window, cx| {
                                this.mcp_keep_token(cx)
                            })
                            .child("保留 Token"),
                        );
                    }
                    fields = fields.child(warning_row);
                } else if saved_token && !token_typed {
                    if can_reuse_token {
                        fields = fields.child(
                            row()
                                .child(caption("留空以保留当前 Token").flex_1().min_w(px(0.)))
                                .child(
                                    link("mcp-clear-token", cx, |this, _window, cx| {
                                        this.mcp_mark_clear_token(cx)
                                    })
                                    .text_color(danger())
                                    .child("清除 Token"),
                                ),
                        );
                    } else {
                        fields = fields.child(
                            caption("Endpoint 已更改，保存时将清除原 Token")
                                .flex_none()
                                .text_color(warning()),
                        );
                    }
                }
            }
            McpTransportKind::Stdio => {
                fields = fields
                    .child(
                        caption(
                            "本地命令会直接在你的电脑执行，npx/uvx 等可能下载并运行第三方代码。请勿把密钥放在参数中（系统进程列表可见），请用环境变量。",
                        )
                        .text_color(warning()),
                    )
                    .child(form_label("程序（command）"))
                    .child(self.render_field(FieldId::McpCommand, window, cx))
                    .child(form_label("工作目录（cwd，可选）"))
                    .child(self.render_field(FieldId::McpCwd, window, cx))
                    .child(caption("需为绝对路径；留空则使用 Metis 默认工作目录"));

                let arg_count = self.mcp_panel.arg_count;
                fields = fields.child(
                    row()
                        .child(form_label(format!("参数 argv（{arg_count} 项）")).flex_1())
                        .child(
                            link("mcp-add-arg", cx, |this, _window, cx| {
                                this.mcp_add_arg_row(cx)
                            })
                            .child(icon(UiIcon::Plus))
                            .child("添加参数"),
                        ),
                );
                if arg_count == 0 {
                    fields =
                        fields.child(caption("无参数（逐个参数添加，空字符串参数也会原样保留）"));
                }
                for index in 0..arg_count {
                    let remove_id = format!("mcp-arg-del-{index}");
                    let row_el = div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .w_full()
                        .child(caption(format!("{index}")).w(px(18.)).flex_none())
                        .child(div().flex_1().min_w(px(0.)).child(self.render_field(
                            FieldId::McpArg(index),
                            window,
                            cx,
                        )))
                        .child(
                            link(remove_id, cx, move |this, _window, cx| {
                                this.mcp_remove_arg_row(index, cx)
                            })
                            .child("删除"),
                        );
                    fields = fields.child(row_el);
                }

                let env_count = self.mcp_panel.env_count;
                let reveal_env = self.mcp_panel.reveal_env;
                let env_header = row()
                    .child(
                        form_label(format!("环境变量（{env_count}）"))
                            .flex_1()
                            .min_w(px(0.)),
                    )
                    .child(
                        link("mcp-reveal-env", cx, |this, _window, cx| {
                            this.mcp_panel.reveal_env = !this.mcp_panel.reveal_env;
                            cx.notify();
                        })
                        .child(icon(if reveal_env {
                            UiIcon::EyeOff
                        } else {
                            UiIcon::Eye
                        }))
                        .child(if reveal_env {
                            "隐藏值"
                        } else {
                            "显示值"
                        }),
                    )
                    .child(
                        link("mcp-add-env", cx, |this, _window, cx| {
                            this.mcp_add_env_row(cx)
                        })
                        .child(icon(UiIcon::Plus))
                        .child("添加"),
                    );
                fields = fields
                    .child(env_header)
                    .child(caption(
                        "加密存入 Windows 凭据管理器，配置只存引用；同名已有变量值留空表示保留，删除行保存后清理。",
                    ));
                for index in 0..env_count {
                    let remove_id = format!("mcp-env-del-{index}");
                    let row_el = div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .w_full()
                        .child(div().flex_1().min_w(px(0.)).child(self.render_field(
                            FieldId::McpEnvKey(index),
                            window,
                            cx,
                        )))
                        .child(div().flex_1().min_w(px(0.)).child(self.render_field(
                            FieldId::McpEnvValue(index),
                            window,
                            cx,
                        )))
                        .child(
                            link(remove_id, cx, move |this, _window, cx| {
                                this.mcp_remove_env_row(index, cx)
                            })
                            .child("删除"),
                        );
                    fields = fields.child(row_el);
                }

                // Saved stdio server awaiting confirmation banner.
                let saved_untrusted = self
                    .mcp_original
                    .as_deref()
                    .and_then(|original| {
                        self.snapshot
                            .mcp_servers
                            .iter()
                            .find(|view| view.server_name == original)
                    })
                    .filter(|view| view.transport == McpTransportKind::Stdio && !view.trusted)
                    .map(|view| view.server_name.clone());
                if let Some(saved_name) = saved_untrusted {
                    fields = fields.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .p(px(10.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(warning())
                            .child(
                                caption(
                                    "该本地服务尚未确认运行（或执行配置已变更），当前不会启动。",
                                )
                                .text_color(warning()),
                            )
                            .child(row().justify_end().child(Self::action_button(
                                "mcp-confirm-run-saved",
                                "核对并确认运行",
                                true,
                                true,
                                cx,
                                move |this, _window, cx| {
                                    this.mcp_open_trust_enable_saved(saved_name.clone(), cx);
                                },
                            ))),
                    );
                }
            }
        }

        let tools = self.render_mcp_tools(window, cx);
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(row().child(back))
            .child(title)
            .child(fields)
            .child(tools)
            .into_any_element()
    }

    fn mcp_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let running = self.mcp_test_gate.pending();
        let saving = self.mcp_panel.saving;
        let (color, label) = if running {
            (text_secondary(), "测试中…".to_string())
        } else {
            match self.mcp_test_result.as_ref().map(classify_mcp_test) {
                Some(TestOutcome::Connected) => (success(), "连接正常".to_string()),
                Some(TestOutcome::ConnectedNoAuthorized) => {
                    (warning(), "已连接 · 尚未授权".to_string())
                }
                Some(TestOutcome::MissingTools(missing)) => {
                    (warning(), format!("已连接 · 缺失 {missing} 个工具"))
                }
                Some(TestOutcome::Failed) => (danger(), "连接失败".to_string()),
                None => (text_muted(), "未测试".to_string()),
            }
        };
        footer()
            .child(div().size(px(8.)).rounded_full().bg(color))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(13.))
                    .child(label),
            )
            .child(Self::action_button(
                "mcp-test",
                if running {
                    "测试中…"
                } else {
                    "测试连接 / 刷新工具"
                },
                !running && !saving,
                false,
                cx,
                |this, _window, cx| this.mcp_run_test(cx),
            ))
            .child(Self::action_button(
                "mcp-save",
                if saving { "保存中…" } else { "保存" },
                !saving,
                true,
                cx,
                |this, _window, cx| this.mcp_save(None, cx),
            ))
            .into_any_element()
    }

    pub(super) fn render_mcp_panel(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = self.mcp_panel.detail;
        let content = if detail {
            self.mcp_detail(window, cx)
        } else {
            self.mcp_home(cx)
        };
        let mut body = scroll_body(if detail {
            "mcp-detail-scroll"
        } else {
            "mcp-servers-scroll"
        });
        let notice_wrap_w = (f32::from(window.viewport_size().width) - 76.0).max(200.0);
        if let Some(error) = self.settings_error.clone() {
            body = body.child(kinsoku_notice(
                &error,
                NoticeTone::Error,
                notice_wrap_w,
                window,
            ));
        } else if let Some(info) = self.settings_info.clone() {
            body = body.child(kinsoku_notice(
                &info,
                NoticeTone::Info,
                notice_wrap_w,
                window,
            ));
        }
        if let Some(report) = self.mcp_test_result.clone() {
            let elapsed = Self::format_elapsed(report.elapsed_ms);
            let outcome = classify_mcp_test(&report);
            let tool_summary = if report.catalog.is_empty() {
                "未获取到工具目录".to_string()
            } else {
                format!("发现 {} 个工具", report.catalog.len())
            };
            let (message, tone) = match outcome {
                TestOutcome::Connected => (
                    format!("连接成功 · {elapsed} · {tool_summary}"),
                    NoticeTone::Info,
                ),
                TestOutcome::ConnectedNoAuthorized => (
                    format!("已连接，尚未授权工具 · {elapsed} · {tool_summary}"),
                    NoticeTone::Warning,
                ),
                TestOutcome::MissingTools(missing) => (
                    format!("已连接，但缺失 {missing} 个已授权工具 · {elapsed} · {tool_summary}"),
                    NoticeTone::Warning,
                ),
                TestOutcome::Failed => (
                    format!("连接失败 · {elapsed} · {}", report.message),
                    NoticeTone::Error,
                ),
            };
            let diff_suffix = if outcome.accepts_catalog() {
                self.mcp_panel
                    .catalog_diff
                    .map(|diff| format!(" · 目录变化：新增 {}，失效 {}", diff.added, diff.removed))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            body = body.child(notice_line(format!("{message}{diff_suffix}"), tone).flex_none());
        }
        let content = div().flex_none().w_full().flex().flex_col().child(content);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .child(body.child(content))
            .when(detail, |el| el.child(self.mcp_footer(cx)))
            .into_any_element()
    }

    pub(super) fn mcp_overlay(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let popup = self.mcp_panel.popup;
        if popup == Popup::None && !self.mcp_panel.saving {
            return None;
        }
        let title = match popup {
            Popup::None => "正在保存…",
            Popup::Options => "服务选项",
            Popup::Delete => "删除 MCP 服务？",
            Popup::Leave(_) => "有未保存的更改",
            Popup::ImportJson => "从 JSON 导入 MCP 服务",
            Popup::TrustTest => "确认执行本地命令（测试连接）",
            Popup::TrustEnable => "确认允许本地命令运行",
        };
        let is_wide = popup == Popup::ImportJson;
        let card_width = if is_wide {
            520.
        } else if matches!(popup, Popup::TrustTest | Popup::TrustEnable) {
            460.
        } else {
            364.
        };
        let card_w = (f32::from(window.viewport_size().width) - 32.)
            .min(card_width)
            .max(260.);
        let card_max_h = (f32::from(window.viewport_size().height) - 36.).max(240.);
        // Card border (1*2) + horizontal padding (16*2).
        let inner_w = (card_w - 34.0).max(160.0);

        let header = row()
            .child(heading(title))
            .when(!self.mcp_panel.saving, |el| {
                el.child(
                    link("dismiss-mcp-popup", cx, |this, _window, _cx| {
                        this.close_mcp_popup();
                    })
                    .child(icon(UiIcon::Close)),
                )
            });

        // Middle region scrolls independently; header and footer never scroll
        // out of view or get clipped by the card's max height.
        let mut content = div()
            .id("mcp-popover-scroll")
            .w_full()
            .flex()
            .flex_col()
            .flex_shrink()
            .min_h(px(0.))
            .max_h(px((card_max_h - 110.0).max(120.)))
            .overflow_y_scroll()
            .gap(px(12.));
        let mut footer: Option<AnyElement> = None;

        match popup {
            Popup::None => {}
            Popup::Options => {
                content = content.child(
                    entry("mcp-delete", cx, |this, _window, cx| {
                        this.mcp_panel.popup = Popup::Delete;
                        cx.notify();
                    })
                    .text_color(danger())
                    .child("删除服务"),
                );
            }
            Popup::Delete => {
                let name = self.mcp_original.clone().unwrap_or_default();
                content = content.child(kinsoku_text(
                    &format!(
                        "将删除 MCP 服务「{name}」及其配置与不再被引用的凭据，此操作无法撤销。"
                    ),
                    text_secondary(),
                    inner_w - 6.0,
                    window,
                ));
                footer = Some(
                    row()
                        .justify_end()
                        .child(Self::action_button(
                            "confirm-mcp-delete",
                            "确认删除",
                            true,
                            true,
                            cx,
                            |this, _window, cx| this.mcp_confirm_delete(cx),
                        ))
                        .into_any_element(),
                );
            }
            Popup::Leave(to) => {
                content = content.child(kinsoku_text(
                    "当前服务配置尚未保存。",
                    text_secondary(),
                    inner_w - 6.0,
                    window,
                ));
                footer = Some(
                    row()
                        .justify_end()
                        .flex_wrap()
                        .child(Self::action_button(
                            "keep-mcp-editing",
                            "继续编辑",
                            true,
                            false,
                            cx,
                            |this, _window, cx| {
                                this.close_mcp_popup();
                                cx.notify();
                            },
                        ))
                        .child(Self::action_button(
                            "discard-mcp",
                            "放弃更改",
                            true,
                            false,
                            cx,
                            move |this, _window, cx| {
                                this.mcp_leave_to(to);
                                cx.notify();
                            },
                        ))
                        .child(Self::action_button(
                            "save-mcp-and-leave",
                            leave_save_label(to),
                            true,
                            true,
                            cx,
                            move |this, _window, cx| this.mcp_save(Some(to), cx),
                        ))
                        .into_any_element(),
                );
            }
            Popup::ImportJson => {
                content = content
                    .child(kinsoku_text(
                        "支持 {\"mcpServers\": {...}} 格式：本地 command/args/cwd/env 或 HTTP url/Bearer（不支持旧版 SSE）。解析仅在内存进行：不执行、不联网、不保存、不授权。",
                        text_secondary(),
                        inner_w - 6.0,
                        window,
                    ))
                    .child(
                        div()
                            .flex_none()
                            .w_full()
                            .child(self.render_field(FieldId::McpImportJson, window, cx)),
                    )
                    .child(
                        row()
                            .child(Self::action_button(
                                "mcp-parse-json",
                                "解析 JSON",
                                true,
                                true,
                                cx,
                                |this, _window, cx| this.mcp_parse_import(cx),
                            ))
                            .child(Self::action_button(
                                "mcp-clear-json",
                                "清空输入",
                                true,
                                false,
                                cx,
                                |this, _window, cx| {
                                    this.set_field_text(FieldId::McpImportJson, "");
                                    this.mcp_panel.import_candidates.clear();
                                    this.mcp_panel.import_issues.clear();
                                    this.mcp_panel.import_selected = None;
                                    this.settings_error = None;
                                    cx.notify();
                                },
                            )),
                    );
                if self.mcp_panel.import_candidates.is_empty()
                    && self.mcp_panel.import_issues.is_empty()
                    && self.settings_error.is_some()
                {
                    content = content.child(kinsoku_text(
                        "解析未成功，请修正上方输入或 JSON 格式后重试。",
                        text_secondary(),
                        inner_w - 6.0,
                        window,
                    ));
                }
                if let Some(info) = &self.settings_info {
                    content =
                        content.child(kinsoku_text(info, text_secondary(), inner_w - 6.0, window));
                }
                for (idx, issue) in self.mcp_panel.import_issues.iter().enumerate() {
                    let id = format!("mcp-import-issue-{idx}");
                    content =
                        content.child(div().id(SharedString::from(id)).w_full().flex_none().child(
                            kinsoku_text(
                                &format!("跳过 {}：{}", issue.server_name, issue.message),
                                warning(),
                                inner_w - 6.0,
                                window,
                            ),
                        ));
                }
                let candidates = self.mcp_panel.import_candidates.clone();
                if !candidates.is_empty() {
                    content = content.child(kinsoku_text(
                        "点击下方候选项选择要填入的草稿（同名已有服务不会被覆盖）：",
                        text_primary(),
                        inner_w - 6.0,
                        window,
                    ));
                    for (idx, item) in candidates.iter().enumerate() {
                        let selected = self.mcp_panel.import_selected == Some(idx);
                        let summary = match item.kind {
                            McpTransportKind::Stdio => format!(
                                "{} 个参数 · {} 个环境变量 · {}{}",
                                item.args.len(),
                                item.env.len(),
                                if item.command.is_empty() {
                                    "（未填 command）"
                                } else {
                                    &item.command
                                },
                                item.cwd
                                    .as_deref()
                                    .map(|cwd| format!(" · cwd: {cwd}"))
                                    .unwrap_or_default(),
                            ),
                            McpTransportKind::Http => format!(
                                "{}{}",
                                item.endpoint,
                                if item.bearer_token.is_empty() {
                                    " · 无 Bearer"
                                } else {
                                    " · 含 Bearer Token（已隐藏）"
                                }
                            ),
                        };
                        // Candidate card border (1*2) + padding (10*2); reserve 2px margin.
                        let summary_text =
                            ellipsize_to_width(window, &summary, inner_w - 24.0, text_secondary());
                        content = content.child(
                            div()
                                .id(SharedString::from(format!("mcp-import-candidate-{idx}")))
                                .w_full()
                                .flex_none()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .p(px(10.))
                                .rounded(px(8.))
                                .border_1()
                                .border_color(if selected {
                                    accent_border()
                                } else {
                                    popup_border()
                                })
                                .bg(if selected {
                                    surface_hover()
                                } else {
                                    surface_raised()
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(
                                    move |this, _event: &ClickEvent, _window, cx| {
                                        this.mcp_panel.import_selected = Some(idx);
                                        cx.notify();
                                    },
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .text_color(text_primary())
                                                .child(item.name.clone()),
                                        )
                                        .child(
                                            caption(if item.kind == McpTransportKind::Stdio {
                                                "本地 stdio"
                                            } else {
                                                "Streamable HTTP"
                                            })
                                            .text_color(accent()),
                                        )
                                        .when(selected, |el| {
                                            el.child(caption("已选择").text_color(success()))
                                        }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(px(12.))
                                        .font_family(UI_FONT)
                                        .text_color(text_secondary())
                                        .child(summary_text),
                                ),
                        );
                    }
                }
                footer = Some(
                    row()
                        .justify_end()
                        .child(Self::action_button(
                            "mcp-cancel-import",
                            "取消",
                            true,
                            false,
                            cx,
                            |this, _window, cx| {
                                this.close_mcp_popup();
                                cx.notify();
                            },
                        ))
                        .child(Self::action_button(
                            "mcp-apply-import",
                            "填入可编辑草稿",
                            self.mcp_panel.import_selected.is_some(),
                            true,
                            cx,
                            |this, window, cx| this.mcp_apply_selected_import(window, cx),
                        ))
                        .into_any_element(),
                );
            }
            Popup::TrustTest | Popup::TrustEnable => {
                let (command, args, cwd, env_keys) = if popup == Popup::TrustTest {
                    let input = self.mcp_settings_input();
                    let env_keys: Vec<String> = input
                        .env
                        .iter()
                        .map(|row| row.key.trim().to_string())
                        .collect();
                    (input.command, input.args, input.cwd, env_keys)
                } else {
                    let target_name = self.mcp_panel.pending_trust_name.clone();
                    let saved = target_name.as_deref().and_then(|name| {
                        self.snapshot
                            .mcp_servers
                            .iter()
                            .find(|view| view.server_name == name)
                    });
                    if let Some(view) = saved {
                        (
                            view.command.clone(),
                            view.args.clone(),
                            view.cwd.clone(),
                            view.env.iter().map(|env| env.key.clone()).collect(),
                        )
                    } else {
                        let input = self.mcp_settings_input();
                        (
                            input.command,
                            input.args,
                            input.cwd,
                            input
                                .env
                                .iter()
                                .map(|row| row.key.trim().to_string())
                                .collect(),
                        )
                    }
                };
                let mut box_el = div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(warning())
                    .child(
                        row()
                            .child(icon(UiIcon::ShieldAlert))
                            .child(
                                kinsoku_text(
                                    "本地程序将在本机直接执行，npx/uvx 可能联网下载并运行第三方代码。请确认命令与来源完全可信。",
                                    warning(),
                                    inner_w - 54.0,
                                    window,
                                )
                                .flex_1()
                                .min_w(px(0.)),
                            ),
                    );
                box_el = box_el
                    .child(form_label("完整程序（command）"))
                    .child(
                        div()
                            .w_full()
                            .p(px(6.))
                            .rounded(px(5.))
                            .bg(surface_raised())
                            .text_size(px(12.))
                            .child(command),
                    )
                    .child(form_label(format!(
                        "参数（argv，共 {} 项，逐字传递）",
                        args.len()
                    )));
                if args.is_empty() {
                    box_el = box_el.child(caption("（无参数）"));
                }
                for (i, arg) in args.iter().enumerate() {
                    box_el = box_el.child(
                        div()
                            .w_full()
                            .text_size(px(12.))
                            .text_color(text_primary())
                            .child(format!("[{i}] {arg:?}")),
                    );
                }
                box_el = box_el
                    .child(form_label("工作目录（cwd）"))
                    .child(caption(if cwd.trim().is_empty() {
                        "（未指定：使用 Metis 默认工作目录）".to_string()
                    } else {
                        cwd.clone()
                    }))
                    .child(form_label(format!(
                        "环境变量键名（共 {} 个，值已隐藏）",
                        env_keys.len()
                    )))
                    .child(caption(if env_keys.is_empty() {
                        "（无）".to_string()
                    } else {
                        env_keys.join(", ")
                    }));
                content = content.child(box_el).child(kinsoku_text(
                    "提示：确认仅对上述完全一致的命令、参数、目录与环境变量生效；任何变更都会使确认失效并要求重新确认。请勿将密钥写入参数。",
                    text_secondary(),
                    inner_w - 6.0,
                    window,
                ));
                let confirm_label = if popup == Popup::TrustTest {
                    "确认并测试连接"
                } else {
                    "确认并允许运行"
                };
                footer = Some(
                    row()
                        .justify_end()
                        .child(Self::action_button(
                            "mcp-trust-cancel",
                            "取消",
                            true,
                            false,
                            cx,
                            |this, _window, cx| {
                                this.close_mcp_popup();
                                cx.notify();
                            },
                        ))
                        .child(Self::action_button(
                            "mcp-trust-confirm",
                            confirm_label,
                            true,
                            true,
                            cx,
                            |this, _window, cx| {
                                if this.mcp_panel.popup == Popup::TrustTest {
                                    this.close_mcp_popup();
                                    this.mcp_run_test_inner(true, cx);
                                } else {
                                    this.mcp_confirm_trust_enable(cx);
                                }
                            },
                        ))
                        .into_any_element(),
                );
            }
        }

        let card = div()
            .id("mcp-popover")
            .w(px(card_w))
            .max_h(px(card_max_h))
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .rounded(px(12.))
            .border_1()
            .border_color(popup_border())
            .bg(popup_bg())
            .shadow(shadow_popup())
            .occlude()
            .child(header)
            .child(content)
            .children(footer);

        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(backdrop_scrim())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                if !this.mcp_panel.saving {
                                    this.close_mcp_popup();
                                    cx.notify();
                                }
                            }),
                        ),
                )
                .child(card)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(name: &str, enabled: bool, tools: &[&str], status: McpStateView) -> McpView {
        McpView {
            configured: true,
            enabled,
            server_name: name.to_string(),
            endpoint: "http://127.0.0.1:8787/mcp".to_string(),
            has_token: false,
            allowed_tools: tools.iter().map(|tool| (*tool).to_string()).collect(),
            status,
            ..McpView::default()
        }
    }

    #[test]
    fn test_gate_ignores_late_and_invalidated_results() {
        let mut gate = TestGate::default();
        assert!(!gate.pending());
        assert!(!gate.accept(1));
        gate.begin(7);
        assert!(gate.pending());
        gate.begin(8);
        assert!(!gate.accept(7), "older request id must be ignored");
        assert!(gate.pending());
        assert!(gate.accept(8));
        assert!(!gate.pending());
        assert!(!gate.accept(8), "accepted request cannot be reused");
        gate.begin(9);
        gate.invalidate();
        assert!(!gate.pending());
        assert!(
            !gate.accept(9),
            "invalidated target change rejects late report"
        );
    }

    #[test]
    fn tool_counts_prefer_live_status_then_cached_catalog() {
        let connected = view(
            "magpie",
            true,
            &["web_search"],
            McpStateView::Connected {
                tool_count: 4,
                allowed_tools: vec!["web_search".into()],
                advertised_count: 4,
                missing_whitelist: Vec::new(),
            },
        );
        assert_eq!(tool_counts(&connected, None), (1, Some(4)));
        let disconnected = view("magpie", true, &["web_search"], McpStateView::Disconnected);
        assert_eq!(tool_counts(&disconnected, None), (1, None));
        let cached = vec![("a".to_string(), "A".to_string())];
        assert_eq!(tool_counts(&disconnected, Some(&cached)), (1, Some(1)));
        assert_eq!(counts_label(2, Some(12)), "已授权 2/12");
        assert_eq!(counts_label(0, None), "已授权 0 · 未获取");
    }

    fn test_report(ok: bool, state: McpStateView, catalog: &[(&str, &str)]) -> McpTestReport {
        McpTestReport {
            request_id: 1,
            ok,
            server_name: "magpie".to_string(),
            elapsed_ms: 12,
            state,
            message: "报告".to_string(),
            catalog: catalog
                .iter()
                .map(|(name, desc)| ((*name).to_string(), (*desc).to_string()))
                .collect(),
        }
    }

    fn connected_state(allowed: &[&str], advertised: usize) -> McpStateView {
        McpStateView::Connected {
            tool_count: allowed.len(),
            allowed_tools: allowed.iter().map(|tool| (*tool).to_string()).collect(),
            advertised_count: advertised,
            missing_whitelist: Vec::new(),
        }
    }

    fn degraded_state(allowed: &[&str], missing: &[&str]) -> McpStateView {
        McpStateView::Degraded {
            reason: "降级".to_string(),
            allowed_tools: allowed.iter().map(|tool| (*tool).to_string()).collect(),
            missing_whitelist: missing.iter().map(|tool| (*tool).to_string()).collect(),
        }
    }

    fn settings_input(
        name: &str,
        endpoint: &str,
        token: &str,
        clear_token: bool,
    ) -> McpSettingsInput {
        McpSettingsInput {
            enabled: true,
            server_name: name.to_string(),
            endpoint: endpoint.to_string(),
            bearer_token: token.to_string(),
            clear_token,
            ..McpSettingsInput::default()
        }
    }

    #[test]
    fn empty_whitelist_and_missing_tools_reports_still_expose_catalog() {
        let catalog = [("web_search", "搜索"), ("web_fetch", "抓取")];
        // Older backend revisions may report ok=false for an empty whitelist
        // even though the transport connected and returned the catalog.
        let legacy_empty = test_report(false, connected_state(&[], 2), &catalog);
        assert_eq!(
            classify_mcp_test(&legacy_empty),
            TestOutcome::ConnectedNoAuthorized
        );
        assert!(classify_mcp_test(&legacy_empty).accepts_catalog());

        // Degraded with an empty whitelist and empty missing list is still a
        // connected server that has no authorized tools yet.
        let degraded_empty = test_report(true, degraded_state(&[], &[]), &catalog);
        assert_eq!(
            classify_mcp_test(&degraded_empty),
            TestOutcome::ConnectedNoAuthorized
        );
        let legacy_degraded_empty = test_report(false, degraded_state(&[], &[]), &catalog);
        assert_eq!(
            classify_mcp_test(&legacy_degraded_empty),
            TestOutcome::ConnectedNoAuthorized
        );
        assert!(classify_mcp_test(&legacy_degraded_empty).accepts_catalog());

        let missing = test_report(false, degraded_state(&["web_search"], &["gone"]), &catalog);
        assert_eq!(classify_mcp_test(&missing), TestOutcome::MissingTools(1));
        assert!(classify_mcp_test(&missing).accepts_catalog());

        let connected = test_report(true, connected_state(&["web_search"], 2), &catalog);
        assert_eq!(classify_mcp_test(&connected), TestOutcome::Connected);

        // A failed refresh/connection carrying no discovered catalog is not a
        // discovery result even if the view still looks connected.
        let failed = test_report(false, degraded_state(&[], &[]), &[]);
        assert_eq!(classify_mcp_test(&failed), TestOutcome::Failed);
        assert!(!classify_mcp_test(&failed).accepts_catalog());
        let failed_refresh = test_report(false, connected_state(&["web_search"], 0), &[]);
        assert_eq!(classify_mcp_test(&failed_refresh), TestOutcome::Failed);
        assert!(!classify_mcp_test(&failed_refresh).accepts_catalog());
    }

    #[test]
    fn catalog_cache_requires_saved_server_and_unchanged_endpoint() {
        let saved = view("magpie", true, &["web_search"], McpStateView::Disconnected);
        let endpoint = "http://127.0.0.1:8787/mcp";
        let matching = settings_input("magpie", endpoint, "", false);
        assert_eq!(
            catalog_cache_key(Some("magpie"), Some(&saved), &matching),
            Some(CatalogKey::from_view(&saved))
        );
        assert_eq!(
            catalog_cache_key(None, Some(&saved), &matching),
            None,
            "a new-server draft must never write into a saved cache"
        );
        assert_eq!(
            catalog_cache_key(Some("other"), Some(&saved), &matching),
            None
        );
        assert_eq!(
            catalog_cache_key(
                Some("magpie"),
                Some(&saved),
                &settings_input("magpie", "http://127.0.0.1:9999/mcp", "", false)
            ),
            None
        );
        assert_eq!(
            catalog_cache_key(
                Some("magpie"),
                Some(&saved),
                &settings_input("magpie", endpoint, "secret", false)
            ),
            None
        );
        assert_eq!(
            catalog_cache_key(
                Some("magpie"),
                Some(&saved),
                &settings_input("magpie", endpoint, "", true)
            ),
            None
        );
    }

    #[test]
    fn stale_reports_and_wrong_target_catalogs_are_rejected() {
        let old = CatalogTarget::from_draft("magpie", "http://127.0.0.1:8787/mcp");
        let new = CatalogTarget::from_draft("magpie", "http://127.0.0.1:9999/mcp");
        assert!(!report_applies_to_target(&old, &new));
        assert!(report_applies_to_target(&old, &old));
        // Empty draft names normalize to the backend default server name.
        let blank = CatalogTarget::from_draft("  ", "http://127.0.0.1:8787/mcp");
        assert!(report_applies_to_target(&old, &blank));
        assert!(!catalog_belongs_to(Some(&old), &new));
        assert!(catalog_belongs_to(Some(&old), &old));
        assert!(!catalog_belongs_to(None, &old));
    }

    #[test]
    fn selected_tool_names_must_roundtrip_single_name() {
        assert!(
            validate_selected_tools(&["web_search".to_string(), "magpie__web_search".to_string()])
                .is_ok()
        );
        for bad in [
            "web search".to_string(),
            "a,b".to_string(),
            "a，b".to_string(),
            "a;b".to_string(),
            " a".to_string(),
            "a ".to_string(),
            String::new(),
        ] {
            let error = validate_selected_tools(std::slice::from_ref(&bad))
                .expect_err("unsafe selected tool name must be rejected");
            assert!(error.contains("移除不可用名称"), "{error}");
        }
    }

    #[test]
    fn catalog_diff_counts_added_and_removed_names() {
        let old = vec![
            ("a".to_string(), "A".to_string()),
            ("b".to_string(), "B".to_string()),
        ];
        let new = vec![
            ("b".to_string(), "B2".to_string()),
            ("c".to_string(), "C".to_string()),
            ("d".to_string(), "D".to_string()),
        ];
        assert_eq!(
            catalog_diff(&old, &new),
            CatalogDiff {
                added: 2,
                removed: 1
            }
        );
        assert_eq!(
            catalog_diff(&old, &old),
            CatalogDiff {
                added: 0,
                removed: 0
            }
        );
    }

    #[test]
    fn auto_refresh_only_connected_servers_without_cached_catalog() {
        let connected = view(
            "magpie",
            true,
            &["web_search"],
            McpStateView::Connected {
                tool_count: 1,
                allowed_tools: vec!["web_search".into()],
                advertised_count: 3,
                missing_whitelist: Vec::new(),
            },
        );
        assert!(should_auto_refresh_on_open(&connected, false));
        assert!(!should_auto_refresh_on_open(&connected, true));
        let disconnected = view("magpie", true, &[], McpStateView::Disconnected);
        assert!(!should_auto_refresh_on_open(&disconnected, false));
        let connecting = view("magpie", true, &[], McpStateView::Connecting);
        assert!(!should_auto_refresh_on_open(&connecting, false));
    }

    #[test]
    fn signature_detects_real_changes_but_not_status_or_order() {
        let a = view(
            "magpie",
            true,
            &["web_search", "web_fetch"],
            McpStateView::Disconnected,
        );
        let b = view(
            "magpie",
            true,
            &["web_fetch", "web_search"],
            McpStateView::Connecting,
        );
        assert_eq!(McpSignature::from_view(&a), McpSignature::from_view(&b));
        let c = view(
            "magpie",
            false,
            &["web_search", "web_fetch"],
            McpStateView::Disconnected,
        );
        assert_ne!(McpSignature::from_view(&a), McpSignature::from_view(&c));
    }

    #[test]
    fn panel_only_accepts_detail_fields_without_popup() {
        let mut panel = Panel::default();
        assert!(!panel.accepts(FieldId::McpEndpoint));
        panel.detail = true;
        assert!(panel.accepts(FieldId::McpServerName));
        assert!(panel.accepts(FieldId::McpEndpoint));
        assert!(panel.accepts(FieldId::McpToken));
        assert!(panel.accepts(FieldId::McpAllowedTools));
        assert!(!panel.accepts(FieldId::ModelApiKey));
        panel.popup = Popup::Delete;
        assert!(!panel.accepts(FieldId::McpEndpoint));
        panel.popup = Popup::None;
        panel.saving = true;
        assert!(!panel.accepts(FieldId::McpEndpoint));
    }

    #[test]
    fn endpoint_validation_only_accepts_streamable_http_urls() {
        assert!(validate_http_endpoint("http://127.0.0.1:8787/mcp").is_ok());
        assert!(validate_http_endpoint(" https://example.test/mcp ").is_ok());
        assert!(validate_http_endpoint("").is_err());
        assert!(validate_http_endpoint("ws://127.0.0.1:8787/mcp").is_err());
        assert!(validate_http_endpoint("npx server").is_err());
        assert!(validate_http_endpoint("{\"command\":\"x\"}").is_err());
        assert!(validate_http_endpoint("ftp://example.test/mcp").is_err());
    }

    #[test]
    fn normalized_tools_drop_blanks_dedupe_and_ignore_order() {
        let a = normalized_tools(&[" b ".into(), "a".into(), "a".into(), "".into()]);
        let b = normalized_tools(&["a".into(), "b".into()]);
        assert_eq!(a, b);
        assert_eq!(a, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn stdio_catalog_target_tracks_execution_identity_without_plaintext_secrets() {
        let view = McpView {
            transport: McpTransportKind::Stdio,
            command: "npx".to_string(),
            args: vec!["-y".to_string(), "pkg".to_string()],
            cwd: "D:\\work".to_string(),
            env: vec![
                crate::backend::McpEnvView {
                    key: "A_TOKEN".into(),
                    has_value: true,
                },
                crate::backend::McpEnvView {
                    key: "B_FLAG".into(),
                    has_value: true,
                },
            ],
            ..McpView::default()
        };
        let mut loaded = McpSettingsInput {
            server_name: "local".to_string(),
            transport: McpTransportKind::Stdio,
            command: view.command.clone(),
            args: view.args.clone(),
            cwd: view.cwd.clone(),
            env: view
                .env
                .iter()
                .map(|env| McpEnvInput {
                    key: env.key.clone(),
                    value: String::new(),
                })
                .collect(),
            ..McpSettingsInput::default()
        };
        assert_eq!(
            CatalogTarget::from_input(&loaded).identity,
            view_identity(&view)
        );
        assert!(env_rows_match_saved(&loaded.env, &view.env));

        loaded.args.push("--extra".into());
        assert_ne!(
            CatalogTarget::from_input(&loaded).identity,
            view_identity(&view)
        );
        loaded.args.pop();
        loaded.cwd = "D:\\other".into();
        assert_ne!(
            CatalogTarget::from_input(&loaded).identity,
            view_identity(&view)
        );
        loaded.cwd = view.cwd.clone();
        loaded.env[0].value = "SUPER_SECRET_ENV_IN_TARGET".into();
        let target = CatalogTarget::from_input(&loaded);
        assert!(!format!("{target:?}").contains("SUPER_SECRET_ENV_IN_TARGET"));
        assert!(!env_rows_match_saved(&loaded.env, &view.env));
    }

    #[test]
    fn leave_save_labels_cover_every_target() {
        assert_eq!(leave_save_label(LeaveTo::Home), "保存并返回");
        assert_eq!(leave_save_label(LeaveTo::Exit), "保存并关闭");
        assert_eq!(
            leave_save_label(LeaveTo::Tab(SettingsTab::Model)),
            "保存并切换"
        );
    }
}
