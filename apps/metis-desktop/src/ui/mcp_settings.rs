//! MCP settings: multi-server list with immediate enable switches, add/edit
//! detail drafts with explicit Streamable HTTP endpoint, token clearing and
//! tool authorization delegated to `mcp_tools.rs`.

use std::collections::{HashMap, HashSet};

use super::settings_ui::{
    NoticeTone, caption, card, entry, footer, heading, lines, link, notice_line, row, scroll_body,
    toggle_switch,
};
use super::*;
use crate::backend::{McpSettingsInput, McpStateView, McpTestReport, McpView, parse_tool_list};
use gpui::{Div, Hsla};
use icons::UiIcon;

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

/// Discovered catalogs are cached per saved server and endpoint so a draft
/// test can never leak tools into another server's saved cache.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CatalogKey {
    server: String,
    endpoint: String,
}

impl CatalogKey {
    fn from_view(view: &McpView) -> Self {
        Self {
            server: view.server_name.clone(),
            endpoint: view.endpoint.trim().to_string(),
        }
    }
}

/// Normalized `(server name, endpoint)` a test or displayed catalog belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CatalogTarget {
    name: String,
    endpoint: String,
}

impl CatalogTarget {
    fn from_draft(name: &str, endpoint: &str) -> Self {
        Self {
            name: normalize_mcp_name(name),
            endpoint: endpoint.trim().to_string(),
        }
    }

