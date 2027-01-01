//! Session metadata, the in-memory translation context, and the cross-session
//! run/queue coordinator.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

use crate::contracts::{
    AppEvent, AppEventKind, ChatMessage, ImageAttachment, MessageRole, RunId, RunStatus, SessionId,
    ToolCallId, ToolPhase, ToolPolicyDecision,
};
use crate::events::{EventGate, EventRejection};
use crate::queue::{MessageQueue, QueueError, QueueState, QueuedMessage};
use crate::run::{RunState, RunTransitionError, ToolCallRecord, ToolTransitionError};

pub const CURRENT_MESSAGE_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub title: String,
    pub scroll_anchor: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Per-session workspace root. `None` means the built-in default
    /// (`<home>/workspace`); legacy rows deserialize to `None`.
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
}

impl SessionInfo {
    pub fn new(title: impl Into<String>, now: DateTime<Utc>) -> Self {
        Self::with_id(Uuid::new_v4().to_string(), title, now)
    }

    pub fn with_id(id: impl Into<SessionId>, title: impl Into<String>, now: DateTime<Utc>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            scroll_anchor: None,
            created_at: now,
            updated_at: now,
            workspace_root: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub session_id: SessionId,
    pub content: String,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub attachments: Vec<ImageAttachment>,
    /// Next composer-local image ordinal. Monotonic within the draft so a
    /// deleted image number is never reused.
    #[serde(default)]
    pub next_number: u32,
}

impl Draft {
    pub fn new(
        session_id: impl Into<SessionId>,
        content: impl Into<String>,
        updated_at: DateTime<Utc>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            content: content.into(),
            updated_at,
            attachments: Vec::new(),
            next_number: 0,
        }
    }
}

/// Persistence scope marker. Translation runs are always memory-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextScope {
    EphemeralMemory,
    PersistentConversation,
}

/// Standalone translation card context.
///
/// The context lives only in memory, is never written to the main session
/// history, and never reaches the store. A main-session [`ChatMessage`] is
/// created only when the user explicitly calls
/// [`TranslationContext::add_to_current_conversation`] (or
/// [`TranslationContext::to_main_session_message`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationContext {
    source_text: String,
    translated_text: Option<String>,
    scope: ContextScope,
}

impl TranslationContext {
    pub fn new(source_text: impl Into<String>) -> Self {
        Self {
            source_text: source_text.into(),
            translated_text: None,
            scope: ContextScope::EphemeralMemory,
        }
    }

    pub fn scope(&self) -> ContextScope {
        self.scope
    }

    pub fn is_ephemeral(&self) -> bool {
        self.scope == ContextScope::EphemeralMemory
    }

    /// Translation context is never persisted.
    pub fn is_persisted(&self) -> bool {
        false
    }

    pub fn source_text(&self) -> &str {
        &self.source_text
    }

    pub fn translated_text(&self) -> Option<&str> {
        self.translated_text.as_deref()
    }

    pub fn set_translated_text(&mut self, text: impl Into<String>) {
        self.translated_text = Some(text.into());
    }

    pub fn clear(&mut self) {
        self.source_text.clear();
        self.translated_text = None;
    }

    pub fn is_empty(&self) -> bool {
        self.source_text.is_empty() && self.translated_text.is_none()
    }

    /// Build the single main-session message produced by the explicit
    /// "add to current conversation" action. Returns `None` until a non-empty
    /// translation exists.
    pub fn to_main_session_message(&self, session_id: &str) -> Option<ChatMessage> {
        let translated = self.translated_text.as_deref()?;
        if translated.trim().is_empty() {
            return None;
        }
        let content = format!("【翻译】\n原文：{}\n译文：{}", self.source_text, translated);
        Some(ChatMessage {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            role: MessageRole::User,
            content,
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: Some(json!({ "kind": "translation_commit" })),
            created_at: Utc::now(),
            attachments: Vec::new(),
        })
    }

    /// Explicit "加入当前对话" action.
    pub fn add_to_current_conversation(&self, session_id: &str) -> Option<ChatMessage> {
        self.to_main_session_message(session_id)
    }
}

/// Result of submitting a normal message to a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    RunStarted(RunState),
    Queued(QueuedMessage),
}

/// Result of dispatching the next queued message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub queued_message: QueuedMessage,
    pub run: RunState,
}

/// Summary of a successfully applied event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventApplied {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub seq: u64,
    pub run_status: RunStatus,
    pub run_finished: bool,
    pub queue_state: QueueState,
    pub dispatch_ready: bool,
    pub truncation_reason: Option<String>,
}

