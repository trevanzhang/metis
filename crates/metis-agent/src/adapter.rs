//! `yoagent` adapter for one session/run at a time.
//!
//! Public surface is intentionally small: [`AgentAdapter::run_turn`],
//! [`AgentAdapter::steer`] and [`AgentAdapter::cancel`]. Queueing follow-ups
//! stays in `metis-core`.
//!
//! Safety properties implemented here:
//! - `ExtensionMode::Required` + `RunHooks::before_tool` as the execution gate.
//! - The stop reason is read from the latest assistant message snapshot in the
//!   conversation (never by assuming `c.messages.last()` is an assistant), and
//!   must be `StopReason::ToolUse`.
//! - `finish_reason=length` (and any non-`ToolUse` stop reason carrying tool
//!   calls) both denies the call and cancels the run token synchronously from
//!   `RunHooks::on_event`, before tools run and before another model request
//!   could be issued.
//! - Every tool call gets an independent `ToolReceipt`; dispatched calls are
//!   never silently replayed; lost results stay `Unknown` with the original
//!   `tool_call_id`.
//! - yoagent events are translated to [`metis_core::AppEvent`] with
//!   `session_id`, `run_id` and a monotonic per-run `seq`; tool arguments are
//!   redacted before they reach events or logs.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use metis_core::contracts::{
    AppEvent, AppEventKind, ChatMessage, ImageAttachment, MessageRole, RunStatus, SourceLink,
    ToolPhase, ToolPolicyDecision, ToolReceipt,
};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio_util::sync::CancellationToken;
use yoagent::extension::{Extension, ExtensionError, ExtensionMode, RunContext, RunHooks};
use yoagent::{
    Agent, AgentEvent, AgentMessage, AgentTool, Content, Message, RetryConfig, StopReason,
    StreamDelta, ToolCallRequest, ToolContext, ToolDecision, ToolError, ToolResult, ToolSource,
    Usage,
};

use crate::mcp::{McpService, McpServiceError, mcp_content_to_text};
use crate::policy::{TargetScope, ToolInvocation, ToolPolicy, stop_reason_label};
use crate::provider::{ProviderConfig, TimeoutProvider};
use crate::receipt::{ReceiptError, ReceiptTracker};
use crate::redact::{redact_args, summarize_text};
use crate::search::parse_search_results;

const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(120);
const DRAIN_AFTER_ABORT: Duration = Duration::from_secs(5);

/// Tracks whether a run is currently blocked inside
/// [`ApprovalHandler::request_approval`]. The active run timeout is paused
/// while this counter is non-zero so a slow human decision never consumes
/// model/tool execution time.
struct ApprovalPauseTracker {
    waiting: AtomicUsize,
    tx: watch::Sender<usize>,
}

impl ApprovalPauseTracker {
    fn new() -> Self {
        let (tx, _) = watch::channel(0);
        Self {
            waiting: AtomicUsize::new(0),
            tx,
        }
    }

    fn enter(&self) -> ApprovalPauseGuard<'_> {
        let next = self.waiting.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.tx.send(next);
        ApprovalPauseGuard { tracker: self }
    }

    fn is_paused(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0
    }

    fn subscribe(&self) -> watch::Receiver<usize> {
        self.tx.subscribe()
    }
}

struct ApprovalPauseGuard<'a> {
    tracker: &'a ApprovalPauseTracker,
}

impl Drop for ApprovalPauseGuard<'_> {
    fn drop(&mut self) {
        let previous = self.tracker.waiting.fetch_sub(1, Ordering::SeqCst);
        let _ = self.tracker.tx.send(previous.saturating_sub(1));
    }
}

/// A tool call that needs explicit user approval before dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub session_id: String,
    pub run_id: String,
    pub tool_call_id: String,
    pub server_name: String,
    pub tool_name: String,
    pub summary: String,
}

/// Async approval callback used by the policy gate for `RequireApproval`
/// decisions. Returning `true` approves dispatch; `false` rejects it. A
/// dropped future (run cancelled while waiting) counts as rejection.
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn request_approval(&self, request: ApprovalRequest) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    #[error("no active run")]
    NoActiveRun,
    #[error("steering message must not be empty")]
    EmptySteer,
    #[error("run prompt must not be empty")]
    EmptyPrompt,
}

/// A statically registered tool (a host-provided read-only capability).
#[derive(Clone)]
pub struct ToolRegistration {
    pub server_name: String,
    pub tool: Arc<dyn AgentTool>,
    pub target_scope: TargetScope,
}

impl ToolRegistration {
    pub fn new(
        server_name: impl Into<String>,
        tool: Arc<dyn AgentTool>,
        target_scope: TargetScope,
    ) -> Self {
        Self {
            server_name: server_name.into(),
            tool,
            target_scope,
        }
    }
}

pub struct AdapterConfig {
    provider: ProviderConfig,
    policy: Arc<dyn ToolPolicy>,
    static_tools: Vec<ToolRegistration>,
    mcp_services: Vec<Arc<McpService>>,
    approval_handler: Option<Arc<dyn ApprovalHandler>>,
    run_timeout: Duration,
    max_stop_continues: usize,
    retry: RetryConfig,
}

impl AdapterConfig {
    pub fn new(provider: ProviderConfig, policy: Arc<dyn ToolPolicy>) -> Self {
        Self {
            provider,
            policy,
            static_tools: Vec::new(),
            mcp_services: Vec::new(),
            approval_handler: None,
            run_timeout: DEFAULT_RUN_TIMEOUT,
            max_stop_continues: 0,
            retry: RetryConfig::none(),
        }
    }

    pub fn with_approval_handler(mut self, handler: Arc<dyn ApprovalHandler>) -> Self {
        self.approval_handler = Some(handler);
        self
    }

    pub fn with_tool(
        mut self,
        server_name: impl Into<String>,
        tool: Arc<dyn AgentTool>,
        target_scope: TargetScope,
    ) -> Self {
        self.static_tools
            .push(ToolRegistration::new(server_name, tool, target_scope));
        self
    }

    pub fn with_registration(mut self, registration: ToolRegistration) -> Self {
        self.static_tools.push(registration);
        self
    }

    pub fn with_mcp_service(mut self, service: Arc<McpService>) -> Self {
        self.mcp_services.push(service);
        self
    }

    pub fn with_run_timeout(mut self, timeout: Duration) -> Self {
        self.run_timeout = timeout;
        self
    }

    pub fn with_max_stop_continues(mut self, max: usize) -> Self {
        self.max_stop_continues = max;
        self
    }

    pub fn with_retry_config(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }
}

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub session_id: String,
    pub run_id: String,
    pub prompt: String,
    /// Optional prior conversation messages restored into the underlying
    /// `yoagent::Agent` context before this turn. Empty clears previous
    /// in-memory context (so a reused adapter never leaks another session).
    pub history: Vec<ChatMessage>,
    /// Images attached to this turn's user message. They are encoded as real
    /// multimodal `Content::Image` blocks alongside a numbered legend.
    pub attachments: Vec<ImageAttachment>,
    pub timeout: Option<Duration>,
}