    fn cache_key(&self) -> CatalogKey {
        CatalogKey {
            server: self.name.clone(),
            endpoint: self.endpoint.clone(),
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
fn catalog_cache_key(
    original: Option<&str>,
    saved_view: Option<&McpView>,
    input: &McpSettingsInput,
) -> Option<CatalogKey> {
    let original = original?;
    let saved = saved_view?;
    if saved.server_name != original {
        return None;
    }
    let target = CatalogTarget::from_draft(&input.server_name, &input.endpoint);
    if target.name != saved.server_name || target.endpoint != saved.endpoint.trim() {
        return None;
    }
    if !input.bearer_token.trim().is_empty() || input.clear_token {
        return None;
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
}

/// Editable configuration signature used to detect real server changes
/// without reacting to status-only snapshot updates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct McpSignature {
    name: String,
    endpoint: String,
    has_token: bool,
    tools: Vec<String>,
    enabled: bool,
}

impl McpSignature {
    fn from_view(view: &McpView) -> Self {
        Self {
            name: view.server_name.clone(),
            endpoint: view.endpoint.trim().to_string(),
            has_token: view.has_token,
            tools: normalized_tools(&view.allowed_tools),
            enabled: view.enabled,
        }
    }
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
}

impl Panel {
    pub fn accepts(&self, field: FieldId) -> bool {
        self.detail
            && !self.saving
            && self.popup == Popup::None
            && matches!(
                field,
                FieldId::McpServerName
                    | FieldId::McpEndpoint
                    | FieldId::McpToken
                    | FieldId::McpAllowedTools
            )
    }
}

fn icon(kind: UiIcon) -> AnyElement {
    icons::render_ui_icon(kind, 20., 14., text_secondary())
}

fn form_label(label: &str) -> Div {
    div()
        .text_size(px(13.0))
        .font_family(UI_FONT)
        .text_color(text_primary())
        .child(label.to_string())
}

fn short_status_label(status: &McpStateView) -> &'static str {
    match status {
        McpStateView::NotConfigured => "未配置",
        McpStateView::Disconnected => "未连接",
        McpStateView::Connecting => "连接中…",
        McpStateView::Connected { .. } => "已连接",
        McpStateView::Degraded { .. } => "降级",
    }
}

fn status_color(status: &McpStateView) -> Hsla {
    match status {
        McpStateView::Connected { .. } => success(),
        McpStateView::Degraded { .. } => danger(),
        McpStateView::Connecting => warning(),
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
        CatalogTarget::from_draft(
            &self.state(FieldId::McpServerName).content,
            &self.state(FieldId::McpEndpoint).content,
        )
    }

    fn reset_mcp_draft(&mut self) {
        self.mcp_panel.reveal = false;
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
        self.mcp_enabled_input = true;
    }

    /// Clear every MCP draft/test state while leaving settings open.
    pub(super) fn mcp_reset_inactive(&mut self) {
        self.reset_mcp_draft();
        self.mcp_panel.detail = false;
        self.mcp_panel.popup = Popup::None;
        self.mcp_panel.saving = false;
        self.mcp_panel.disabled_expanded = false;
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
        self.set_field_text(FieldId::McpServerName, &view.server_name);
        self.set_field_text(FieldId::McpEndpoint, &view.endpoint);
        self.set_field_text(FieldId::McpToken, "");
        self.set_field_text(FieldId::McpAllowedTools, "");
        self.mcp_selected = view.allowed_tools.clone();
        let cache_key = CatalogKey::from_view(view);
        let cached = self.mcp_panel.catalogs.get(&cache_key).cloned();
        self.mcp_catalog = cached.unwrap_or_default();
        self.mcp_panel.catalog_origin = if self.mcp_panel.catalogs.contains_key(&cache_key) {
            Some(CatalogTarget {
                name: cache_key.server,
                endpoint: cache_key.endpoint,
            })
        } else {
            None
        };
        self.mcp_panel.catalog_diff = None;
        self.mcp_expanded.clear();
        self.mcp_only_selected = false;
        self.mcp_panel.reveal = false;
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
            self.active_field = FieldId::McpEndpoint;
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
            self.mcp_panel.popup = Popup::None;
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
        if self.settings_tab != SettingsTab::Mcp || !self.mcp_panel.detail {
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
        if !self.state(FieldId::McpToken).content.trim().is_empty() || self.mcp_panel.clear_token {
            return true;
        }
        match &self.mcp_panel.baseline {
            Some(baseline) => {
                baseline.name != name
                    || baseline.endpoint != endpoint
                    || baseline.tools != normalized_tools(&self.mcp_selected)
            }
            None => !name.is_empty() || !endpoint.is_empty() || !self.mcp_selected.is_empty(),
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

    /// Saved credentials are only reused when the endpoint is unchanged,
    /// matching the backend's credential-carry rule.
    fn mcp_can_reuse_token(&self) -> bool {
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
        McpSettingsInput {
            enabled: self.mcp_enabled_input,
            server_name: self
                .state(FieldId::McpServerName)
                .content
                .trim()
                .to_string(),
            endpoint: self.state(FieldId::McpEndpoint).content.trim().to_string(),
            bearer_token: self.state(FieldId::McpToken).content.trim().to_string(),
            clear_token: self.mcp_panel.clear_token,
            allowed_tools: self.mcp_selected.join(", "),
        }
    }

    fn mcp_validate_endpoint(&self) -> Result<(), String> {
        validate_http_endpoint(&self.state(FieldId::McpEndpoint).content)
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
        match self.runtime.set_mcp_enabled(name.clone(), enabled) {
            Ok(()) => self.mcp_panel.toggle_pending = Some((name, enabled)),
            Err(error) => self.settings_error = Some(error),
        }
        cx.notify();
    }

    fn mcp_run_test(&mut self, cx: &mut Context<Self>) {
        if self.mcp_panel.saving || self.mcp_test_gate.pending() {
            return;
        }
        self.settings_info = None;
        if let Err(error) = self.mcp_validate_endpoint() {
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
        let target = CatalogTarget::from_draft(&input.server_name, &input.endpoint);
        self.mcp_test_result = None;
        self.mcp_panel.catalog_diff = None;
        match self.runtime.test_mcp_server(request_id, original, input) {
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

    fn mcp_save(&mut self, leave: Option<LeaveTo>, cx: &mut Context<Self>) {
        if self.mcp_panel.saving {
            return;
        }
        self.mcp_panel.popup = Popup::None;
        self.settings_info = None;
        if let Err(error) = self.mcp_validate_endpoint() {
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
        self.mcp_panel.popup = Popup::None;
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
        let saved_target = CatalogTarget {
            name: saved_name.clone(),
            endpoint: endpoint.to_string(),
        };
        self.migrate_mcp_catalogs_after_save(old_original.as_deref(), &saved_target);
        let tools = normalized_tools(&self.mcp_selected);
        self.mcp_panel.baseline = Some(McpSignature {
            name: saved_name,
            endpoint: endpoint.to_string(),
            has_token,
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
                // Rename on the same endpoint migrates the cache; endpoint
                // changes drop old entries because they no longer bind.
                if key.endpoint == target.endpoint {
                    self.mcp_panel.catalogs.insert(
                        CatalogKey {
                            server: target.name.clone(),
                            endpoint: target.endpoint.clone(),
                        },
                        catalog,
                    );
                }
            } else if key.server == target.name && key.endpoint != target.endpoint {
                // Saved server changed endpoint: stale cache is dropped.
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
                        .is_some_and(|old| origin.name == old && origin.endpoint == target.endpoint)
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
        let sub = format!(
            "{} · {}",
            short_status_label(&view.status),
            counts_label(authorized, total)
        );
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
        .child("添加服务器");
        let recommendation = div().w_full().flex().flex_row().min_w(px(0.)).child(
            link("mcp-magpie-docs", cx, |_this, _window, _cx| {
                let _ = open_external_url(MAGPIE_DOCS_URL);
            })
            .flex_1()
            .min_w(px(0.))
            .px(px(0.))
            .text_size(px(12.))
            .text_color(text_muted())
            .child(
                div()
                    .truncate()
                    .child("推荐使用 Magpie 统一管理 MCP 和 Skills"),
            ),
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
                    .child(heading(format!("MCP 服务器  {}", servers.len())))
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
                            "添加一个 Streamable HTTP 服务，测试连接后勾选允许 AI 调用的工具",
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
        let mut fields = card().p(px(12.)).gap(px(7.));
        fields = fields
            .child(form_label("服务名称"))
            .child(self.render_field(FieldId::McpServerName, window, cx))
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
        fields = fields
            .child(token_label)
            .child(self.render_field(FieldId::McpToken, window, cx));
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
        if let Some(error) = self.settings_error.clone() {
            body = body.child(notice_line(error, NoticeTone::Error).flex_none());
        } else if let Some(info) = self.settings_info.clone() {
            body = body.child(notice_line(info, NoticeTone::Info).flex_none());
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
        };
        let mut body = div()
            .id("mcp-popover")
            .w(px((f32::from(window.viewport_size().width) - 32.).min(364.)))
            .max_h(px(f32::from(window.viewport_size().height) - 44.))
            .overflow_y_scroll()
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
            .child(
                row()
                    .child(heading(title))
                    .when(!self.mcp_panel.saving, |el| {
                        el.child(
                            link("dismiss-mcp-popup", cx, |this, _window, cx| {
                                this.mcp_panel.popup = Popup::None;
                                cx.notify();
                            })
                            .child(icon(UiIcon::Close)),
                        )
                    }),
            );
        match popup {
            Popup::None => {}
            Popup::Options => {
                body = body.child(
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
                body = body
                    .child(caption(format!(
                        "将删除 MCP 服务「{name}」及其配置与凭据，此操作无法撤销。"
                    )))
                    .child(row().justify_end().child(Self::action_button(
                        "confirm-mcp-delete",
                        "确认删除",
                        true,
                        true,
                        cx,
                        |this, _window, cx| this.mcp_confirm_delete(cx),
                    )));
            }
            Popup::Leave(to) => {
                body = body
                    .child(caption("当前服务配置尚未保存。"))
                    .child(Self::action_button(
                        "keep-mcp-editing",
                        "继续编辑",
                        true,
                        false,
                        cx,
                        |this, _window, cx| {
                            this.mcp_panel.popup = Popup::None;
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
                    ));
            }
        }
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
                                    this.mcp_panel.popup = Popup::None;
                                    cx.notify();
                                }
                            }),
                        ),
                )
                .child(body)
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
            allowed_tools: String::new(),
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
            Some(CatalogKey {
                server: "magpie".to_string(),
                endpoint: endpoint.to_string(),
            })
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
    fn leave_save_labels_cover_every_target() {
        assert_eq!(leave_save_label(LeaveTo::Home), "保存并返回");
        assert_eq!(leave_save_label(LeaveTo::Exit), "保存并关闭");
        assert_eq!(
            leave_save_label(LeaveTo::Tab(SettingsTab::Model)),
            "保存并切换"
        );
    }
}