#[derive(Debug, Error)]
pub enum CoordinatorError {
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),
    #[error("run not found: {0}")]
    RunNotFound(RunId),
    #[error("session {session_id} already has an active run {run_id}")]
    RunAlreadyActive {
        session_id: SessionId,
        run_id: RunId,
    },
    #[error("session {0} has no active run")]
    NoActiveRun(SessionId),
    #[error("session {0} is busy or its queue is not empty")]
    SessionBusy(SessionId),
    #[error("message content cannot be empty")]
    EmptyMessage,
    #[error(transparent)]
    Queue(#[from] QueueError),
    #[error(transparent)]
    Event(#[from] EventRejection),
    #[error(transparent)]
    RunTransition(#[from] RunTransitionError),
    #[error(transparent)]
    ToolTransition(#[from] ToolTransitionError),
    #[error("duplicate tool call id: {0}")]
    DuplicateToolCall(ToolCallId),
    #[error("unknown tool call: {0}")]
    UnknownToolCall(ToolCallId),
    #[error("tool call {tool_call_id} does not belong to run {run_id}")]
    ToolCallRunMismatch {
        tool_call_id: ToolCallId,
        run_id: RunId,
    },
}

/// Thread-safe coordinator enforcing:
/// - at most one active run per session, while different sessions run
///   concurrently;
/// - core-owned per-session queues that pause on failure/cancel/recovery;
/// - single-dispatcher claiming through `&mut` queue access under one mutex;
/// - monotonic event de-duplication and rejection of late events for finished
///   or superseded runs.
#[derive(Debug)]
pub struct SessionCoordinator {
    inner: Mutex<CoordinatorInner>,
}

#[derive(Debug)]
struct CoordinatorInner {
    sessions: HashMap<SessionId, SessionInfo>,
    active_session: Option<SessionId>,
    active_runs: HashMap<SessionId, RunId>,
    runs: HashMap<RunId, RunState>,
    queues: HashMap<SessionId, MessageQueue>,
    gate: EventGate,
    tool_calls: HashMap<ToolCallId, ToolCallRecord>,
    /// Tool calls currently blocked on the user's approval, keyed to their run.
    waiting_approvals: HashMap<ToolCallId, RunId>,
}

impl Default for SessionCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionCoordinator {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(CoordinatorInner {
                sessions: HashMap::new(),
                active_session: None,
                active_runs: HashMap::new(),
                runs: HashMap::new(),
                queues: HashMap::new(),
                gate: EventGate::new(),
                tool_calls: HashMap::new(),
                waiting_approvals: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CoordinatorInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- session management -------------------------------------------------

    pub fn create_session(&self, title: impl Into<String>) -> SessionInfo {
        let mut inner = self.lock();
        let session = SessionInfo::new(title, Utc::now());
        let id = session.id.clone();
        inner
            .queues
            .insert(id.clone(), MessageQueue::new(id.clone()));
        inner.sessions.insert(id.clone(), session.clone());
        if inner.active_session.is_none() {
            inner.active_session = Some(id);
        }
        session
    }

    pub fn session(&self, session_id: &str) -> Option<SessionInfo> {
        self.lock().sessions.get(session_id).cloned()
    }

    pub fn sessions(&self) -> Vec<SessionInfo> {
        let inner = self.lock();
        let mut sessions: Vec<SessionInfo> = inner.sessions.values().cloned().collect();
        sessions.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        sessions
    }

    pub fn active_session_id(&self) -> Option<SessionId> {
        self.lock().active_session.clone()
    }

    pub fn switch_session(&self, session_id: &str) -> Result<SessionInfo, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        inner.active_session = Some(session_id.to_string());
        Ok(inner
            .sessions
            .get(session_id)
            .expect("session exists after ensure")
            .clone())
    }

    /// Register a session loaded from durable storage. Existing sessions keep
    /// their in-memory queue and metadata untouched.
    pub fn register_session(&self, session: SessionInfo) {
        let mut inner = self.lock();
        let id = session.id.clone();
        inner
            .queues
            .entry(id.clone())
            .or_insert_with(|| MessageQueue::new(id));
        inner.sessions.insert(session.id.clone(), session);
    }

    /// Restore a persisted queue for a known session without changing its
    /// active/paused state beyond the supplied snapshot.
    pub fn restore_queue(
        &self,
        session_id: &str,
        state: QueueState,
        items: Vec<QueuedMessage>,
    ) -> Result<(), CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        inner.queues.insert(
            session_id.to_string(),
            MessageQueue::restore(session_id, state, items),
        );
        Ok(())
    }

    /// Set (or clear) the active session pointer without creating sessions.
    pub fn set_active_session(&self, session_id: Option<&str>) -> Result<(), CoordinatorError> {
        let mut inner = self.lock();
        if let Some(session_id) = session_id {
            inner.ensure_session(session_id)?;
            inner.active_session = Some(session_id.to_string());
        } else {
            inner.active_session = None;
        }
        Ok(())
    }

    /// Update the display title of a registered session.
    pub fn set_session_title(&self, session_id: &str, title: impl Into<String>) {
        let mut inner = self.lock();
        if let Some(session) = inner.sessions.get_mut(session_id) {
            session.title = title.into();
        }
    }

    /// Update the persisted workspace root metadata of a registered session.
    /// `None` restores the built-in default workspace.
    pub fn set_session_workspace(
        &self,
        session_id: &str,
        workspace_root: Option<PathBuf>,
    ) -> Result<SessionInfo, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let session = inner
            .sessions
            .get_mut(session_id)
            .expect("session exists after ensure");
        session.workspace_root = workspace_root;
        Ok(session.clone())
    }

    /// Drop all in-memory sessions, runs, queues and tool records. Used after
    /// a physical history clear.
    pub fn reset(&self) {
        let mut inner = self.lock();
        inner.sessions.clear();
        inner.active_runs.clear();
        inner.runs.clear();
        inner.queues.clear();
        inner.tool_calls.clear();
        inner.waiting_approvals.clear();
        inner.active_session = None;
        inner.gate = EventGate::new();
    }

    // ---- runs and queue dispatch -------------------------------------------

    /// Submit a normal message. While the session is busy, its queue is
    /// paused, or earlier queued messages are waiting, the message is appended
    /// to the core-owned queue instead of using a framework follow-up queue.
    pub fn submit_message(
        &self,
        session_id: &str,
        content: impl Into<String>,
    ) -> Result<SubmitOutcome, CoordinatorError> {
        let content = content.into();
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        if content.trim().is_empty() {
            return Err(CoordinatorError::EmptyMessage);
        }

        let busy = inner.active_runs.contains_key(session_id);
        let queue = inner
            .queues
            .get_mut(session_id)
            .expect("session queue exists for known session");
        let should_queue = busy || queue.is_paused() || !queue.is_empty();
        if should_queue {
            let item = queue.enqueue(content)?;
            return Ok(SubmitOutcome::Queued(item));
        }

        let run = inner.start_run_locked(session_id);
        Ok(SubmitOutcome::RunStarted(run))
    }

    /// Submit a message that must start immediately and must never enter the
    /// queue. Busy sessions, paused queues, and non-empty queues are rejected
    /// atomically under the coordinator lock, so callers that carry payloads
    /// the queue cannot preserve (image attachments) can give the draft back
    /// instead of racing a separate pre-check and losing it.
    pub fn submit_message_immediate(
        &self,
        session_id: &str,
        content: impl Into<String>,
    ) -> Result<RunState, CoordinatorError> {
        let content = content.into();
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        if content.trim().is_empty() {
            return Err(CoordinatorError::EmptyMessage);
        }
        let busy = inner.active_runs.contains_key(session_id);
        let queue = inner
            .queues
            .get(session_id)
            .expect("session queue exists for known session");
        if busy || queue.is_paused() || !queue.is_empty() {
            return Err(CoordinatorError::SessionBusy(session_id.to_string()));
        }
        Ok(inner.start_run_locked(session_id))
    }

    /// Explicitly start a run for an idle session. Fails when the session
    /// already has an active run.
    pub fn start_run(&self, session_id: &str) -> Result<RunState, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        if let Some(run_id) = inner.active_runs.get(session_id) {
            return Err(CoordinatorError::RunAlreadyActive {
                session_id: session_id.to_string(),
                run_id: run_id.clone(),
            });
        }
        Ok(inner.start_run_locked(session_id))
    }

    /// Dispatch the next queued message if the session is idle and the queue is
    /// active. Only one concurrent caller can claim an item because the queue
    /// pop and run creation happen under the same lock.
    pub fn dispatch_next(
        &self,
        session_id: &str,
    ) -> Result<Option<DispatchOutcome>, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        if inner.active_runs.contains_key(session_id) {
            return Ok(None);
        }
        let item = {
            let queue = inner
                .queues
                .get_mut(session_id)
                .expect("session queue exists for known session");
            if queue.is_paused() {
                return Ok(None);
            }
            match queue.take_next() {
                Some(item) => item,
                None => return Ok(None),
            }
        };
        let run = inner.start_run_locked(session_id);
        Ok(Some(DispatchOutcome {
            queued_message: item,
            run,
        }))
    }

    pub fn active_run(&self, session_id: &str) -> Result<Option<RunState>, CoordinatorError> {
        let inner = self.lock();
        inner.ensure_session(session_id)?;
        Ok(inner
            .active_runs
            .get(session_id)
            .and_then(|run_id| inner.runs.get(run_id))
            .cloned())
    }

    pub fn run(&self, run_id: &str) -> Option<RunState> {
        self.lock().runs.get(run_id).cloned()
    }

    /// Drop in-memory run, tool-call, and pending-approval state for runs
    /// whose durable messages were truncated (for example by a regenerate).
    ///
    /// The caller must ensure no run is active for the session; active runs are
    /// always skipped so in-flight work can never be discarded accidentally.
    pub fn discard_runs(
        &self,
        session_id: &str,
        run_ids: &[RunId],
    ) -> Result<(), CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        for run_id in run_ids {
            let is_active = inner
                .active_runs
                .get(session_id)
                .is_some_and(|active| active == run_id);
            if is_active {
                continue;
            }
            inner.runs.remove(run_id);
            inner.tool_calls.retain(|_, call| call.run_id != *run_id);
            inner
                .waiting_approvals
                .retain(|_, waiting_run| waiting_run != run_id);
        }
        Ok(())
    }

    pub fn runs_for_session(&self, session_id: &str) -> Result<Vec<RunState>, CoordinatorError> {
        let inner = self.lock();
        inner.ensure_session(session_id)?;
        let mut runs: Vec<RunState> = inner
            .runs
            .values()
            .filter(|run| run.session_id == session_id)
            .cloned()
            .collect();
        runs.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(runs)
    }

    /// Locally cancel the active run, pause the session queue, mark unsettled
    /// tool dispatches as unknown, and reject all later events for that run.
    pub fn cancel_run(&self, session_id: &str) -> Result<RunState, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let run_id = inner
            .active_runs
            .get(session_id)
            .cloned()
            .ok_or_else(|| CoordinatorError::NoActiveRun(session_id.to_string()))?;
        let now = Utc::now();
        inner
            .gate
            .finish_run_externally(session_id, &run_id, RunStatus::Cancelled)?;

        let updated = {
            let run = inner
                .runs
                .get_mut(&run_id)
                .ok_or_else(|| CoordinatorError::RunNotFound(run_id.clone()))?;
            run.apply_status(
                RunStatus::Cancelled,
                Some("cancelled by user".to_string()),
                now,
            )?;
            run.clone()
        };

        inner.active_runs.remove(session_id);
        inner
            .waiting_approvals
            .retain(|_, waiting_run| waiting_run != &run_id);
        if let Some(queue) = inner.queues.get_mut(session_id) {
            queue.pause();
        }
        for call in inner.tool_calls.values_mut() {
            if call.run_id == run_id && call.phase == ToolPhase::Dispatched {
                call.mark_unknown(now);
            }
        }
        Ok(updated)
    }

    // ---- queue management ---------------------------------------------------

    pub fn enqueue_message(
        &self,
        session_id: &str,
        content: impl Into<String>,
    ) -> Result<QueuedMessage, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let queue = inner
            .queues
            .get_mut(session_id)
            .expect("session queue exists for known session");
        Ok(queue.enqueue(content)?)
    }

    pub fn edit_queued_message(
        &self,
        session_id: &str,
        message_id: &str,
        content: impl Into<String>,
    ) -> Result<QueuedMessage, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let queue = inner
            .queues
            .get_mut(session_id)
            .expect("session queue exists for known session");
        Ok(queue.edit(message_id, content)?)
    }

    pub fn delete_queued_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<QueuedMessage, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let queue = inner
            .queues
            .get_mut(session_id)
            .expect("session queue exists for known session");
        Ok(queue.remove(message_id)?)
    }

    /// Read the live queue lengths in a single lock without copying queued text.
    pub fn nonempty_queue_lengths(&self) -> HashMap<SessionId, usize> {
        let inner = self.lock();
        inner
            .queues
            .iter()
            .filter(|(_, q)| !q.is_empty())
            .map(|(id, q)| (id.clone(), q.len()))
            .collect()
    }

    pub fn queued_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<QueuedMessage>, CoordinatorError> {
        let inner = self.lock();
        inner.ensure_session(session_id)?;
        Ok(inner
            .queues
            .get(session_id)
            .expect("session queue exists for known session")
            .list())
    }

    pub fn queue_state(&self, session_id: &str) -> Result<QueueState, CoordinatorError> {
        let inner = self.lock();
        inner.ensure_session(session_id)?;
        Ok(inner
            .queues
            .get(session_id)
            .expect("session queue exists for known session")
            .state())
    }

    /// Explicitly pause dispatching for this session's queue.
    pub fn pause_queue(&self, session_id: &str) -> Result<QueueState, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let queue = inner
            .queues
            .get_mut(session_id)
            .expect("session queue exists for known session");
        queue.pause();
        Ok(queue.state())
    }

    /// Explicitly resume a paused queue. Dispatching still requires a
    /// subsequent [`SessionCoordinator::dispatch_next`] call.
    pub fn resume_queue(&self, session_id: &str) -> Result<QueueState, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(session_id)?;
        let queue = inner
            .queues
            .get_mut(session_id)
            .expect("session queue exists for known session");
        queue.resume();
        Ok(queue.state())
    }

    // ---- event handling -----------------------------------------------------

    /// Validate and apply an agent event.
    ///
    /// Validation happens before the event sequence cursor is committed, so a
    /// rejected tool event never consumes its sequence number. Terminal runs
    /// pause the queue on failure/cancellation/unverified status, and any
    /// unresolved dispatched tool call from the run is marked `Unknown`.
    pub fn handle_event(&self, event: AppEvent) -> Result<EventApplied, CoordinatorError> {
        let mut inner = self.lock();
        inner.ensure_session(&event.session_id)?;

        let accepted = inner.gate.validate(&event)?;

        // Prepare tool-call changes before committing the sequence cursor.
        let mut tool_update: Option<ToolCallRecord> = None;
        let mut new_tool_request: Option<ToolCallRecord> = None;
        match &event.kind {
            AppEventKind::ToolRequested {
                tool_call_id,
                server_name,
                tool_name,
                redacted_args,
            } => {
                if inner.tool_calls.contains_key(tool_call_id) {
                    return Err(CoordinatorError::DuplicateToolCall(tool_call_id.clone()));
                }
                new_tool_request = Some(ToolCallRecord::from_request(
                    event.session_id.clone(),
                    event.run_id.clone(),
                    tool_call_id.clone(),
                    server_name.clone(),
                    tool_name.clone(),
                    redacted_args.clone(),
                    event.timestamp,
                ));
            }
            AppEventKind::ToolFinished { receipt } => {
                let existing = inner.tool_calls.get(&receipt.tool_call_id).ok_or_else(|| {
                    CoordinatorError::UnknownToolCall(receipt.tool_call_id.clone())
                })?;
                if existing.run_id != event.run_id || existing.session_id != event.session_id {
                    return Err(CoordinatorError::ToolCallRunMismatch {
                        tool_call_id: receipt.tool_call_id.clone(),
                        run_id: event.run_id.clone(),
                    });
                }
                let mut updated = existing.clone();
                updated.apply_receipt(receipt, event.timestamp)?;
                tool_update = Some(updated);
            }
            _ => {}
        }

        inner.gate.record(&event, &accepted);

        match &event.kind {
            AppEventKind::ToolApprovalRequired { tool_call_id, .. } => {
                inner
                    .waiting_approvals
                    .insert(tool_call_id.clone(), event.run_id.clone());
            }
            AppEventKind::ToolRequested { tool_call_id, .. } => {
                inner.waiting_approvals.remove(tool_call_id);
            }
            AppEventKind::ToolFinished { receipt } => {
                inner.waiting_approvals.remove(&receipt.tool_call_id);
            }
            AppEventKind::RunFinished { .. } => {
                inner
                    .waiting_approvals
                    .retain(|_, waiting_run| waiting_run != &event.run_id);
            }
            _ => {}
        }
        let pending_approval_for_run = inner
            .waiting_approvals
            .values()
            .any(|waiting_run| waiting_run == &event.run_id);

        let now = event.timestamp;
        let mut run_finished = false;
        let mut truncation_reason = None;
        let run_status = {
            let run = inner
                .runs
                .get_mut(&event.run_id)
                .ok_or_else(|| CoordinatorError::RunNotFound(event.run_id.clone()))?;
            run.observe_seq(event.seq, now);
            match &event.kind {
                AppEventKind::ToolApprovalRequired { .. } => {
                    if run.status == RunStatus::Running {
                        run.apply_status(RunStatus::WaitingApproval, None, now)?;
                    }
                }
                AppEventKind::ToolRequested { .. } | AppEventKind::ToolFinished { .. } => {
                    if run.status == RunStatus::WaitingApproval && !pending_approval_for_run {
                        run.apply_status(RunStatus::Running, None, now)?;
                    }
                }
                AppEventKind::RunTruncated { reason } => {
                    run.error_message = Some(reason.clone());
                    truncation_reason = Some(reason.clone());
                }
                AppEventKind::RunFinished { status, message } => {
                    let error_message = if *status == RunStatus::Succeeded {
                        None
                    } else {
                        message.clone().or_else(|| run.error_message.clone())
                    };
                    run.apply_status(*status, error_message, now)?;
                    run_finished = true;
                }
                _ => {}
            }
            run.status
        };

        if let Some(record) = new_tool_request {
            inner.tool_calls.insert(record.tool_call_id.clone(), record);
        }
        if let Some(record) = tool_update {
            inner.tool_calls.insert(record.tool_call_id.clone(), record);
        }

        if let AppEventKind::RunFinished { status, .. } = &event.kind {
            let active_matches = inner
                .active_runs
                .get(&event.session_id)
                .is_some_and(|run_id| run_id == &event.run_id);
            if active_matches {
                inner.active_runs.remove(&event.session_id);
            }
            if status.pauses_queue()
                && let Some(queue) = inner.queues.get_mut(&event.session_id)
            {
                queue.pause();
            }
            for call in inner.tool_calls.values_mut() {
                if call.run_id == event.run_id && call.phase == ToolPhase::Dispatched {
                    call.mark_unknown(now);
                }
            }
        }

        let queue = inner
            .queues
            .get(&event.session_id)
            .expect("session queue exists for known session");
        let dispatch_ready = !inner.active_runs.contains_key(&event.session_id)
            && queue.state() == QueueState::Active
            && !queue.is_empty();

        Ok(EventApplied {
            session_id: event.session_id,
            run_id: event.run_id,
            seq: event.seq,
            run_status,
            run_finished,
            queue_state: queue.state(),
            dispatch_ready,
            truncation_reason,
        })
    }

    // ---- tool call state ----------------------------------------------------

    pub fn record_tool_policy(
        &self,
        tool_call_id: &str,
        decision: ToolPolicyDecision,
    ) -> Result<ToolCallRecord, CoordinatorError> {
        let mut inner = self.lock();
        let now = Utc::now();
        let record = inner
            .tool_calls
            .get_mut(tool_call_id)
            .ok_or_else(|| CoordinatorError::UnknownToolCall(tool_call_id.to_string()))?;
        record.apply_policy(decision, now)?;
        Ok(record.clone())
    }

    pub fn mark_tool_dispatched(
        &self,
        tool_call_id: &str,
    ) -> Result<ToolCallRecord, CoordinatorError> {
        let mut inner = self.lock();
        let now = Utc::now();
        let record = inner
            .tool_calls
            .get_mut(tool_call_id)
            .ok_or_else(|| CoordinatorError::UnknownToolCall(tool_call_id.to_string()))?;
        record.mark_dispatched(now)?;
        Ok(record.clone())
    }

    pub fn tool_call(&self, tool_call_id: &str) -> Option<ToolCallRecord> {
        self.lock().tool_calls.get(tool_call_id).cloned()
    }

    pub fn tool_calls_for_run(&self, run_id: &str) -> Vec<ToolCallRecord> {
        let inner = self.lock();
        let mut calls: Vec<ToolCallRecord> = inner
            .tool_calls
            .values()
            .filter(|call| call.run_id == run_id)
            .cloned()
            .collect();
        calls.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.tool_call_id.cmp(&b.tool_call_id))
        });
        calls
    }
}