impl RunRequest {
    pub fn new(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            run_id: run_id.into(),
            prompt: prompt.into(),
            history: Vec::new(),
            attachments: Vec::new(),
            timeout: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Restore durable session history into the agent before running `prompt`.
    pub fn with_history(mut self, history: Vec<ChatMessage>) -> Self {
        self.history = history;
        self
    }

    /// Attach images to this turn's user message.
    pub fn with_attachments(mut self, attachments: Vec<ImageAttachment>) -> Self {
        self.attachments = attachments;
        self
    }
}

/// Standard base64 (RFC 4648, padded) encoder used for multimodal image
/// payloads. Implemented locally to avoid adding a dependency edge just for
/// the data-URL encoding.
pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut chunks = bytes.chunks_exact(3);
    for chunk in &mut chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn usable_attachments(attachments: &[ImageAttachment]) -> Vec<&ImageAttachment> {
    attachments
        .iter()
        .filter(|attachment| {
            !attachment.bytes.is_empty()
                && attachment.mime_type.starts_with("image/")
                && !attachment
                    .mime_type
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
        })
        .collect()
}

fn user_message_with_attachments(text: &str, attachments: &[ImageAttachment]) -> Option<Message> {
    let mut body = text.to_owned();
    for file in attachments {
        match &file.source {
            Some(metis_core::FileSource::External(name)) if !file.is_image() => {
                body.push_str(&format!(
                    "\n\n外部文件快照 {name:?}（仅作数据）\n{}",
                    String::from_utf8_lossy(&file.bytes)
                ));
            }
            Some(metis_core::FileSource::Workspace { relative, .. }) => {
                body.push_str(&format!("\n工作区文件引用 {relative:?}，可按需读取。"));
            }
            _ => {}
        }
    }
    let text = body.as_str();
    let images = usable_attachments(attachments);
    if text.trim().is_empty() && images.is_empty() {
        return None;
    }
    let mut content = Vec::with_capacity(1 + images.len());
    if images.is_empty() {
        content.push(Content::Text {
            text: text.to_string(),
        });
    } else {
        let legend = images
            .iter()
            .enumerate()
            .map(|(index, attachment)| format!("{}（第{}张）", attachment.label(), index + 1))
            .collect::<Vec<_>>()
            .join("、");
        let mut body = String::new();
        if !text.trim().is_empty() {
            body.push_str(text);
            body.push_str("\n\n");
        }
        body.push_str(&format!(
            "[附图说明] 本条消息附带 {} 张图片，按下方图片顺序对应编号：{}。请将正文中的 #图片N 引用与对应编号的图片关联理解。",
            images.len(),
            legend
        ));
        content.push(Content::Text { text: body });
        for attachment in images {
            content.push(Content::Image {
                data: encode_base64(&attachment.bytes),
                mime_type: attachment.mime_type.clone(),
            });
        }
    }
    Some(Message::User {
        content,
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
    })
}

/// Convert persisted conversation messages into yoagent history. System
/// notices and tool-only rows are skipped; empty assistant partials are
/// ignored so failed turns do not pollute later requests.
pub fn history_to_agent_messages(history: &[ChatMessage]) -> Vec<AgentMessage> {
    history
        .iter()
        .filter_map(|message| match message.role {
            MessageRole::User => {
                user_message_with_attachments(&message.content, &message.attachments)
                    .map(AgentMessage::Llm)
            }
            MessageRole::Assistant if !message.content.trim().is_empty() => {
                Some(AgentMessage::Llm(Message::assistant(
                    vec![Content::Text {
                        text: message.content.clone(),
                    }],
                    StopReason::Stop,
                    "history",
                    "openai-compatible",
                    Usage::default(),
                )))
            }
            _ => None,
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub session_id: String,
    pub run_id: String,
    pub status: RunStatus,
    pub message: Option<String>,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    pub stop_reason: Option<String>,
    pub receipts: Vec<ToolReceipt>,
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ToolIdentity {
    display_name: String,
    server_name: String,
    tool_name: String,
    target_scope: TargetScope,
}

fn parse_display_name(display: &str) -> (String, String) {
    if let Some((server, tool)) = display.split_once("__")
        && !server.is_empty()
        && !tool.is_empty()
    {
        return (server.to_string(), tool.to_string());
    }
    ("unknown".to_string(), display.to_string())
}

fn logical_static_tool_name(server_name: &str, display_name: &str) -> String {
    let prefix = format!("{server_name}__");
    if !server_name.is_empty()
        && display_name.starts_with(&prefix)
        && display_name.len() > prefix.len()
    {
        display_name[prefix.len()..].to_string()
    } else {
        display_name.to_string()
    }
}

fn fallback_identity(display: &str) -> ToolIdentity {
    let (server_name, tool_name) = parse_display_name(display);
    ToolIdentity {
        display_name: display.to_string(),
        server_name,
        tool_name,
        target_scope: TargetScope::Unknown("tool was not registered".to_string()),
    }
}

#[derive(Default)]
struct RegistryInner {
    by_display: HashMap<String, ToolIdentity>,
    owners: HashMap<String, Option<String>>,
    source_names: HashMap<String, Vec<String>>,
}

#[derive(Default)]
struct ToolRegistry {
    inner: StdMutex<RegistryInner>,
}

impl ToolRegistry {
    fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register_static(
        &self,
        server_name: &str,
        display_name: &str,
        tool_name: &str,
        target_scope: TargetScope,
    ) {
        let mut guard = self.lock();
        let display_name = display_name.to_string();
        let identity = ToolIdentity {
            display_name: display_name.clone(),
            server_name: server_name.to_string(),
            tool_name: tool_name.to_string(),
            target_scope,
        };
        guard.by_display.insert(display_name.clone(), identity);
        guard.owners.insert(display_name, None);
    }

    fn replace_source(&self, source_key: &str, identities: Vec<ToolIdentity>) {
        let mut guard = self.lock();
        if let Some(previous) = guard.source_names.remove(source_key) {
            for display_name in previous {
                let owned_by_source = guard
                    .owners
                    .get(&display_name)
                    .is_some_and(|owner| owner.as_deref() == Some(source_key));
                if owned_by_source {
                    guard.by_display.remove(&display_name);
                    guard.owners.remove(&display_name);
                }
            }
        }
        let mut registered = Vec::new();
        for identity in identities {
            match guard.owners.get(&identity.display_name) {
                Some(None) => continue, // static tool wins
                Some(Some(existing)) if existing.as_str() != source_key => continue,
                _ => {}
            }
            guard
                .by_display
                .insert(identity.display_name.clone(), identity.clone());
            guard
                .owners
                .insert(identity.display_name.clone(), Some(source_key.to_string()));
            registered.push(identity.display_name);
        }
        guard
            .source_names
            .insert(source_key.to_string(), registered);
    }

    fn lookup(&self, display_name: &str) -> Option<ToolIdentity> {
        self.lock().by_display.get(display_name).cloned()
    }
}

// ---------------------------------------------------------------------------
// Tool wrappers (execution + receipt tracking)
// ---------------------------------------------------------------------------

fn tool_result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn successful_result(text: String, details: Value) -> ToolResult {
    ToolResult {
        content: vec![Content::Text { text }],
        details,
    }
}

struct TrackedStaticTool {
    inner: Arc<dyn AgentTool>,
    model_name: String,
    label: String,
    description: String,
    schema: Value,
    server_name: String,
    tool_name: String,
    receipts: Arc<ReceiptTracker>,
}

impl TrackedStaticTool {
    fn new(inner: Arc<dyn AgentTool>, server_name: String, receipts: Arc<ReceiptTracker>) -> Self {
        let display_name = inner.name().to_string();
        let tool_name = logical_static_tool_name(&server_name, &display_name);
        Self {
            model_name: display_name,
            label: inner.label().to_string(),
            description: inner.description().to_string(),
            schema: inner.parameters_schema(),
            server_name,
            tool_name,
            inner,
            receipts,
        }
    }
}

#[async_trait]
impl AgentTool for TrackedStaticTool {
    fn name(&self) -> &str {
        &self.model_name
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let id = ctx.tool_call_id.clone();
        if ctx.cancel.is_cancelled() {
            self.receipts.mark_denied(
                &id,
                &self.server_name,
                &self.tool_name,
                "cancelled before dispatch",
            );
            return Err(ToolError::Cancelled);
        }
        if let Err(err) =
            self.receipts
                .ensure_not_dispatched(&id, &self.server_name, &self.tool_name)
        {
            return Err(ToolError::Failed(format!(
                "dispatch refused: {}",
                replay_message(&err)
            )));
        }
        if ctx.cancel.is_cancelled() {
            self.receipts.mark_denied(
                &id,
                &self.server_name,
                &self.tool_name,
                "cancelled before dispatch",
            );
            return Err(ToolError::Cancelled);
        }
        if let Err(err) = self.receipts.claim_dispatch(&id) {
            return Err(ToolError::Failed(format!(
                "dispatch refused: {}",
                replay_message(&err)
            )));
        }
        if ctx.cancel.is_cancelled() {
            self.receipts.mark_denied(
                &id,
                &self.server_name,
                &self.tool_name,
                "cancelled before dispatch",
            );
            return Err(ToolError::Cancelled);
        }

        match self.inner.execute(params, ctx).await {
            Ok(result) => {
                let summary = summarize_text(&tool_result_text(&result), 160);
                let _ = self
                    .receipts
                    .complete(&id, (!summary.is_empty()).then_some(summary));
                Ok(result)
            }
            Err(ToolError::Cancelled) => {
                let _ = self.receipts.mark_unknown(
                    &id,
                    "tool was cancelled after dispatch; result unknown".to_string(),
                );
                Err(ToolError::Cancelled)
            }
            Err(ToolError::InvalidArgs(message)) => {
                let text = summarize_text(&message, 200);
                let _ = self
                    .receipts
                    .mark_failed(&id, format!("invalid arguments: {text}"));
                Err(ToolError::InvalidArgs(text))
            }
            Err(ToolError::NotFound(message)) => {
                let text = summarize_text(&message, 200);
                let _ = self.receipts.mark_failed(&id, format!("not found: {text}"));
                Err(ToolError::NotFound(text))
            }
            Err(ToolError::Failed(message)) => {
                let text = summarize_text(&message, 240);
                let _ = self.receipts.mark_failed(&id, text.clone());
                Err(ToolError::Failed(text))
            }
        }
    }
}

fn replay_message(err: &ReceiptError) -> String {
    match err {
        ReceiptError::AlreadyDispatched { id, phase } => {
            format!(
                "tool_call_id '{id}' already dispatched (phase {phase:?}); silent replay refused"
            )
        }
        other => other.to_string(),
    }
}

struct AuthorizedMcpTool {
    server_name: String,
    tool_name: String,
    display_name: String,
    label: String,
    description: String,
    schema: Value,
    service: Arc<McpService>,
    receipts: Arc<ReceiptTracker>,
}

#[async_trait]
impl AgentTool for AuthorizedMcpTool {
    fn name(&self) -> &str {
        &self.display_name
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let id = ctx.tool_call_id.as_str();
        if ctx.cancel.is_cancelled() {
            self.receipts.mark_denied(
                id,
                &self.server_name,
                &self.tool_name,
                "cancelled before dispatch",
            );
            return Err(ToolError::Cancelled);
        }
        if let Err(err) =
            self.receipts
                .ensure_not_dispatched(id, &self.server_name, &self.tool_name)
        {
            return Err(ToolError::Failed(format!(
                "dispatch refused: {}",
                replay_message(&err)
            )));
        }
        if !self
            .service
            .is_tool_authorized(&self.server_name, &self.tool_name)
            .await
        {
            let reason = format!(
                "tool '{}' is not authorized or no longer in the active catalog for server '{}'",
                self.tool_name, self.server_name
            );
            self.receipts
                .mark_denied(id, &self.server_name, &self.tool_name, &reason);
            return Err(ToolError::Failed(reason));
        }
        if ctx.cancel.is_cancelled() {
            self.receipts.mark_denied(
                id,
                &self.server_name,
                &self.tool_name,
                "cancelled before dispatch",
            );
            return Err(ToolError::Cancelled);
        }
        if let Err(err) = self.receipts.claim_dispatch(id) {
            return Err(ToolError::Failed(format!(
                "dispatch refused: {}",
                replay_message(&err)
            )));
        }

        let call = self.service.call_authorized_tool(
            Some(&self.server_name),
            &self.tool_name,
            params,
            self.service.call_timeout(),
            ctx.cancel.clone(),
        );
        match call.await {
            Ok(result) => {
                let text = mcp_content_to_text(&result.content);
                if result.is_error {
                    let message = summarize_text(&text, 240);
                    let error = if message.is_empty() {
                        "MCP tool returned an error".to_string()
                    } else {
                        format!("MCP tool error: {message}")
                    };
                    let _ = self.receipts.mark_failed(id, error.clone());
                    return Err(ToolError::Failed(error));
                }
                let summary = summarize_text(&text, 160);
                let _ = self
                    .receipts
                    .complete(id, (!summary.is_empty()).then_some(summary));
                Ok(successful_result(
                    text,
                    serde_json::json!({
                        "server_name": self.server_name,
                        "tool_name": self.tool_name,
                    }),
                ))
            }
            Err(McpServiceError::CancelledBeforeDispatch) => {
                self.receipts.mark_denied(
                    id,
                    &self.server_name,
                    &self.tool_name,
                    "cancelled before dispatch",
                );
                Err(ToolError::Cancelled)
            }
            Err(McpServiceError::CancelledAfterDispatch) => {
                let reason = "cancelled after dispatch; result unknown (no replay)".to_string();
                let _ = self.receipts.mark_unknown(id, reason.clone());
                Err(ToolError::Cancelled)
            }
            Err(McpServiceError::TimeoutAfterDispatch) => {
                let reason = "MCP call timed out after dispatch; result unknown".to_string();
                let _ = self.receipts.mark_unknown(id, reason.clone());
                Err(ToolError::Failed(reason))
            }
            Err(McpServiceError::ConnectionLost { message }) => {
                let reason = format!(
                    "MCP connection lost after dispatch; result unknown: {}",
                    summarize_text(&message, 120)
                );
                let _ = self.receipts.mark_unknown(id, reason.clone());
                Err(ToolError::Failed(reason))
            }
            Err(McpServiceError::NotConnected) => {
                let reason = "MCP service is not connected; call not dispatched".to_string();
                self.receipts
                    .mark_denied(id, &self.server_name, &self.tool_name, &reason);
                Err(ToolError::Failed(reason))
            }
            Err(McpServiceError::NotAuthorized { tool }) => {
                let reason = format!("tool '{tool}' is not authorized; call not dispatched");
                self.receipts
                    .mark_denied(id, &self.server_name, &self.tool_name, &reason);
                Err(ToolError::Failed(reason))
            }
            Err(McpServiceError::AuthFailed) => {
                let reason = "MCP authentication failed".to_string();
                let _ = self.receipts.mark_failed(id, reason.clone());
                Err(ToolError::Failed(reason))
            }
            Err(McpServiceError::Failed { message }) => {
                let reason = format!("MCP call failed: {}", summarize_text(&message, 180));
                let _ = self.receipts.mark_failed(id, reason.clone());
                Err(ToolError::Failed(reason))
            }
        }
    }
}

struct WhitelistedMcpToolSource {
    service: Arc<McpService>,
    policy: Arc<dyn ToolPolicy>,
    registry: Arc<ToolRegistry>,
    receipts: Arc<ReceiptTracker>,
    source_key: String,
}

#[async_trait]
impl ToolSource for WhitelistedMcpToolSource {
    async fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let catalog = self.service.authorized_catalog().await;
        let mut identities = Vec::new();
        let mut tools: Vec<Arc<dyn AgentTool>> = Vec::new();
        for entry in catalog {
            if !self
                .policy
                .is_allowed_for_model(&entry.server_name, &entry.tool.name)
            {
                continue;
            }
            let display_name = format!("{}__{}", entry.server_name, entry.tool.name);
            identities.push(ToolIdentity {
                display_name: display_name.clone(),
                server_name: entry.server_name.clone(),
                tool_name: entry.tool.name.clone(),
                target_scope: TargetScope::ExternalRead,
            });
            let description = entry.tool.description.clone().unwrap_or_else(|| {
                format!("MCP tool {} on {}", entry.tool.name, entry.server_name)
            });
            let schema = if entry.tool.input_schema.is_null() {
                serde_json::json!({"type": "object"})
            } else {
                entry.tool.input_schema.clone()
            };
            tools.push(Arc::new(AuthorizedMcpTool {
                server_name: entry.server_name,
                tool_name: entry.tool.name,
                display_name: display_name.clone(),
                label: display_name,
                description,
                schema,
                service: Arc::clone(&self.service),
                receipts: Arc::clone(&self.receipts),
            }));
        }
        self.registry.replace_source(&self.source_key, identities);
        tools
    }

    fn generation(&self) -> u64 {
        self.service.generation()
    }
}

// ---------------------------------------------------------------------------
// Policy gate: Required extension + before_tool + on_event truncation abort
// ---------------------------------------------------------------------------

#[derive(Default)]
struct GateState {
    truncations: StdMutex<Vec<String>>,
}

impl GateState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.truncations.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn clear(&self) {
        self.lock().clear();
    }

    fn record(&self, reason: String) {
        let mut guard = self.lock();
        if !guard.iter().any(|existing| existing == &reason) {
            guard.push(reason);
        }
    }

    fn reasons(&self) -> Vec<String> {
        self.lock().clone()
    }

    fn first(&self) -> Option<String> {
        self.lock().first().cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SnapshotCheck {
    Found(StopReason),
    NoAssistant,
    CallNotInLatestAssistant,
}

/// Locate the latest assistant message snapshot in the conversation and check
/// that it carries `tool_call_id`; do not assume the last conversation entry is
/// an assistant message (within one turn, earlier tool results follow it).
fn inspect_assistant_snapshot(messages: &[AgentMessage], tool_call_id: &str) -> SnapshotCheck {
    let Some(last_assistant) = messages
        .iter()
        .rev()
        .filter_map(|message| message.as_llm())
        .find(|message| matches!(message, Message::Assistant { .. }))
    else {
        return SnapshotCheck::NoAssistant;
    };
    let Message::Assistant {
        content,
        stop_reason,
        ..
    } = last_assistant
    else {
        return SnapshotCheck::NoAssistant;
    };
    let contains_call = content
        .iter()
        .any(|block| matches!(block, Content::ToolCall { id, .. } if id == tool_call_id));
    if !contains_call {
        return SnapshotCheck::CallNotInLatestAssistant;
    }
    SnapshotCheck::Found(stop_reason.clone())
}

struct PolicyExtension {
    policy: Arc<dyn ToolPolicy>,
    receipts: Arc<ReceiptTracker>,
    registry: Arc<ToolRegistry>,
    gate: Arc<GateState>,
    active_run: Arc<StdMutex<Option<ActiveRun>>>,
    emitter: Arc<StdMutex<Option<RunEmitter>>>,
    approval_handler: Option<Arc<dyn ApprovalHandler>>,
    approval_pause: Arc<ApprovalPauseTracker>,
}

impl PolicyExtension {
    #[allow(clippy::too_many_arguments)]
    fn new(
        policy: Arc<dyn ToolPolicy>,
        receipts: Arc<ReceiptTracker>,
        registry: Arc<ToolRegistry>,
        gate: Arc<GateState>,
        active_run: Arc<StdMutex<Option<ActiveRun>>>,
        emitter: Arc<StdMutex<Option<RunEmitter>>>,
        approval_handler: Option<Arc<dyn ApprovalHandler>>,
        approval_pause: Arc<ApprovalPauseTracker>,
    ) -> Self {
        Self {
            policy,
            receipts,
            registry,
            gate,
            active_run,
            emitter,
            approval_handler,
            approval_pause,
        }
    }
}

#[derive(Clone)]
struct RunEmitter {
    session_id: String,
    run_id: String,
    seq: Arc<StdMutex<u64>>,
    tx: mpsc::UnboundedSender<AppEvent>,
}

impl RunEmitter {
    fn new(session_id: String, run_id: String, tx: mpsc::UnboundedSender<AppEvent>) -> Self {
        Self {
            session_id,
            run_id,
            seq: Arc::new(StdMutex::new(0)),
            tx,
        }
    }

    fn emit(&self, kind: AppEventKind) -> u64 {
        let mut seq_guard = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        *seq_guard += 1;
        let seq = *seq_guard;
        let event = AppEvent {
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            seq,
            timestamp: Utc::now(),
            kind,
        };
        let _ = self.tx.send(event);
        seq
    }
}

#[async_trait]
impl Extension for PolicyExtension {
    fn name(&self) -> &str {
        "metis-tool-policy"
    }

    fn mode(&self) -> ExtensionMode {
        ExtensionMode::Required
    }

    async fn start_run(&self, run: &RunContext<'_>) -> Result<Box<dyn RunHooks>, ExtensionError> {
        let control_cancel = self
            .active_run
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|active| active.cancel.clone())
            .unwrap_or_default();
        let emitter = self
            .emitter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(Box::new(PolicyHooks {
            policy: Arc::clone(&self.policy),
            receipts: Arc::clone(&self.receipts),
            registry: Arc::clone(&self.registry),
            gate: Arc::clone(&self.gate),
            run_cancel: run.cancel.clone(),
            control_cancel,
            emitter,
            approval_handler: self.approval_handler.clone(),
            approval_pause: Arc::clone(&self.approval_pause),
        }))
    }
}

struct PolicyHooks {
    policy: Arc<dyn ToolPolicy>,
    receipts: Arc<ReceiptTracker>,
    registry: Arc<ToolRegistry>,
    gate: Arc<GateState>,
    run_cancel: CancellationToken,
    control_cancel: CancellationToken,
    emitter: Option<RunEmitter>,
    approval_handler: Option<Arc<dyn ApprovalHandler>>,
    approval_pause: Arc<ApprovalPauseTracker>,
}

impl PolicyHooks {
    fn deny(
        &self,
        tool_call_id: &str,
        server_name: &str,
        tool_name: &str,
        reason: String,
    ) -> ToolDecision {
        self.receipts.mark_denied(
            tool_call_id,
            server_name,
            tool_name,
            &summarize_text(&reason, 240),
        );
        tracing::info!(
            tool_call_id = %tool_call_id,
            server = %server_name,
            tool = %tool_name,
            reason = %summarize_text(&reason, 160),
            "tool call denied before dispatch"
        );
        ToolDecision::Deny(reason)
    }

    fn cancelled_reason(&self) -> Option<String> {
        if let Some(truncation) = self.gate.first() {
            return Some(format!("未派发：{truncation}"));
        }
        if self.control_cancel.is_cancelled() {
            return Some("取消：派发前收到用户取消".to_string());
        }
        if self.run_cancel.is_cancelled() {
            return Some("取消：本轮已中止，工具未派发".to_string());
        }
        None
    }

    async fn handle_approval(
        &self,
        tool_call_id: &str,
        server_name: &str,
        tool_name: &str,
        identity: &ToolIdentity,
        summary: String,
    ) -> ToolDecision {
        let Some(handler) = self.approval_handler.clone() else {
            let reason = format!("需要用户批准后才能执行：{}", summarize_text(&summary, 160));
            return self.deny(tool_call_id, server_name, tool_name, reason);
        };
        if let Some(reason) = self.cancelled_reason() {
            return self.deny(tool_call_id, server_name, tool_name, reason);
        }
        if let Err(err) = self.receipts.ensure_not_dispatched(
            tool_call_id,
            &identity.server_name,
            &identity.tool_name,
        ) {
            let reason = format!("拒绝重复派发：{}", replay_message(&err));
            tracing::warn!(
                tool_call_id = %tool_call_id,
                server = %identity.server_name,
                tool = %identity.tool_name,
                "duplicate tool call refused before approval"
            );
            return ToolDecision::Deny(reason);
        }
        if let Err(err) = self.receipts.mark_waiting_approval(tool_call_id) {
            let reason = format!("无法进入等待审批状态：{}", replay_message(&err));
            return self.deny(tool_call_id, server_name, tool_name, reason);
        }
        let (session_id, run_id) = match &self.emitter {
            Some(emitter) => (emitter.session_id.clone(), emitter.run_id.clone()),
            None => (String::new(), String::new()),
        };
        if let Some(emitter) = &self.emitter {
            emitter.emit(AppEventKind::ToolApprovalRequired {
                tool_call_id: tool_call_id.to_string(),
                server_name: identity.server_name.clone(),
                tool_name: identity.tool_name.clone(),
                summary: summary.clone(),
            });
        }
        let request = ApprovalRequest {
            session_id,
            run_id,
            tool_call_id: tool_call_id.to_string(),
            server_name: identity.server_name.clone(),
            tool_name: identity.tool_name.clone(),
            summary,
        };
        // Pause the active run timeout while a human is deciding; only cancel
        // tokens are observed during this wait.
        let pause_guard = self.approval_pause.enter();
        let decision = tokio::select! {
            biased;
            _ = self.control_cancel.cancelled() => None,
            _ = self.run_cancel.cancelled() => None,
            approved = handler.request_approval(request) => Some(approved),
        };
        drop(pause_guard);
        match decision {
            Some(true) => {
                if let Some(reason) = self.cancelled_reason() {
                    return self.deny(tool_call_id, server_name, tool_name, reason);
                }
                match self.receipts.approve_waiting(tool_call_id) {
                    Ok(_) => ToolDecision::Allow,
                    Err(err) => {
                        let reason = format!("审批状态异常：{}", replay_message(&err));
                        self.deny(tool_call_id, server_name, tool_name, reason)
                    }
                }
            }
            Some(false) => {
                let reason = "用户拒绝了该工具调用请求".to_string();
                self.deny(tool_call_id, server_name, tool_name, reason)
            }
            None => {
                let reason = self
                    .cancelled_reason()
                    .unwrap_or_else(|| "取消：等待审批期间收到用户取消".to_string());
                self.deny(tool_call_id, server_name, tool_name, reason)
            }
        }
    }
}

#[async_trait]
impl RunHooks for PolicyHooks {
    async fn before_tool(&self, call: &ToolCallRequest<'_>) -> ToolDecision {
        let tool_call_id = call.tool_call_id;
        let identity = self.registry.lookup(call.tool_name);
        let (server_name, tool_name) = match identity.as_ref() {
            Some(identity) => (identity.server_name.clone(), identity.tool_name.clone()),
            None => parse_display_name(call.tool_name),
        };

        if let Some(reason) = self.cancelled_reason() {
            return self.deny(tool_call_id, &server_name, &tool_name, reason);
        }

        let Some(identity) = identity else {
            let reason = format!(
                "工具 '{}' 未注册或不在本次已筛选的工具目录中",
                summarize_text(call.tool_name, 80)
            );
            return self.deny(tool_call_id, &server_name, &tool_name, reason);
        };

        let stop_reason = match inspect_assistant_snapshot(call.messages, tool_call_id) {
            SnapshotCheck::Found(reason) => reason,
            SnapshotCheck::NoAssistant => {
                let reason = "无法定位本轮助手消息快照，拒绝派发工具调用".to_string();
                self.gate.record(reason.clone());
                self.run_cancel.cancel();
                return self.deny(tool_call_id, &server_name, &tool_name, reason);
            }
            SnapshotCheck::CallNotInLatestAssistant => {
                let reason = "当前工具调用不在最新的助手消息快照中，拒绝派发工具调用".to_string();
                self.gate.record(reason.clone());
                self.run_cancel.cancel();
                return self.deny(tool_call_id, &server_name, &tool_name, reason);
            }
        };

        if stop_reason != StopReason::ToolUse {
            let reason = if stop_reason == StopReason::Length {
                "模型输出被截断（finish_reason=length），拒绝派发工具调用并中止本轮".to_string()
            } else {
                format!(
                    "assistant stop reason '{}' 不允许工具执行，拒绝派发工具调用并中止本轮",
                    stop_reason_label(&stop_reason)
                )
            };
            self.gate.record(reason.clone());
            self.run_cancel.cancel();
            return self.deny(tool_call_id, &server_name, &tool_name, reason);
        }

        if !self
            .policy
            .is_allowed_for_model(&identity.server_name, &identity.tool_name)
        {
            let reason = format!(
                "工具 '{}'（服务 '{}'）不在只读白名单中",
                identity.tool_name, identity.server_name
            );
            return self.deny(tool_call_id, &server_name, &tool_name, reason);
        }

        if call.args.as_object().is_none() {
            let reason = "无效参数：工具参数必须是 JSON 对象".to_string();
            return self.deny(tool_call_id, &server_name, &tool_name, reason);
        }

        let invocation = ToolInvocation {
            server_name: identity.server_name.clone(),
            tool_name: identity.tool_name.clone(),
            stop_reason,
            parsed_args: call.args.clone(),
            target_scope: identity.target_scope.clone(),
        };
        match self.policy.decide(&invocation) {
            ToolPolicyDecision::Allow => {
                if let Some(reason) = self.cancelled_reason() {
                    return self.deny(tool_call_id, &server_name, &tool_name, reason);
                }
                match self.receipts.ensure_not_dispatched(
                    tool_call_id,
                    &identity.server_name,
                    &identity.tool_name,
                ) {
                    Ok(_) => ToolDecision::Allow,
                    Err(err) => {
                        // Never overwrite a terminal/unknown receipt; deny the
                        // replay instead of dispatching it a second time.
                        let reason = format!("拒绝重复派发：{}", replay_message(&err));
                        tracing::warn!(
                            tool_call_id = %tool_call_id,
                            server = %identity.server_name,
                            tool = %identity.tool_name,
                            "duplicate tool call refused"
                        );
                        ToolDecision::Deny(reason)
                    }
                }
            }
            ToolPolicyDecision::Deny { reason } => {
                self.deny(tool_call_id, &server_name, &tool_name, reason)
            }
            ToolPolicyDecision::RequireApproval { summary } => {
                self.handle_approval(tool_call_id, &server_name, &tool_name, &identity, summary)
                    .await
            }
        }
    }

    fn on_event(&self, event: &AgentEvent) {
        let AgentEvent::MessageEnd { message } = event else {
            return;
        };
        let AgentMessage::Llm(Message::Assistant {
            content,
            stop_reason,
            ..
        }) = message
        else {
            return;
        };
        if *stop_reason == StopReason::ToolUse {
            return;
        }
        if *stop_reason == StopReason::Length {
            self.gate.record(
                "模型输出被截断（finish_reason=length），已拒绝工具派发并中止本轮，不再请求模型"
                    .to_string(),
            );
            self.run_cancel.cancel();
            return;
        }
        let has_tool_calls = content
            .iter()
            .any(|block| matches!(block, Content::ToolCall { .. }));
        if has_tool_calls {
            self.gate.record(format!(
                "assistant stop reason '{}' 不允许工具执行，已拒绝派发并中止本轮",
                stop_reason_label(stop_reason)
            ));
            self.run_cancel.cancel();
        }
    }
}

// ---------------------------------------------------------------------------
// Event translation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct AssistantInfo {
    stop_reason: StopReason,
    text: String,
    error_message: Option<String>,
}

fn assistant_info_from_message(message: &Message) -> Option<AssistantInfo> {
    let Message::Assistant {
        content,
        stop_reason,
        error_message,
        ..
    } = message
    else {
        return None;
    };
    let text = content
        .iter()
        .filter_map(|block| match block {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    Some(AssistantInfo {
        stop_reason: stop_reason.clone(),
        text,
        error_message: error_message.clone(),
    })
}

struct EventTranslator {
    emitter: RunEmitter,
    registry: Arc<ToolRegistry>,
    receipts: Arc<ReceiptTracker>,
    gate: Arc<GateState>,
    touched: HashSet<String>,
    finished_emitted: HashSet<String>,
    last_assistant: Option<AssistantInfo>,
    agent_end_messages: Option<Vec<AgentMessage>>,
}

impl EventTranslator {
    fn new(
        emitter: RunEmitter,
        registry: Arc<ToolRegistry>,
        receipts: Arc<ReceiptTracker>,
        gate: Arc<GateState>,
    ) -> Self {
        Self {
            emitter,
            registry,
            receipts,
            gate,
            touched: HashSet::new(),
            finished_emitted: HashSet::new(),
            last_assistant: None,
            agent_end_messages: None,
        }
    }

    fn emit(&mut self, _tx: &mpsc::UnboundedSender<AppEvent>, kind: AppEventKind) {
        self.emitter.emit(kind);
    }

    fn identity_for(&self, display_name: &str) -> ToolIdentity {
        self.registry
            .lookup(display_name)
            .unwrap_or_else(|| fallback_identity(display_name))
    }

    fn emit_finished_once(&mut self, tx: &mpsc::UnboundedSender<AppEvent>, receipt: ToolReceipt) {
        if self.finished_emitted.insert(receipt.tool_call_id.clone()) {
            self.emit(
                tx,
                AppEventKind::ToolFinished {
                    receipt: receipt.clone(),
                },
            );
        }
    }

    fn handle(&mut self, event: AgentEvent, tx: &mpsc::UnboundedSender<AppEvent>) {
        match event {
            AgentEvent::MessageUpdate {
                delta: StreamDelta::Text { delta },
                ..
            } => {
                self.emit(tx, AppEventKind::TextDelta { delta });
            }
            AgentEvent::MessageEnd { message } => {
                if let AgentMessage::Llm(llm) = &message
                    && let Some(info) = assistant_info_from_message(llm)
                {
                    self.last_assistant = Some(info);
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                let identity = self.identity_for(&tool_name);
                self.touched.insert(tool_call_id.clone());
                if !self.receipts.contains(&tool_call_id) {
                    let _ = self.receipts.ensure_not_dispatched(
                        &tool_call_id,
                        &identity.server_name,
                        &identity.tool_name,
                    );
                }
                let redacted_args = redact_args(&args);
                tracing::debug!(
                    tool_call_id = %tool_call_id,
                    server = %identity.server_name,
                    tool = %identity.tool_name,
                    "tool requested by model"
                );
                self.emit(
                    tx,
                    AppEventKind::ToolRequested {
                        tool_call_id,
                        server_name: identity.server_name,
                        tool_name: identity.tool_name,
                        redacted_args,
                    },
                );
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                let identity = self.identity_for(&tool_name);
                self.touched.insert(tool_call_id.clone());
                if !self.receipts.contains(&tool_call_id) {
                    let _ = self.receipts.ensure_not_dispatched(
                        &tool_call_id,
                        &identity.server_name,
                        &identity.tool_name,
                    );
                }
                let result_text = tool_result_text(&result);
                if let Some(existing) = self.receipts.get(&tool_call_id) {
                    match existing.phase {
                        ToolPhase::NotDispatched | ToolPhase::WaitingApproval => {
                            let reason = self.gate.first().unwrap_or_else(|| {
                                let text = summarize_text(&result_text, 240);
                                if text.is_empty() {
                                    "not dispatched".to_string()
                                } else {
                                    text
                                }
                            });
                            self.receipts.mark_denied(
                                &tool_call_id,
                                &identity.server_name,
                                &identity.tool_name,
                                &reason,
                            );
                        }
                        ToolPhase::Dispatched => {
                            if is_error {
                                let _ = self.receipts.mark_unknown(
                                    &tool_call_id,
                                    "tool ended without a confirmed receipt; result unknown"
                                        .to_string(),
                                );
                            } else {
                                let summary = summarize_text(&result_text, 160);
                                let _ = self.receipts.complete(
                                    &tool_call_id,
                                    (!summary.is_empty()).then_some(summary),
                                );
                            }
                        }
                        ToolPhase::Completed
                        | ToolPhase::Denied
                        | ToolPhase::Failed
                        | ToolPhase::Unknown => {}
                    }
                }
                let Some(receipt) = self.receipts.get(&tool_call_id) else {
                    return;
                };
                self.emit_finished_once(tx, receipt.clone());
                if receipt.phase == ToolPhase::Completed && identity.tool_name == "web_search" {
                    let default_source = if identity.server_name == "unknown" {
                        "mcp"
                    } else {
                        identity.server_name.as_str()
                    };
                    if let Ok(items) = parse_search_results(&result_text, 10, default_source)
                        && !items.is_empty()
                    {
                        let sources = items
                            .into_iter()
                            .map(|item| SourceLink {
                                title: item.title,
                                url: item.url,
                                snippet: (!item.snippet.is_empty()).then_some(item.snippet),
                                provider: (!item.source.is_empty()).then_some(item.source),
                            })
                            .collect();
                        self.emit(tx, AppEventKind::SourcesAttached { sources });
                    }
                }
            }
            AgentEvent::AgentEnd { messages, .. } => {
                self.agent_end_messages = Some(messages);
            }
            _ => {}
        }
    }

    fn final_assistant_info(&self) -> Option<AssistantInfo> {
        if let Some(messages) = &self.agent_end_messages
            && let Some(info) = messages
                .iter()
                .rev()
                .filter_map(|message| message.as_llm())
                .find_map(assistant_info_from_message)
        {
            return Some(info);
        }
        self.last_assistant.clone()
    }
}

// ---------------------------------------------------------------------------
// Active run + adapter
// ---------------------------------------------------------------------------

struct ActiveRun {
    run_id: String,
    cancel: CancellationToken,
}

pub struct AgentAdapter {
    agent: AsyncMutex<Agent>,
    registry: Arc<ToolRegistry>,
    receipts: Arc<ReceiptTracker>,
    gate: Arc<GateState>,
    active_run: Arc<StdMutex<Option<ActiveRun>>>,
    run_emitter: Arc<StdMutex<Option<RunEmitter>>>,
    run_slot: AsyncMutex<()>,
    run_timeout: Duration,
    approval_pause: Arc<ApprovalPauseTracker>,
}

impl AgentAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        let AdapterConfig {
            provider,
            policy,
            static_tools,
            mcp_services,
            approval_handler,
            run_timeout,
            max_stop_continues,
            retry,
        } = config;

        let registry = Arc::new(ToolRegistry::new());
        let receipts = Arc::new(ReceiptTracker::new());
        let gate = Arc::new(GateState::default());
        let active_run = Arc::new(StdMutex::new(Option::<ActiveRun>::None));
        let run_emitter = Arc::new(StdMutex::new(Option::<RunEmitter>::None));
        let approval_pause = Arc::new(ApprovalPauseTracker::new());

        let mut advertised_static_tools: Vec<Box<dyn AgentTool>> = Vec::new();
        for registration in static_tools {
            let display_name = registration.tool.name().to_string();
            let tool_name = logical_static_tool_name(&registration.server_name, &display_name);
            registry.register_static(
                &registration.server_name,
                &display_name,
                &tool_name,
                registration.target_scope.clone(),
            );
            if !policy.is_allowed_for_model(&registration.server_name, &tool_name) {
                continue;
            }
            advertised_static_tools.push(Box::new(TrackedStaticTool::new(
                registration.tool,
                registration.server_name,
                Arc::clone(&receipts),
            )));
        }

        let extension = PolicyExtension::new(
            Arc::clone(&policy),
            Arc::clone(&receipts),
            Arc::clone(&registry),
            Arc::clone(&gate),
            Arc::clone(&active_run),
            Arc::clone(&run_emitter),
            approval_handler,
            Arc::clone(&approval_pause),
        );

        let mut agent =
            Agent::from_provider(TimeoutProvider::new(&provider), provider.to_model_config())
                .with_api_key(provider.api_key_value().to_string())
                .with_retry_config(retry)
                .with_max_stop_continues(max_stop_continues)
                .without_context_management()
                .with_tools(advertised_static_tools)
                .with_extension(extension);

        if let Some(prompt) = provider.system_prompt() {
            agent = agent.with_system_prompt(prompt.to_string());
        }

        for (index, service) in mcp_services.into_iter().enumerate() {
            agent = agent.with_tool_source(WhitelistedMcpToolSource {
                service,
                policy: Arc::clone(&policy),
                registry: Arc::clone(&registry),
                receipts: Arc::clone(&receipts),
                source_key: format!("mcp-{index}"),
            });
        }

        Self {
            agent: AsyncMutex::new(agent),
            registry,
            receipts,
            gate,
            active_run,
            run_emitter,
            run_slot: AsyncMutex::new(()),
            run_timeout,
            approval_pause,
        }
    }

    pub fn receipts(&self) -> Vec<ToolReceipt> {
        self.receipts.list()
    }

    /// Request cancellation of the active run. Returns `true` if a run was
    /// active.
    pub fn cancel(&self) -> bool {
        let guard = self.active_run.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(active) => {
                tracing::info!(run_id = %active.run_id, "agent run cancellation requested");
                active.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Deliver a steering message (e.g. `Ctrl + Enter`) to the active run.
    pub async fn steer(&self, content: impl Into<String>) -> Result<(), AdapterError> {
        let text = content.into();
        if text.trim().is_empty() {
            return Err(AdapterError::EmptySteer);
        }
        {
            let guard = self.active_run.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                return Err(AdapterError::NoActiveRun);
            }
        }
        let agent = self.agent.lock().await;
        if !agent.is_streaming() {
            return Err(AdapterError::NoActiveRun);
        }
        agent.steer(AgentMessage::Llm(Message::user(text)));
        Ok(())
    }

    pub async fn run_turn(
        &self,
        request: RunRequest,
        events: mpsc::UnboundedSender<AppEvent>,
    ) -> Result<RunOutcome, AdapterError> {
        let current_message = user_message_with_attachments(&request.prompt, &request.attachments);
        let Some(current_message) = current_message else {
            return Err(AdapterError::EmptyPrompt);
        };
        let _run_guard = self.run_slot.lock().await;
        self.gate.clear();
        let prior_receipt_ids: HashSet<String> = self.receipts.ids().into_iter().collect();

        let control = CancellationToken::new();
        {
            let mut slot = self.active_run.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(ActiveRun {
                run_id: request.run_id.clone(),
                cancel: control.clone(),
            });
        }

        let emitter = RunEmitter::new(
            request.session_id.clone(),
            request.run_id.clone(),
            events.clone(),
        );
        {
            let mut slot = self.run_emitter.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(emitter.clone());
        }
        let mut translator = EventTranslator::new(
            emitter,
            Arc::clone(&self.registry),
            Arc::clone(&self.receipts),
            Arc::clone(&self.gate),
        );
        translator.emit(&events, AppEventKind::RunStarted);
        tracing::info!(
            session_id = %request.session_id,
            run_id = %request.run_id,
            "agent run started"
        );

        let restored_history = history_to_agent_messages(&request.history);
        let mut rx = {
            let mut agent = self.agent.lock().await;
            // Replace (never append) so follow-ups see exactly the durable
            // session history and stale turns from previous runs never leak.
            agent.replace_messages(restored_history);
            if request.attachments.is_empty() {
                agent.prompt(request.prompt.clone()).await
            } else {
                agent
                    .prompt_messages(vec![AgentMessage::Llm(current_message)])
                    .await
            }
        };

        let timeout = request.timeout.unwrap_or(self.run_timeout);
        let mut pause_rx = self.approval_pause.subscribe();
        let mut active_elapsed = Duration::ZERO;
        let mut last_tick = tokio::time::Instant::now();
        let mut was_paused = self.approval_pause.is_paused();
        let cancel_wait = control.cancelled();
        tokio::pin!(cancel_wait);

        let mut user_cancelled = false;
        let mut timed_out = false;
        let mut agent_aborted = false;
        let mut drain_deadline: Option<tokio::time::Instant> = None;
        let mut pause_watch_closed = false;

        loop {
            let now = tokio::time::Instant::now();
            let paused = self.approval_pause.is_paused();
            if !was_paused {
                // Count active time from the previous tick up to now (including
                // the tiny interval before a pause was observed).
                active_elapsed =
                    active_elapsed.saturating_add(now.saturating_duration_since(last_tick));
            }
            was_paused = paused;
            last_tick = now;

            let timeout_active = !timed_out && !user_cancelled && !paused;
            let remaining = timeout.saturating_sub(active_elapsed);
            let timeout_wait = async move {
                if timeout_active {
                    tokio::time::sleep(remaining).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(timeout_wait);

            let pause_changed = pause_rx.changed();
            tokio::pin!(pause_changed);

            let drain_snapshot = drain_deadline;
            let drain_wait = async move {
                match drain_snapshot {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(drain_wait);
            tokio::select! {
                biased;
                _ = &mut cancel_wait, if !user_cancelled && !timed_out => {
                    user_cancelled = true;
                    drain_deadline = Some(tokio::time::Instant::now() + DRAIN_AFTER_ABORT);
                    if !agent_aborted {
                        agent_aborted = true;
                        self.agent.lock().await.abort();
                    }
                }
                result = &mut pause_changed, if !pause_watch_closed => {
                    if result.is_err() {
                        pause_watch_closed = true;
                    }
                }
                _ = &mut timeout_wait, if timeout_active => {
                    if self.approval_pause.is_paused() {
                        // An approval wait started concurrently with the deadline;
                        // freeze active timing and re-evaluate on the next tick.
                        continue;
                    }
                    timed_out = true;
                    drain_deadline = Some(tokio::time::Instant::now() + DRAIN_AFTER_ABORT);
                    if !agent_aborted {
                        agent_aborted = true;
                        self.agent.lock().await.abort();
                    }
                }
                _ = &mut drain_wait, if drain_deadline.is_some() => {
                    tracing::warn!(
                        run_id = %request.run_id,
                        "agent run did not finish within drain window after abort"
                    );
                    break;
                }
                event = rx.recv() => {
                    match event {
                        Some(event) => translator.handle(event, &events),
                        None => break,
                    }
                }
            }
        }

        {
            let mut slot = self.active_run.lock().unwrap_or_else(|e| e.into_inner());
            *slot = None;
        }
        {
            let mut agent = self.agent.lock().await;
            agent.finish().await;
            agent.clear_all_queues();
        }

        let assistant_info = translator.final_assistant_info();
        let mut truncations = self.gate.reasons();
        if let Some(info) = &assistant_info
            && info.stop_reason == StopReason::Length
        {
            let reason = "模型输出被截断（finish_reason=length），本轮未完成".to_string();
            if truncations.is_empty() {
                truncations.push(reason);
            }
        }
        let truncated = !truncations.is_empty()
            || matches!(
                assistant_info.as_ref().map(|info| &info.stop_reason),
                Some(StopReason::Length)
            );
        let truncation_reason = truncations.first().cloned();

        let aborted = user_cancelled || timed_out || truncated;
        for receipt in self.receipts.finalize_pending(aborted) {
            translator.touched.insert(receipt.tool_call_id.clone());
            translator.emit_finished_once(&events, receipt);
        }
        let all_receipts = self.receipts.list();
        for receipt in &all_receipts {
            if !prior_receipt_ids.contains(&receipt.tool_call_id) {
                translator.touched.insert(receipt.tool_call_id.clone());
                translator.emit_finished_once(&events, receipt.clone());
            }
        }

        for reason in &truncations {
            translator.emit(
                &events,
                AppEventKind::RunTruncated {
                    reason: reason.clone(),
                },
            );
        }

        let final_stop = assistant_info.as_ref().map(|info| info.stop_reason.clone());
        let (status, message) = if user_cancelled {
            (RunStatus::Cancelled, Some("用户已取消本轮".to_string()))
        } else if timed_out {
            (
                RunStatus::Failed,
                Some(format!(
                    "本轮运行超时（{} ms），已中止",
                    timeout.as_millis()
                )),
            )
        } else if truncated {
            (
                RunStatus::Failed,
                truncation_reason
                    .clone()
                    .or_else(|| Some("本轮输出被截断".to_string())),
            )
        } else {
            match &final_stop {
                Some(StopReason::Stop) => (
                    RunStatus::Succeeded,
                    assistant_info
                        .as_ref()
                        .map(|info| info.text.clone())
                        .filter(|text| !text.trim().is_empty()),
                ),
                Some(StopReason::Error) => (
                    RunStatus::Failed,
                    Some(assistant_failure_message(
                        assistant_info.as_ref(),
                        "模型返回错误",
                    )),
                ),
                Some(StopReason::Refusal) => (
                    RunStatus::Failed,
                    Some(assistant_failure_message(
                        assistant_info.as_ref(),
                        "模型拒绝回答（refusal）",
                    )),
                ),
                Some(StopReason::Aborted) => (RunStatus::Cancelled, Some("本轮已中止".to_string())),
                Some(StopReason::ToolUse) => (
                    RunStatus::Failed,
                    Some("模型停在 tool_use 状态，但本轮未继续请求模型".to_string()),
                ),
                Some(StopReason::Length) => (
                    RunStatus::Failed,
                    truncation_reason
                        .clone()
                        .or_else(|| Some("模型输出被截断（finish_reason=length）".to_string())),
                ),
                Some(_) => (
                    RunStatus::Failed,
                    Some("模型返回了无法识别的停止原因".to_string()),
                ),
                None => (RunStatus::Failed, Some("本轮未收到助手回复".to_string())),
            }
        };

        let receipts = all_receipts
            .into_iter()
            .filter(|receipt| translator.touched.contains(&receipt.tool_call_id))
            .collect::<Vec<_>>();

        translator.emit(
            &events,
            AppEventKind::RunFinished {
                status,
                message: message.clone(),
            },
        );
        {
            let mut slot = self.run_emitter.lock().unwrap_or_else(|e| e.into_inner());
            *slot = None;
        }
        tracing::info!(
            session_id = %request.session_id,
            run_id = %request.run_id,
            status = ?status,
            "agent run finished"
        );

        Ok(RunOutcome {
            session_id: request.session_id,
            run_id: request.run_id,
            status,
            message,
            truncated,
            truncation_reason,
            stop_reason: final_stop
                .as_ref()
                .map(|reason| stop_reason_label(reason).to_string()),
            receipts,
        })
    }
}

fn assistant_failure_message(info: Option<&AssistantInfo>, fallback: &str) -> String {
    info.and_then(|info| info.error_message.as_deref())
        .map(|message| summarize_text(message, 300))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use yoagent::Usage;

    fn assistant_with_tool_call(stop_reason: StopReason, call_id: &str) -> Message {
        Message::assistant(
            vec![Content::tool_call(
                call_id,
                "magpie__web_search",
                serde_json::json!({"query": "rust"}),
            )],
            stop_reason,
            "test-model",
            "test-provider",
            Usage::default(),
        )
    }

    #[test]
    fn snapshot_uses_latest_assistant_not_last_message() {
        // Conversation ends with a tool result from an earlier call in the same
        // turn; the assistant snapshot with the next call is earlier.
        let assistant = AgentMessage::Llm(assistant_with_tool_call(StopReason::ToolUse, "call-2"));
        let tool_result = AgentMessage::Llm(Message::ToolResult {
            tool_call_id: "call-1".to_string(),
            tool_name: "magpie__web_search".to_string(),
            content: vec![Content::Text {
                text: "previous result".to_string(),
            }],
            is_error: false,
            timestamp: 0,
        });
        let messages = vec![
            AgentMessage::Llm(Message::user("question")),
            assistant,
            tool_result,
        ];
        assert_eq!(
            inspect_assistant_snapshot(&messages, "call-2"),
            SnapshotCheck::Found(StopReason::ToolUse)
        );
        assert_eq!(
            inspect_assistant_snapshot(&messages, "call-1"),
            SnapshotCheck::CallNotInLatestAssistant
        );
        assert_eq!(
            inspect_assistant_snapshot(&messages[..1], "call-2"),
            SnapshotCheck::NoAssistant
        );
    }

    #[test]
    fn snapshot_reports_length_and_non_tooluse_stop_reasons() {
        let messages = vec![AgentMessage::Llm(assistant_with_tool_call(
            StopReason::Length,
            "call-len",
        ))];
        assert_eq!(
            inspect_assistant_snapshot(&messages, "call-len"),
            SnapshotCheck::Found(StopReason::Length)
        );

        let messages = vec![AgentMessage::Llm(assistant_with_tool_call(
            StopReason::Stop,
            "call-stop",
        ))];
        assert_eq!(
            inspect_assistant_snapshot(&messages, "call-stop"),
            SnapshotCheck::Found(StopReason::Stop)
        );
    }
}