impl CoordinatorInner {
    fn ensure_session(&self, session_id: &str) -> Result<(), CoordinatorError> {
        if self.sessions.contains_key(session_id) {
            Ok(())
        } else {
            Err(CoordinatorError::SessionNotFound(session_id.to_string()))
        }
    }

    fn start_run_locked(&mut self, session_id: &str) -> RunState {
        let run = RunState::new(session_id, Utc::now());
        self.gate.register_run(session_id, &run.id);
        self.active_runs
            .insert(session_id.to_string(), run.id.clone());
        self.runs.insert(run.id.clone(), run.clone());
        run
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::ToolReceipt;
    use std::sync::{Arc, Barrier};
    use std::thread;

    fn event(session: &str, run: &str, seq: u64, kind: AppEventKind) -> AppEvent {
        AppEvent {
            session_id: session.to_string(),
            run_id: run.to_string(),
            seq,
            timestamp: Utc::now(),
            kind,
        }
    }

    fn finished(session: &str, run: &str, seq: u64, status: RunStatus) -> AppEvent {
        event(
            session,
            run,
            seq,
            AppEventKind::RunFinished {
                status,
                message: if status == RunStatus::Succeeded {
                    None
                } else {
                    Some("stop reason".into())
                },
            },
        )
    }

    fn started_run_id(outcome: SubmitOutcome) -> RunState {
        match outcome {
            SubmitOutcome::RunStarted(run) => run,
            SubmitOutcome::Queued(item) => panic!("expected run start, got queued {item:?}"),
        }
    }

    #[test]
    fn set_session_workspace_updates_only_metadata_and_defaults_to_none() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("workspace");
        assert_eq!(session.workspace_root, None);
        let custom = PathBuf::from(r"C:\Users\Example\Projects\demo");
        let updated = coordinator
            .set_session_workspace(&session.id, Some(custom.clone()))
            .unwrap();
        assert_eq!(updated.workspace_root, Some(custom.clone()));
        assert_eq!(
            coordinator.session(&session.id).unwrap().workspace_root,
            Some(custom)
        );
        let restored = coordinator
            .set_session_workspace(&session.id, None)
            .unwrap();
        assert_eq!(restored.workspace_root, None);
        assert!(matches!(
            coordinator.set_session_workspace("missing", None),
            Err(CoordinatorError::SessionNotFound(_))
        ));
    }

    #[test]
    fn one_run_per_session_and_concurrency_across_sessions() {
        let coordinator = SessionCoordinator::new();
        let a = coordinator.create_session("A");
        let b = coordinator.create_session("B");
        assert_eq!(
            coordinator.active_session_id().as_deref(),
            Some(a.id.as_str())
        );

        let run_a = started_run_id(coordinator.submit_message(&a.id, "first").unwrap());
        assert_eq!(run_a.status, RunStatus::Running);
        assert!(coordinator.active_run(&a.id).unwrap().is_some());
        assert!(matches!(
            coordinator.start_run(&a.id),
            Err(CoordinatorError::RunAlreadyActive { .. })
        ));

        // Different session can run concurrently.
        let run_b = started_run_id(coordinator.submit_message(&b.id, "second").unwrap());
        assert_ne!(run_a.id, run_b.id);
        assert_eq!(coordinator.active_run(&a.id).unwrap().unwrap().id, run_a.id);
        assert_eq!(coordinator.active_run(&b.id).unwrap().unwrap().id, run_b.id);

        coordinator.switch_session(&b.id).unwrap();
        assert_eq!(
            coordinator.active_session_id().as_deref(),
            Some(b.id.as_str())
        );
        assert!(matches!(
            coordinator.switch_session("missing"),
            Err(CoordinatorError::SessionNotFound(_))
        ));
    }

    #[test]
    fn submit_message_immediate_is_atomic_under_contention_and_rejects_paused_queue() {
        let coordinator = Arc::new(SessionCoordinator::new());
        let session = coordinator.create_session("immediate");
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for index in 0..8 {
            let coordinator = Arc::clone(&coordinator);
            let barrier = Arc::clone(&barrier);
            let session_id = session.id.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                let result =
                    coordinator.submit_message_immediate(&session_id, format!("image-{index}"));
                result.is_ok()
            }));
        }
        let started = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|started| *started)
            .count();
        assert_eq!(started, 1, "exactly one immediate submit may start a run");
        assert!(coordinator.active_run(&session.id).unwrap().is_some());
        assert!(
            coordinator.queued_messages(&session.id).unwrap().is_empty(),
            "rejected image submits must never enter the queue"
        );

        let paused = coordinator.create_session("paused-immediate");
        coordinator.pause_queue(&paused.id).unwrap();
        assert!(matches!(
            coordinator.submit_message_immediate(&paused.id, "image"),
            Err(CoordinatorError::SessionBusy(_))
        ));
        assert!(coordinator.queued_messages(&paused.id).unwrap().is_empty());
        coordinator.resume_queue(&paused.id).unwrap();
        assert!(
            coordinator
                .submit_message_immediate(&paused.id, "image-after-resume")
                .is_ok()
        );
    }

    #[test]
    fn busy_session_queues_messages_with_edit_delete_query() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("queue");
        let run = started_run_id(coordinator.submit_message(&session.id, "active").unwrap());

        let q1 = match coordinator.submit_message(&session.id, "one").unwrap() {
            SubmitOutcome::Queued(item) => item,
            other => panic!("expected queued, got {other:?}"),
        };
        let q2 = match coordinator.submit_message(&session.id, "two").unwrap() {
            SubmitOutcome::Queued(item) => item,
            other => panic!("expected queued, got {other:?}"),
        };
        assert_eq!(
            coordinator.active_run(&session.id).unwrap().unwrap().id,
            run.id
        );
        assert_eq!(coordinator.queued_messages(&session.id).unwrap().len(), 2);

        let edited = coordinator
            .edit_queued_message(&session.id, &q1.id, "one edited")
            .unwrap();
        assert_eq!(edited.content, "one edited");
        assert_eq!(edited.position, 0);

        let removed = coordinator
            .delete_queued_message(&session.id, &q2.id)
            .unwrap();
        assert_eq!(removed.content, "two");
        let remaining = coordinator.queued_messages(&session.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].content, "one edited");

        assert!(matches!(
            coordinator.delete_queued_message(&session.id, &q2.id),
            Err(CoordinatorError::Queue(QueueError::NotFound(_)))
        ));
        assert!(matches!(
            coordinator.submit_message(&session.id, "   "),
            Err(CoordinatorError::EmptyMessage)
        ));
    }

    #[test]
    fn failed_run_pauses_queue_until_explicit_resume() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("paused");
        let run = started_run_id(coordinator.submit_message(&session.id, "active").unwrap());
        let queued = match coordinator.submit_message(&session.id, "next").unwrap() {
            SubmitOutcome::Queued(item) => item,
            other => panic!("expected queued, got {other:?}"),
        };

        let applied = coordinator
            .handle_event(finished(&session.id, &run.id, 1, RunStatus::Failed))
            .unwrap();
        assert!(applied.run_finished);
        assert_eq!(applied.run_status, RunStatus::Failed);
        assert_eq!(applied.queue_state, QueueState::Paused);
        assert!(!applied.dispatch_ready);
        assert!(coordinator.active_run(&session.id).unwrap().is_none());
        assert_eq!(
            coordinator.queue_state(&session.id).unwrap(),
            QueueState::Paused
        );

        // Nothing dispatches while paused, and new messages stay queued.
        assert!(coordinator.dispatch_next(&session.id).unwrap().is_none());
        let extra = match coordinator.submit_message(&session.id, "later").unwrap() {
            SubmitOutcome::Queued(item) => item,
            other => panic!("expected queued while paused, got {other:?}"),
        };
        assert_eq!(coordinator.queued_messages(&session.id).unwrap().len(), 2);

        // The failed run cannot be revived by late events.
        let late = coordinator.handle_event(event(
            &session.id,
            &run.id,
            2,
            AppEventKind::TextDelta {
                delta: "late".into(),
            },
        ));
        assert!(matches!(
            late,
            Err(CoordinatorError::Event(
                EventRejection::RunAlreadyFinished {
                    status: RunStatus::Failed,
                    ..
                }
            ))
        ));

        // Explicit resume allows the oldest queued item to dispatch, then the next.
        coordinator.resume_queue(&session.id).unwrap();
        let first = coordinator.dispatch_next(&session.id).unwrap().unwrap();
        assert_eq!(first.queued_message.id, queued.id);
        assert_eq!(first.queued_message.content, "next");
        assert_eq!(first.run.status, RunStatus::Running);
        assert!(coordinator.dispatch_next(&session.id).unwrap().is_none());

        coordinator
            .handle_event(finished(
                &session.id,
                &first.run.id,
                1,
                RunStatus::Succeeded,
            ))
            .unwrap();
        let second = coordinator.dispatch_next(&session.id).unwrap().unwrap();
        assert_eq!(second.queued_message.id, extra.id);
    }

    #[test]
    fn successful_run_keeps_queue_active_and_reports_dispatch_ready() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("ok");
        let run = started_run_id(coordinator.submit_message(&session.id, "active").unwrap());
        let queued = match coordinator.submit_message(&session.id, "next").unwrap() {
            SubmitOutcome::Queued(item) => item,
            other => panic!("expected queued, got {other:?}"),
        };

        let applied = coordinator
            .handle_event(finished(&session.id, &run.id, 1, RunStatus::Succeeded))
            .unwrap();
        assert!(applied.run_finished);
        assert_eq!(applied.queue_state, QueueState::Active);
        assert!(applied.dispatch_ready);
        let dispatched = coordinator.dispatch_next(&session.id).unwrap().unwrap();
        assert_eq!(dispatched.queued_message.id, queued.id);
    }

    #[test]
    fn cancel_pauses_queue_and_rejects_late_events() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("cancel");
        let run = started_run_id(coordinator.submit_message(&session.id, "active").unwrap());
        coordinator.submit_message(&session.id, "queued").unwrap();

        let cancelled = coordinator.cancel_run(&session.id).unwrap();
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        assert_eq!(
            coordinator.queue_state(&session.id).unwrap(),
            QueueState::Paused
        );
        assert!(coordinator.dispatch_next(&session.id).unwrap().is_none());
        assert!(matches!(
            coordinator.cancel_run(&session.id),
            Err(CoordinatorError::NoActiveRun(_))
        ));

        let late =
            coordinator.handle_event(finished(&session.id, &run.id, 1, RunStatus::Succeeded));
        assert!(matches!(
            late,
            Err(CoordinatorError::Event(
                EventRejection::RunAlreadyFinished {
                    status: RunStatus::Cancelled,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn duplicate_and_out_of_order_events_are_rejected_without_revival() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("events");
        let run = started_run_id(coordinator.submit_message(&session.id, "active").unwrap());

        coordinator
            .handle_event(event(
                &session.id,
                &run.id,
                2,
                AppEventKind::TextDelta { delta: "a".into() },
            ))
            .unwrap();
        for seq in [2, 1] {
            let result = coordinator.handle_event(event(
                &session.id,
                &run.id,
                seq,
                AppEventKind::TextDelta {
                    delta: "dup".into(),
                },
            ));
            assert!(matches!(
                result,
                Err(CoordinatorError::Event(
                    EventRejection::NonMonotonicSeq { .. }
                ))
            ));
        }
        let unknown_session = coordinator.handle_event(event(
            "missing",
            &run.id,
            3,
            AppEventKind::TextDelta { delta: "x".into() },
        ));
        assert!(matches!(
            unknown_session,
            Err(CoordinatorError::SessionNotFound(_))
        ));
        assert_eq!(coordinator.run(&run.id).unwrap().last_seq, 2);
    }

    #[test]
    fn tool_call_lifecycle_and_unresolved_dispatch_becomes_unknown() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("tools");
        let run = started_run_id(coordinator.submit_message(&session.id, "use tool").unwrap());

        coordinator
            .handle_event(event(
                &session.id,
                &run.id,
                1,
                AppEventKind::ToolRequested {
                    tool_call_id: "t1".into(),
                    server_name: "search".into(),
                    tool_name: "web_search".into(),
                    redacted_args: "{\"q\":\"rust\"}".into(),
                },
            ))
            .unwrap();
        assert_eq!(
            coordinator.tool_call("t1").unwrap().phase,
            ToolPhase::NotDispatched
        );
        // Duplicate request id is rejected before consuming seq 2.
        let duplicate = coordinator.handle_event(event(
            &session.id,
            &run.id,
            2,
            AppEventKind::ToolRequested {
                tool_call_id: "t1".into(),
                server_name: "search".into(),
                tool_name: "web_search".into(),
                redacted_args: "{}".into(),
            },
        ));
        assert!(matches!(
            duplicate,
            Err(CoordinatorError::DuplicateToolCall(_))
        ));
        assert_eq!(coordinator.run(&run.id).unwrap().last_seq, 1);

        // Cannot dispatch without an allow decision.
        assert!(matches!(
            coordinator.mark_tool_dispatched("t1"),
            Err(CoordinatorError::ToolTransition(_))
        ));
        coordinator
            .record_tool_policy("t1", ToolPolicyDecision::Allow)
            .unwrap();
        coordinator.mark_tool_dispatched("t1").unwrap();
        assert_eq!(
            coordinator.tool_call("t1").unwrap().phase,
            ToolPhase::Dispatched
        );

        // Second tool request stays undispatched; run failure marks only the
        // dispatched call as Unknown.
        coordinator
            .handle_event(event(
                &session.id,
                &run.id,
                2,
                AppEventKind::ToolRequested {
                    tool_call_id: "t2".into(),
                    server_name: "search".into(),
                    tool_name: "web_fetch".into(),
                    redacted_args: "{}".into(),
                },
            ))
            .unwrap();

        coordinator
            .handle_event(finished(&session.id, &run.id, 3, RunStatus::Failed))
            .unwrap();
        let t1 = coordinator.tool_call("t1").unwrap();
        assert_eq!(t1.phase, ToolPhase::Unknown);
        assert_eq!(
            coordinator.tool_call("t2").unwrap().phase,
            ToolPhase::NotDispatched
        );

        // Unsettled tool calls reject late receipts.
        let late = coordinator.handle_event(event(
            &session.id,
            &run.id,
            4,
            AppEventKind::ToolFinished {
                receipt: ToolReceipt {
                    tool_call_id: "t1".into(),
                    server_name: "search".into(),
                    tool_name: "web_search".into(),
                    phase: ToolPhase::Completed,
                    verifiable: true,
                    summary: Some("ok".into()),
                    error: None,
                },
            },
        ));
        assert!(matches!(late, Err(CoordinatorError::Event(_))));
    }

    #[test]
    fn tool_receipt_completes_dispatched_call() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("tools-ok");
        let run = started_run_id(coordinator.submit_message(&session.id, "use tool").unwrap());
        coordinator
            .handle_event(event(
                &session.id,
                &run.id,
                1,
                AppEventKind::ToolRequested {
                    tool_call_id: "t1".into(),
                    server_name: "search".into(),
                    tool_name: "web_search".into(),
                    redacted_args: "{}".into(),
                },
            ))
            .unwrap();
        coordinator
            .record_tool_policy("t1", ToolPolicyDecision::Allow)
            .unwrap();
        coordinator.mark_tool_dispatched("t1").unwrap();
        coordinator
            .handle_event(event(
                &session.id,
                &run.id,
                2,
                AppEventKind::ToolFinished {
                    receipt: ToolReceipt {
                        tool_call_id: "t1".into(),
                        server_name: "search".into(),
                        tool_name: "web_search".into(),
                        phase: ToolPhase::Completed,
                        verifiable: true,
                        summary: Some("2 results".into()),
                        error: None,
                    },
                },
            ))
            .unwrap();
        let call = coordinator.tool_call("t1").unwrap();
        assert_eq!(call.phase, ToolPhase::Completed);
        assert!(call.verifiable);
        assert_eq!(call.summary.as_deref(), Some("2 results"));
        assert_eq!(coordinator.tool_calls_for_run(&run.id).len(), 1);

        // Unknown call id receipt is rejected before consuming seq 3.
        let unknown = coordinator.handle_event(event(
            &session.id,
            &run.id,
            3,
            AppEventKind::ToolFinished {
                receipt: ToolReceipt {
                    tool_call_id: "missing".into(),
                    server_name: "search".into(),
                    tool_name: "web_search".into(),
                    phase: ToolPhase::Completed,
                    verifiable: false,
                    summary: None,
                    error: None,
                },
            },
        ));
        assert!(matches!(unknown, Err(CoordinatorError::UnknownToolCall(_))));
        assert_eq!(coordinator.run(&run.id).unwrap().last_seq, 2);
    }

    #[test]
    fn only_one_concurrent_dispatcher_claims_a_queue_item() {
        let coordinator = Arc::new(SessionCoordinator::new());
        let session = coordinator.create_session("race");
        let first = started_run_id(coordinator.submit_message(&session.id, "active").unwrap());
        for index in 0..8 {
            coordinator
                .submit_message(&session.id, format!("queued {index}"))
                .unwrap();
        }
        coordinator
            .handle_event(finished(&session.id, &first.id, 1, RunStatus::Succeeded))
            .unwrap();

        let workers = 8;
        let barrier = Arc::new(Barrier::new(workers));
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let coordinator = Arc::clone(&coordinator);
                let session_id = session.id.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    coordinator.dispatch_next(&session_id).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_some()).count(), 1);
        assert_eq!(coordinator.queued_messages(&session.id).unwrap().len(), 7);
        assert!(coordinator.active_run(&session.id).unwrap().is_some());
    }

    #[test]
    fn discard_runs_removes_finished_run_state_and_skips_active_runs() {
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("discard");
        let first = started_run_id(coordinator.submit_message(&session.id, "first").unwrap());
        coordinator
            .handle_event(finished(&session.id, &first.id, 1, RunStatus::Succeeded))
            .unwrap();
        let second = started_run_id(coordinator.submit_message(&session.id, "second").unwrap());

        coordinator
            .discard_runs(&session.id, &[first.id.clone(), second.id.clone()])
            .unwrap();
        assert!(coordinator.run(&first.id).is_none());
        // The active run is never discarded.
        assert!(coordinator.run(&second.id).is_some());
        assert_eq!(
            coordinator.active_run(&session.id).unwrap().unwrap().id,
            second.id
        );
        assert!(matches!(
            coordinator.discard_runs("missing", std::slice::from_ref(&first.id)),
            Err(CoordinatorError::SessionNotFound(_))
        ));
    }

    #[test]
    fn translation_context_is_memory_only_until_explicitly_committed() {
        let mut translation = TranslationContext::new("原文 /new /resume FOF");
        assert_eq!(translation.scope(), ContextScope::EphemeralMemory);
        assert!(translation.is_ephemeral());
        assert!(!translation.is_persisted());
        assert!(translation.add_to_current_conversation("s1").is_none());

        translation.set_translated_text("translated /resume");
        assert_eq!(translation.translated_text(), Some("translated /resume"));
        let message = translation.add_to_current_conversation("s1").unwrap();
        assert_eq!(message.session_id, "s1");
        assert_eq!(message.role, MessageRole::User);
        assert!(message.content.contains("原文 /new /resume FOF"));
        assert!(message.content.contains("translated /resume"));
        assert_eq!(message.format_version, CURRENT_MESSAGE_FORMAT_VERSION);
        assert_eq!(
            message.provider_metadata.as_ref().unwrap()["kind"],
            json!("translation_commit")
        );

        translation.clear();
        assert!(translation.is_empty());
        assert!(translation.to_main_session_message("s1").is_none());
    }
}
