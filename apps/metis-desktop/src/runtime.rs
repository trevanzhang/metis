//! Explicit bridge between the GPUI UI thread and the background Tokio
//! runtime.
//!
//! The runtime owns the [`Backend`] (SQLite store, config, credential store,
//! on-demand `AgentAdapter`s, MCP service, translation). Events produced by
//! backend tasks are forwarded as [`PlatformEvent::Backend`] through a single
//! unbounded channel consumed by the foreground GPUI task.
//!
//! UI-originated work is split across three background lanes:
//!
//! * a coalescing write buffer for composer drafts and scroll anchors
//!   (latest value per key wins, with a short trailing debounce);
//! * a single ordered worker that runs every command and boundary flush on
//!   `spawn_blocking` so SQLite/config I/O never touches the GPUI main thread;
//! * a single search worker for `/resume` queries that only keeps
//!   the newest query and tags results with a request id.
//!
//! Results that must update UI state come back as [`UiEvent`] through
//! `PlatformEvent::Ui`; backend-originated events keep their original path.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use metis_core::contracts::{ImageAttachment, ImageReference};
use metis_core::{AccessMode, AppPaths};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot, watch};

use crate::backend::{
    Backend, BackendEvent, FetchModelsInput, McpSettingsInput, ModelProviderInput,
    ModelSettingsInput, Notice, NoticeLevel, SessionSummary, StateSnapshot, SubmitError,
    SubmitOutcomeView, TestProviderModelInput, WorkspaceChangeView,
};
use crate::credentials::{CredentialStore, default_credential_store};
use crate::platform::PlatformEvent;
use crate::settings::DesktopSettings;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(300);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(800);
const FLUSH_TIMEOUT: Duration = Duration::from_millis(800);
const DRAFT_DEBOUNCE: Duration = Duration::from_millis(40);

/// UI-originated commands forwarded asynchronously to the background backend.
#[derive(Debug)]
pub enum UiCommand {
    /// Regenerate the assistant answer `message_id` in place inside
    /// `session_id`: truncate it and any later turns, then start a fresh run.
    Regenerate {
        session_id: String,
        message_id: String,
    },
    /// Edit a user prompt in place, truncate later turns and resend it.
    EditUserMessage {
        request_id: u64,
        session_id: String,
        message_id: String,
        content: String,
        references: HashMap<String, ImageReference>,
    },
    Submit {
        request_id: u64,
        session_hint: Option<String>,
        submit_seq: u64,
        content: String,
        attachments: Vec<ImageAttachment>,
    },
    NewSession,
    SwitchSession {
        session_id: String,
    },
    Steer {
        request_id: u64,
        session_id: String,
        content: String,
    },
    CancelActive {
        session_id: String,
    },
    ResolveApproval {
        session_id: String,
        tool_call_id: String,
        approved: bool,
    },
    SetAccessMode {
        mode: AccessMode,
    },
    SetWorkspace {
        session_id: Option<String>,
        folder: Option<PathBuf>,
        relocate: bool,
    },
    PickWorkspaceFolder {
        request_id: u64,
        session_id: Option<String>,
        owner_hwnd: isize,
        relocate: bool,
    },
    EditQueued {
        session_id: String,
        item_id: String,
        content: String,
    },
    DeleteQueued {
        session_id: String,
        item_id: String,
    },
    ResumeQueue {
        session_id: String,
    },
    RetryLast {
        session_id: String,
    },
    ClearHistory,
    SaveModelSettings {
        input: ModelSettingsInput,
    },
    SaveModelProvider {
        input: ModelProviderInput,
    },
    DeleteModelProvider {
        provider_id: String,
    },
    ClearProviderKey {
        provider_id: String,
    },
    SelectActiveModel {
        provider_id: String,
        model_name: String,
    },
    ClearModelKey,
    TestModelSettings {
        input: ModelSettingsInput,
    },
    TestProviderModel {
        input: TestProviderModelInput,
    },
    FetchProviderModels {
        input: FetchModelsInput,
    },
    SaveMcpSettings {
        input: McpSettingsInput,
    },
    SaveMcpServer {
        original: Option<String>,
        input: McpSettingsInput,
    },
    DeleteMcpServer {
        name: String,
    },
    SetMcpEnabled {
        name: String,
        enabled: bool,
        confirmed: bool,
    },
    ClearMcpToken,
    TestMcpSettings {
        input: McpSettingsInput,
    },
    TestMcpServer {
        request_id: u64,
        original: Option<String>,
        input: McpSettingsInput,
        confirm_execution: bool,
    },
    SaveHotkeyConfig {
        primary: String,
        alternatives: Vec<String>,
    },
    StartTranslation {
        request_id: u64,
        source: String,
    },
    CancelTranslation,
    CommitTranslation {
        request_id: u64,
        source: String,
        translated: String,
    },
    MemoryAdd {
        fact: String,
    },
    MemoryForget {
        target: String,
    },
    MemoryUndo,
    MemoryOpenPath {
        path: String,
    },
    RefreshMemorySkills,
    SetSkillEnabled {
        name: String,
        enabled: bool,
    },
    SaveSettings {
        settings: DesktopSettings,
    },
    Flush {
        ack: Option<oneshot::Sender<()>>,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

impl UiCommand {
    pub fn regenerate(session_id: impl Into<String>, message_id: impl Into<String>) -> Self {
        Self::Regenerate {
            session_id: session_id.into(),
            message_id: message_id.into(),
        }
    }
}

/// Category of an ordered UI operation whose only meaningful result is
/// `Ok(())` or a user-facing error string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    NewSession,
    SwitchSession,
    CancelActive,
    ResolveApproval,
    EditQueued,
    DeleteQueued,
    ResumeQueue,
    RetryLast,
    ClearHistory,
    AccessMode(AccessMode),
    SelectModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsApply {
    SaveModel,
    DeleteModelProvider,
    ClearModelKey,
    SaveMcp,
    ClearMcpToken,
    SaveHotkey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryActionKind {
    AddFact,
    ForgetFact,
    UndoLast,
    OpenPath,
    Refresh,
}

/// Results of ordered background commands delivered on the platform event
/// channel so the GPUI thread can update view state without blocking.
#[derive(Debug, Clone)]
pub enum UiEvent {
    EditUserMessage {
        request_id: u64,
        session_id: String,
        message_id: String,
        result: Result<String, String>,
    },
    Submit {
        request_id: u64,
        session_hint: Option<String>,
        /// Backend session that owns the submission. For a failed first-turn
        /// submit this can still be `Some` when the backend created a session
        /// before failing, so the UI can keep restored text on that session.
        resolved_session_id: Option<String>,
        content: String,
        attachments: Vec<ImageAttachment>,
        result: Result<SubmitOutcomeView, SubmitError>,
    },
    Steer {
        request_id: u64,
        session_id: String,
        content: String,
        result: Result<(), String>,
    },
    Operation {
        kind: OperationKind,
        result: Result<(), String>,
    },
    Settings {
        action: SettingsApply,
        result: Result<(), String>,
    },
    ModelProviderSaved {
        result: Result<String, String>,
    },
    Memory {
        action: MemoryActionKind,
        result: Result<String, String>,
    },
    SkillToggle {
        name: String,
        enabled: bool,
        result: Result<String, String>,
    },
    TranslationStart {
        request_id: u64,
        source: String,
        result: Result<(), String>,
    },
    TranslationCommit {
        request_id: u64,
        result: Result<(), String>,
    },
    SessionSearch {
        request_id: u64,
        query: String,
        result: Result<Vec<SessionSummary>, String>,
    },
    WorkspaceChanged {
        result: Result<WorkspaceChangeView, String>,
    },
    WorkspacePick {
        request_id: u64,
        result: Result<Option<WorkspaceChangeView>, String>,
    },
}

#[derive(Debug, Clone)]
pub struct DraftWrite {
    pub content: String,
    pub attachments: Vec<ImageAttachment>,
    pub next_number: u32,
}

#[derive(Debug, Clone)]
struct PendingDraft {
    content: String,
    attachments: Vec<ImageAttachment>,
    next_number: u32,
    seq: u64,
}

struct PendingScroll {
    anchor: Option<String>,
    seq: u64,
}

#[derive(Default)]
struct PendingWrites {
    drafts: HashMap<String, PendingDraft>,
    scrolls: HashMap<String, PendingScroll>,
}

struct SharedWrites {
    pending: Mutex<PendingWrites>,
    notify: Notify,
    seq: AtomicU64,
}

impl SharedWrites {
    fn new() -> Self {
        Self {
            pending: Mutex::new(PendingWrites::default()),
            notify: Notify::new(),
            seq: AtomicU64::new(0),
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn queue_draft(
        &self,
        session_id: String,
        content: String,
        attachments: Vec<ImageAttachment>,
        next_number: u32,
    ) -> u64 {
        let seq = self.next_seq();
        {
            let mut pending = lock_writes(&self.pending);
            pending.drafts.insert(
                session_id,
                PendingDraft {
                    content,
                    attachments,
                    next_number,
                    seq,
                },
            );
        }
        self.notify.notify_one();
        seq
    }

    fn queue_scroll(&self, session_id: String, anchor: Option<String>) -> u64 {
        let seq = self.next_seq();
        {
            let mut pending = lock_writes(&self.pending);
            pending
                .scrolls
                .insert(session_id, PendingScroll { anchor, seq });
        }
        self.notify.notify_one();
        seq
    }

    fn is_empty(&self) -> bool {
        let pending = lock_writes(&self.pending);
        pending.drafts.is_empty() && pending.scrolls.is_empty()
    }
}

struct PendingBatch {
    drafts: Vec<(String, DraftWrite)>,
    scrolls: Vec<(String, Option<String>)>,
}

impl PendingBatch {
    fn is_empty(&self) -> bool {
        self.drafts.is_empty() && self.scrolls.is_empty()
    }
}

fn lock_writes(mutex: &Mutex<PendingWrites>) -> MutexGuard<'_, PendingWrites> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Take only writes queued at or before `watermark`, leaving later updates
/// untouched for their own boundary or debounce flush.
fn take_pending_batch_through(shared: &SharedWrites, watermark: u64) -> PendingBatch {
    let mut pending = lock_writes(&shared.pending);
    let mut drafts = Vec::new();
    let mut scrolls = Vec::new();
    let drained_drafts: Vec<(String, PendingDraft)> = pending.drafts.drain().collect();
    for (session_id, draft) in drained_drafts {
        if draft.seq <= watermark {
            drafts.push((
                session_id,
                DraftWrite {
                    content: draft.content,
                    attachments: draft.attachments,
                    next_number: draft.next_number,
                },
            ));
        } else {
            pending.drafts.insert(session_id, draft);
        }
    }
    let drained_scrolls: Vec<(String, PendingScroll)> = pending.scrolls.drain().collect();
    for (session_id, scroll) in drained_scrolls {
        if scroll.seq <= watermark {
            scrolls.push((session_id, scroll.anchor));
        } else {
            pending.scrolls.insert(session_id, scroll);
        }
    }
    PendingBatch { drafts, scrolls }
}

/// Split pending writes for a submit boundary: drafts/scrolls queued up to
/// `watermark` are detached, with the submit target's pre-send draft held
/// separately so failure can restore it; anything newer stays pending.
fn take_pending_for_submit(
    shared: &SharedWrites,
    session_hint: Option<&str>,
    watermark: u64,
) -> (PendingBatch, Option<PendingDraft>) {
    let mut pending = lock_writes(&shared.pending);
    let mut held_target = None;
    let mut drafts = Vec::new();
    let drained_drafts: Vec<(String, PendingDraft)> = pending.drafts.drain().collect();
    for (session_id, draft) in drained_drafts {
        if draft.seq > watermark {
            pending.drafts.insert(session_id, draft);
        } else if session_hint == Some(session_id.as_str()) {
            if held_target
                .as_ref()
                .is_none_or(|held: &PendingDraft| draft.seq > held.seq)
            {
                held_target = Some(draft);
            }
        } else {
            drafts.push((
                session_id,
                DraftWrite {
                    content: draft.content,
                    attachments: draft.attachments,
                    next_number: draft.next_number,
                },
            ));
        }
    }
    let mut scrolls = Vec::new();
    let drained_scrolls: Vec<(String, PendingScroll)> = pending.scrolls.drain().collect();
    for (session_id, scroll) in drained_scrolls {
        if scroll.seq <= watermark {
            scrolls.push((session_id, scroll.anchor));
        } else {
            pending.scrolls.insert(session_id, scroll);
        }
    }
    (PendingBatch { drafts, scrolls }, held_target)
}

async fn flush_batch(backend: &Backend, batch: PendingBatch) {
    if batch.is_empty() {
        return;
    }
    let backend = backend.clone();
    let result = tokio::task::spawn_blocking(move || {
        for (session_id, draft) in batch.drafts {
            if let Err(error) = backend.save_draft_with_attachments(
                &session_id,
                &draft.content,
                &draft.attachments,
                draft.next_number,
            ) {
                tracing::warn!(%error, %session_id, "failed to persist composer draft");
            }
        }
        for (session_id, anchor) in batch.scrolls {
            if let Err(error) = backend.save_scroll_anchor(&session_id, anchor) {
                tracing::warn!(%error, %session_id, "failed to persist scroll anchor");
            }
        }
    })
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, "background flush task failed");
    }
}

async fn flush_pending_through(shared: &SharedWrites, backend: &Backend, watermark: u64) {
    let batch = take_pending_batch_through(shared, watermark);
    flush_batch(backend, batch).await;
}

fn reinsert_pending_draft(shared: &SharedWrites, session_id: Option<String>, draft: PendingDraft) {
    if let Some(session_id) = session_id {
        let mut pending = lock_writes(&shared.pending);
        match pending.drafts.get(&session_id) {
            Some(existing) if existing.seq >= draft.seq => {}
            _ => {
                pending.drafts.insert(session_id, draft);
            }
        }
    }
    shared.notify.notify_one();
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchRequest {
    request_id: u64,
    query: String,
}

struct QueuedCommand {
    watermark: u64,
    command: UiCommand,
}

/// Handle held by the UI layer to talk to the background runtime.
pub struct RuntimeBridge {
    backend: Option<Backend>,
    runtime: Option<tokio::runtime::Runtime>,
    snapshot: StateSnapshot,
    startup_error: Option<String>,
    event_tx: Option<UnboundedSender<PlatformEvent>>,
    command_tx: Option<UnboundedSender<QueuedCommand>>,
    shared: Option<Arc<SharedWrites>>,
    search_tx: Option<watch::Sender<Option<SearchRequest>>>,
}

impl RuntimeBridge {
    /// Start from environment-resolved paths with the OS credential store.
    pub fn start(event_tx: UnboundedSender<PlatformEvent>) -> Self {
        Self::start_at(
            event_tx,
            crate::settings::resolve_app_paths_from_env(),
            default_credential_store(),
        )
    }

    /// Start against explicit paths and credential store (used by tests).
    pub fn start_at(
        event_tx: UnboundedSender<PlatformEvent>,
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("metis-runtime")
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                return Self::failed(Some(event_tx), format!("启动后台运行时失败：{error}"));
            }
        };

        let (backend_event_tx, mut backend_event_rx) = unbounded_channel::<BackendEvent>();
        let worker_paths = paths.clone();
        let opened =
            runtime.block_on(async { Backend::open(paths, credentials, backend_event_tx) });
        match opened {
            Ok(backend) => {
                let snapshot = backend.snapshot();
                let forward_tx = event_tx.clone();
                runtime.spawn(async move {
                    while let Some(event) = backend_event_rx.recv().await {
                        if forward_tx.send(PlatformEvent::Backend(event)).is_err() {
                            break;
                        }
                    }
                });

                let shared = Arc::new(SharedWrites::new());
                let (command_tx, command_rx) = unbounded_channel::<QueuedCommand>();
                runtime.spawn(run_worker(
                    command_rx,
                    Arc::clone(&shared),
                    backend.clone(),
                    worker_paths,
                    Some(event_tx.clone()),
                ));

                let (search_tx, search_rx) = watch::channel::<Option<SearchRequest>>(None);
                runtime.spawn(run_search_worker(
                    search_rx,
                    backend.clone(),
                    Some(event_tx.clone()),
                ));

                Self {
                    backend: Some(backend),
                    runtime: Some(runtime),
                    snapshot,
                    startup_error: None,
                    event_tx: Some(event_tx),
                    command_tx: Some(command_tx),
                    shared: Some(shared),
                    search_tx: Some(search_tx),
                }
            }
            Err(error) => {
                runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
                Self::failed(Some(event_tx), error)
            }
        }
    }

    fn failed(event_tx: Option<UnboundedSender<PlatformEvent>>, error: String) -> Self {
        Self {
            backend: None,
            runtime: None,
            snapshot: StateSnapshot::empty(),
            startup_error: Some(error),
            event_tx,
            command_tx: None,
            shared: None,
            search_tx: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.backend.is_some()
    }

    pub fn backend(&self) -> Option<&Backend> {
        self.backend.as_ref()
    }

    /// Snapshot captured at startup; live updates arrive as
    /// [`BackendEvent::Snapshot`] through the platform event channel.
    pub fn snapshot(&self) -> &StateSnapshot {
        &self.snapshot
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    /// Ask the backend to regenerate one assistant answer in place.
    ///
    /// Returns `true` when the command was accepted for asynchronous
    /// execution. Backend failures (unconfigured model, busy session, invalid
    /// target message, ...) are forwarded to the UI as
    /// [`BackendEvent::Notice`] with [`NoticeLevel::Error`].
    pub fn regenerate(&self, session_id: impl Into<String>, message_id: impl Into<String>) -> bool {
        self.dispatch(UiCommand::regenerate(session_id, message_id))
    }

    /// Ask the backend to edit one user message and resend from it.
    ///
    /// Both validation failures and started runs are delivered back as
    /// [`UiEvent::EditUserMessage`] with the matching `request_id`.
    pub fn edit_user_message(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        message_id: impl Into<String>,
        content: String,
        references: HashMap<String, ImageReference>,
    ) -> bool {
        self.dispatch(UiCommand::EditUserMessage {
            request_id,
            session_id: session_id.into(),
            message_id: message_id.into(),
            content,
            references,
        })
    }

    /// Forward a UI command to the background runtime.
    pub fn dispatch(&self, command: UiCommand) -> bool {
        match self.enqueue(command) {
            Ok(()) => true,
            Err(message) => {
                self.emit_notice(NoticeLevel::Error, message);
                false
            }
        }
    }

    fn unavailable_message(&self) -> String {
        self.startup_error
            .clone()
            .unwrap_or_else(|| "后台运行时未启动".to_string())
    }

    fn next_watermark(&self) -> u64 {
        self.shared
            .as_ref()
            .map_or(0, |shared| shared.seq.load(Ordering::SeqCst))
    }

    fn enqueue(&self, command: UiCommand) -> Result<(), String> {
        let Some(command_tx) = &self.command_tx else {
            return Err(self.unavailable_message());
        };
        command_tx
            .send(QueuedCommand {
                watermark: self.next_watermark(),
                command,
            })
            .map_err(|_| "后台任务通道已关闭".to_string())
    }

    fn queue_write(&self, update: impl FnOnce(&Arc<SharedWrites>)) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        if self.command_tx.is_none() {
            return false;
        }
        update(shared);
        true
    }

    /// Queue a coalesced composer draft save. Non-blocking; repeated calls for
    /// the same session keep only the latest content and persist it after a
    /// short trailing debounce or at the next ordered boundary command.
    pub fn queue_draft(&self, session_id: impl Into<String>, content: impl Into<String>) -> bool {
        self.queue_draft_with_attachments(session_id, content, Vec::new(), 0)
    }

    /// Queue a coalesced composer draft save including image attachments and
    /// the monotonic next image ordinal.
    pub fn queue_draft_with_attachments(
        &self,
        session_id: impl Into<String>,
        content: impl Into<String>,
        attachments: Vec<ImageAttachment>,
        next_number: u32,
    ) -> bool {
        let session_id = session_id.into();
        let content = content.into();
        self.queue_write(|shared| {
            shared.queue_draft(session_id, content, attachments, next_number);
        })
    }

    /// Queue a coalesced scroll-anchor save for a session.
    pub fn queue_scroll_anchor(
        &self,
        session_id: impl Into<String>,
        anchor: Option<String>,
    ) -> bool {
        let session_id = session_id.into();
        self.queue_write(|shared| {
            shared.queue_scroll(session_id, anchor);
        })
    }

    /// Queue an ordered desktop-settings write on the single worker lane.
    pub fn save_desktop_settings(&self, settings: DesktopSettings) -> bool {
        self.enqueue(UiCommand::SaveSettings { settings }).is_ok()
    }

    /// Ask the worker to flush coalesced writes after commands already queued.
    pub fn request_flush(&self) -> bool {
        self.enqueue(UiCommand::Flush { ack: None }).is_ok()
    }

    /// Flush coalesced writes and wait until the ordered lane reaches this
    /// point. Must not be called from inside the Tokio runtime; the GPUI main
    /// thread and synchronous tests are the intended callers.
    pub fn flush(&self) -> bool {
        let Some(runtime) = self.runtime.as_ref() else {
            return false;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .enqueue(UiCommand::Flush { ack: Some(ack_tx) })
            .is_err()
        {
            return false;
        }
        runtime.block_on(async move {
            matches!(
                tokio::time::timeout(FLUSH_TIMEOUT, ack_rx).await,
                Ok(Ok(()))
            )
        })
    }

    /// Submit a message on the ordered lane. `submit_seq` is captured when
    /// the command is queued so drafts saved before the send can be discarded
    /// on success, while edits started after the send are kept.
    pub fn submit_message(
        &self,
        request_id: u64,
        session_hint: Option<String>,
        content: String,
    ) -> bool {
        self.submit_message_with_attachments(request_id, session_hint, content, Vec::new())
    }

    /// Submit a message together with composer image attachments.
    pub fn submit_message_with_attachments(
        &self,
        request_id: u64,
        session_hint: Option<String>,
        content: String,
        attachments: Vec<ImageAttachment>,
    ) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        let submit_seq = shared.seq.load(Ordering::SeqCst);
        self.command_tx.as_ref().is_some_and(|tx| {
            tx.send(QueuedCommand {
                watermark: submit_seq,
                command: UiCommand::Submit {
                    request_id,
                    session_hint,
                    submit_seq,
                    content,
                    attachments,
                },
            })
            .is_ok()
        })
    }

    pub fn new_session(&self) -> Result<(), String> {
        self.enqueue(UiCommand::NewSession)
    }

    pub fn switch_session(&self, session_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::SwitchSession { session_id })
    }

    pub fn steer(
        &self,
        request_id: u64,
        session_id: String,
        content: String,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::Steer {
            request_id,
            session_id,
            content,
        })
    }

    pub fn cancel_active(&self, session_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::CancelActive { session_id })
    }

    pub fn resolve_approval(
        &self,
        session_id: String,
        tool_call_id: String,
        approved: bool,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::ResolveApproval {
            session_id,
            tool_call_id,
            approved,
        })
    }

    pub fn set_access_mode(&self, mode: AccessMode) -> Result<(), String> {
        self.enqueue(UiCommand::SetAccessMode { mode })
    }

    /// Change the active session workspace root (`folder = None` restores the
    /// built-in default workspace).
    pub fn set_workspace(
        &self,
        session_id: Option<String>,
        folder: Option<PathBuf>,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::SetWorkspace {
            session_id,
            folder,
            relocate: false,
        })
    }

    /// Explicitly repair a session whose original workspace root is
    /// unavailable (`folder = None` restores the built-in default workspace).
    pub fn relocate_workspace(
        &self,
        session_id: Option<String>,
        folder: Option<PathBuf>,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::SetWorkspace {
            session_id,
            folder,
            relocate: true,
        })
    }

    /// Open the native folder picker on a background STA thread, then apply
    /// the chosen folder as the session workspace root.
    pub fn pick_workspace_folder(
        &self,
        request_id: u64,
        session_id: Option<String>,
        owner_hwnd: isize,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::PickWorkspaceFolder {
            request_id,
            session_id,
            owner_hwnd,
            relocate: false,
        })
    }

    /// Open the native folder picker and explicitly relocate an unavailable
    /// workspace root in place on the original session.
    pub fn relocate_workspace_folder(
        &self,
        request_id: u64,
        session_id: Option<String>,
        owner_hwnd: isize,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::PickWorkspaceFolder {
            request_id,
            session_id,
            owner_hwnd,
            relocate: true,
        })
    }

    pub fn edit_queued(
        &self,
        session_id: String,
        item_id: String,
        content: String,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::EditQueued {
            session_id,
            item_id,
            content,
        })
    }

    pub fn delete_queued(&self, session_id: String, item_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::DeleteQueued {
            session_id,
            item_id,
        })
    }

    pub fn resume_queue(&self, session_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::ResumeQueue { session_id })
    }

    pub fn retry_last(&self, session_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::RetryLast { session_id })
    }

    pub fn clear_history(&self) -> Result<(), String> {
        self.enqueue(UiCommand::ClearHistory)
    }

    pub fn save_model_settings(&self, input: ModelSettingsInput) -> Result<(), String> {
        self.enqueue(UiCommand::SaveModelSettings { input })
    }

    pub fn save_model_provider(&self, input: ModelProviderInput) -> Result<(), String> {
        self.enqueue(UiCommand::SaveModelProvider { input })
    }

    pub fn delete_model_provider(&self, provider_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::DeleteModelProvider { provider_id })
    }

    pub fn clear_provider_key(&self, provider_id: String) -> Result<(), String> {
        self.enqueue(UiCommand::ClearProviderKey { provider_id })
    }

    pub fn select_active_model(
        &self,
        provider_id: String,
        model_name: String,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::SelectActiveModel {
            provider_id,
            model_name,
        })
    }

    pub fn clear_model_key(&self) -> Result<(), String> {
        self.enqueue(UiCommand::ClearModelKey)
    }

    pub fn test_model_settings(&self, input: ModelSettingsInput) -> Result<(), String> {
        self.enqueue(UiCommand::TestModelSettings { input })
    }

    pub fn test_provider_model(&self, input: TestProviderModelInput) -> Result<(), String> {
        self.enqueue(UiCommand::TestProviderModel { input })
    }

    pub fn fetch_provider_models(&self, input: FetchModelsInput) -> Result<(), String> {
        self.enqueue(UiCommand::FetchProviderModels { input })
    }

    pub fn save_mcp_settings(&self, input: McpSettingsInput) -> Result<(), String> {
        self.enqueue(UiCommand::SaveMcpSettings { input })
    }

    pub fn save_mcp_server(
        &self,
        original: Option<String>,
        input: McpSettingsInput,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::SaveMcpServer { original, input })
    }

    pub fn delete_mcp_server(&self, name: String) -> Result<(), String> {
        self.enqueue(UiCommand::DeleteMcpServer { name })
    }

    pub fn set_mcp_enabled(&self, name: String, enabled: bool) -> Result<(), String> {
        self.set_mcp_enabled_confirmed(name, enabled, false)
    }

    pub fn set_mcp_enabled_confirmed(
        &self,
        name: String,
        enabled: bool,
        confirmed: bool,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::SetMcpEnabled {
            name,
            enabled,
            confirmed,
        })
    }

    pub fn clear_mcp_token(&self) -> Result<(), String> {
        self.enqueue(UiCommand::ClearMcpToken)
    }

    pub fn test_mcp_settings(&self, input: McpSettingsInput) -> Result<(), String> {
        self.enqueue(UiCommand::TestMcpSettings { input })
    }

    pub fn test_mcp_server(
        &self,
        request_id: u64,
        original: Option<String>,
        input: McpSettingsInput,
    ) -> Result<(), String> {
        self.test_mcp_server_confirmed(request_id, original, input, false)
    }

    pub fn test_mcp_server_confirmed(
        &self,
        request_id: u64,
        original: Option<String>,
        input: McpSettingsInput,
        confirm_execution: bool,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::TestMcpServer {
            request_id,
            original,
            input,
            confirm_execution,
        })
    }

    pub fn save_hotkey_config(
        &self,
        primary: String,
        alternatives: Vec<String>,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::SaveHotkeyConfig {
            primary,
            alternatives,
        })
    }

    pub fn start_translation(&self, request_id: u64, source: String) -> Result<(), String> {
        self.enqueue(UiCommand::StartTranslation { request_id, source })
    }

    pub fn cancel_translation(&self) -> Result<(), String> {
        self.enqueue(UiCommand::CancelTranslation)
    }

    pub fn commit_translation(
        &self,
        request_id: u64,
        source: String,
        translated: String,
    ) -> Result<(), String> {
        self.enqueue(UiCommand::CommitTranslation {
            request_id,
            source,
            translated,
        })
    }

    pub fn add_memory_fact(&self, fact: String) -> Result<(), String> {
        self.enqueue(UiCommand::MemoryAdd { fact })
    }

    pub fn forget_memory_fact(&self, target: String) -> Result<(), String> {
        self.enqueue(UiCommand::MemoryForget { target })
    }

    pub fn undo_memory_change(&self) -> Result<(), String> {
        self.enqueue(UiCommand::MemoryUndo)
    }

    pub fn open_local_asset_path(&self, path: String) -> Result<(), String> {
        self.enqueue(UiCommand::MemoryOpenPath { path })
    }

    pub fn refresh_memory_skills(&self) -> Result<(), String> {
        self.enqueue(UiCommand::RefreshMemorySkills)
    }

    pub fn set_skill_enabled(&self, name: String, enabled: bool) -> Result<(), String> {
        self.enqueue(UiCommand::SetSkillEnabled { name, enabled })
    }

    /// Queue the newest `/resume` query. The search worker keeps only the
    /// latest request, coalesces rapid edits and drops superseded results.
    pub fn request_session_search(&self, request_id: u64, query: String) -> bool {
        let Some(search_tx) = &self.search_tx else {
            return false;
        };
        search_tx
            .send(Some(SearchRequest { request_id, query }))
            .is_ok()
    }

    /// Cancel any pending or in-flight `/resume` search result delivery.
    pub fn cancel_session_search(&self) -> bool {
        let Some(search_tx) = &self.search_tx else {
            return false;
        };
        search_tx.send(None).is_ok()
    }

    fn emit_notice(&self, level: NoticeLevel, message: String) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(PlatformEvent::Backend(BackendEvent::Notice(Notice {
                level,
                message,
                action: None,
            })));
        }
    }

    fn drain_and_shutdown(&mut self) {
        let watermark = self
            .shared
            .as_ref()
            .map_or(0, |shared| shared.seq.load(Ordering::SeqCst));
        if let (Some(tx), Some(runtime)) = (self.command_tx.take(), self.runtime.as_ref()) {
            let (ack_tx, ack_rx) = oneshot::channel();
            if tx
                .send(QueuedCommand {
                    watermark,
                    command: UiCommand::Shutdown { ack: ack_tx },
                })
                .is_ok()
            {
                let _ = runtime.block_on(async move {
                    tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, ack_rx).await
                });
            }
        }
        self.backend.take();
        self.command_tx.take();
        self.shared.take();
        self.search_tx.take();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
        }
    }

    /// Stop the runtime; called on real quit (tray `退出` / more menu).
    /// Pending coalesced writes and already-queued commands are drained first
    /// (bounded by [`SHUTDOWN_DRAIN_TIMEOUT`]).
    pub fn shutdown(&mut self) {
        self.drain_and_shutdown();
    }
}

impl Drop for RuntimeBridge {
    fn drop(&mut self) {
        self.drain_and_shutdown();
    }
}

fn send_ui(event_tx: &Option<UnboundedSender<PlatformEvent>>, event: UiEvent) {
    if let Some(tx) = event_tx {
        let _ = tx.send(PlatformEvent::Ui(event));
    }
}

fn emit_backend_notice(
    event_tx: &Option<UnboundedSender<PlatformEvent>>,
    level: NoticeLevel,
    message: String,
) {
    if let Some(tx) = event_tx {
        let _ = tx.send(PlatformEvent::Backend(BackendEvent::Notice(Notice {
            level,
            message,
            action: None,
        })));
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("后台任务执行失败：{error}"))
}

fn flatten<T>(result: Result<Result<T, String>, String>) -> Result<T, String> {
    match result {
        Ok(inner) => inner,
        Err(error) => Err(error),
    }
}

async fn run_worker(
    mut command_rx: UnboundedReceiver<QueuedCommand>,
    shared: Arc<SharedWrites>,
    backend: Backend,
    paths: AppPaths,
    event_tx: Option<UnboundedSender<PlatformEvent>>,
) {
    let sleep = tokio::time::sleep(Duration::from_secs(0));
    tokio::pin!(sleep);
    let mut timer_armed = false;
    loop {
        if !timer_armed && !shared.is_empty() {
            sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + DRAFT_DEBOUNCE);
            timer_armed = true;
        }
        tokio::select! {
            biased;
            maybe_command = command_rx.recv() => {
                let Some(QueuedCommand { watermark, command }) = maybe_command else {
                    flush_pending_through(&shared, &backend, u64::MAX).await;
                    break;
                };
                match command {
                    UiCommand::Flush { ack } => {
                        timer_armed = false;
                        flush_pending_through(&shared, &backend, watermark).await;
                        if let Some(ack) = ack {
                            let _ = ack.send(());
                        }
                    }
                    UiCommand::Shutdown { ack } => {
                        flush_pending_through(&shared, &backend, u64::MAX).await;
                        let _ = ack.send(());
                        break;
                    }
                    UiCommand::SaveSettings { settings } => {
                        let paths = paths.clone();
                        match tokio::task::spawn_blocking(move || settings.save(&paths)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(%error, "failed to persist desktop settings");
                            }
                            Err(error) => {
                                tracing::warn!(%error, "desktop settings save task failed");
                            }
                        }
                    }
                    command => {
                        timer_armed = false;
                        handle_command(command, watermark, &shared, &backend, &event_tx).await;
                    }
                }
            }
            _ = sleep.as_mut(), if timer_armed => {
                timer_armed = false;
                flush_pending_through(&shared, &backend, u64::MAX).await;
            }
            _ = shared.notify.notified() => {
                // Trailing debounce: restart the short timer on the next loop
                // iteration whenever new writes arrived.
                timer_armed = false;
            }
        }
    }
}

async fn handle_command(
    command: UiCommand,
    watermark: u64,
    shared: &Arc<SharedWrites>,
    backend: &Backend,
    event_tx: &Option<UnboundedSender<PlatformEvent>>,
) {
    if let UiCommand::Submit {
        request_id,
        session_hint,
        content,
        attachments,
        ..
    } = command
    {
        handle_submit(
            SubmitCommand {
                request_id,
                session_hint,
                submit_seq: watermark,
                content,
                attachments,
            },
            shared,
            backend,
            event_tx,
        )
        .await;
        return;
    }

    // Every ordered boundary command flushes only writes queued before it;
    // anything typed after the boundary stays pending for its own debounce or
    // later flush.
    flush_pending_through(shared, backend, watermark).await;

    match command {
        UiCommand::Regenerate {
            session_id,
            message_id,
        } => {
            let backend = backend.clone();
            let result = flatten(
                blocking(move || backend.regenerate_message(&session_id, &message_id)).await,
            );
            if let Err(error) = result {
                emit_backend_notice(event_tx, NoticeLevel::Error, error);
            }
        }
        UiCommand::EditUserMessage {
            request_id,
            session_id,
            message_id,
            content,
            references,
        } => {
            let backend = backend.clone();
            let call_session = session_id.clone();
            let call_message = message_id.clone();
            let result = flatten(
                blocking(move || {
                    backend.edit_user_message(
                        &call_session,
                        &call_message,
                        content,
                        Some(references),
                    )
                })
                .await,
            );
            send_ui(
                event_tx,
                UiEvent::EditUserMessage {
                    request_id,
                    session_id,
                    message_id,
                    result,
                },
            );
        }
        UiCommand::NewSession => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.new_session()).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::NewSession,
                    result: result.map(|_| ()),
                },
            );
        }
        UiCommand::SwitchSession { session_id } => {
            let backend = backend.clone();
            let call_session = session_id.clone();
            let result = flatten(blocking(move || backend.switch_session(&call_session)).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::SwitchSession,
                    result,
                },
            );
        }
        UiCommand::Steer {
            request_id,
            session_id,
            content,
        } => {
            let backend = backend.clone();
            let call_content = content.clone();
            let call_session = session_id.clone();
            let result =
                flatten(blocking(move || backend.steer(&call_session, call_content)).await);
            send_ui(
                event_tx,
                UiEvent::Steer {
                    request_id,
                    session_id,
                    content,
                    result,
                },
            );
        }
        UiCommand::CancelActive { session_id } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.cancel_active(&session_id)).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::CancelActive,
                    result,
                },
            );
        }
        UiCommand::ResolveApproval {
            session_id,
            tool_call_id,
            approved,
        } => {
            let backend = backend.clone();
            let result = flatten(
                blocking(move || backend.resolve_approval(&session_id, &tool_call_id, approved))
                    .await,
            );
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::ResolveApproval,
                    result,
                },
            );
        }
        UiCommand::SetAccessMode { mode } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.set_access_mode(mode)).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::AccessMode(mode),
                    result,
                },
            );
        }
        UiCommand::SetWorkspace {
            session_id,
            folder,
            relocate,
        } => {
            flush_pending_through(shared, backend, watermark).await;
            let backend = backend.clone();
            let result = flatten(
                blocking(move || {
                    if relocate {
                        backend.relocate_session_workspace(session_id.as_deref(), folder.as_deref())
                    } else {
                        backend.set_session_workspace(session_id.as_deref(), folder.as_deref())
                    }
                })
                .await,
            );
            send_ui(event_tx, UiEvent::WorkspaceChanged { result });
        }
        UiCommand::PickWorkspaceFolder {
            request_id,
            session_id,
            owner_hwnd,
            relocate,
        } => {
            flush_pending_through(shared, backend, watermark).await;
            let backend = backend.clone();
            let result = flatten(
                blocking(move || {
                    let selected =
                        crate::platform::windows::folder_picker::pick_folder(owner_hwnd)?;
                    let Some(path) = selected else {
                        return Ok(None);
                    };
                    if relocate {
                        backend
                            .relocate_session_workspace(session_id.as_deref(), Some(path.as_path()))
                            .map(Some)
                    } else {
                        backend
                            .set_session_workspace(session_id.as_deref(), Some(path.as_path()))
                            .map(Some)
                    }
                })
                .await,
            );
            send_ui(event_tx, UiEvent::WorkspacePick { request_id, result });
        }
        UiCommand::EditQueued {
            session_id,
            item_id,
            content,
        } => {
            let backend = backend.clone();
            let result = flatten(
                blocking(move || backend.edit_queued(&session_id, &item_id, content)).await,
            );
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::EditQueued,
                    result,
                },
            );
        }
        UiCommand::DeleteQueued {
            session_id,
            item_id,
        } => {
            let backend = backend.clone();
            let result =
                flatten(blocking(move || backend.delete_queued(&session_id, &item_id)).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::DeleteQueued,
                    result,
                },
            );
        }
        UiCommand::ResumeQueue { session_id } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.resume_queue(&session_id)).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::ResumeQueue,
                    result,
                },
            );
        }
        UiCommand::RetryLast { session_id } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.retry_last(&session_id)).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::RetryLast,
                    result,
                },
            );
        }
        UiCommand::ClearHistory => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.clear_history()).await);
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::ClearHistory,
                    result: result.map(|_| ()),
                },
            );
        }
        UiCommand::SaveModelSettings { input } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.save_model_settings(input)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::SaveModel,
                    result,
                },
            );
        }
        UiCommand::SaveModelProvider { input } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.save_model_provider(input)).await);
            send_ui(event_tx, UiEvent::ModelProviderSaved { result });
        }
        UiCommand::DeleteModelProvider { provider_id } => {
            let backend = backend.clone();
            let result =
                flatten(blocking(move || backend.delete_model_provider(&provider_id)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::DeleteModelProvider,
                    result,
                },
            );
        }
        UiCommand::ClearProviderKey { provider_id } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.clear_provider_key(&provider_id)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::ClearModelKey,
                    result,
                },
            );
        }
        UiCommand::SelectActiveModel {
            provider_id,
            model_name,
        } => {
            let backend = backend.clone();
            let result = flatten(
                blocking(move || backend.select_active_model(&provider_id, &model_name)).await,
            )
            .map(|_| ());
            send_ui(
                event_tx,
                UiEvent::Operation {
                    kind: OperationKind::SelectModel,
                    result,
                },
            );
        }
        UiCommand::ClearModelKey => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.clear_model_key()).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::ClearModelKey,
                    result,
                },
            );
        }
        UiCommand::TestModelSettings { input } => {
            let backend = backend.clone();
            let result = blocking(move || backend.test_model_settings(input)).await;
            if let Err(error) = result {
                tracing::warn!(%error, "model connection test dispatch failed");
            }
        }
        UiCommand::TestProviderModel { input } => {
            let backend = backend.clone();
            let result = blocking(move || backend.test_provider_model(input)).await;
            if let Err(error) = result {
                tracing::warn!(%error, "provider model connection test dispatch failed");
            }
        }
        UiCommand::FetchProviderModels { input } => {
            let backend = backend.clone();
            let result = blocking(move || backend.fetch_provider_models(input)).await;
            if let Err(error) = result {
                tracing::warn!(%error, "fetch provider models dispatch failed");
            }
        }
        UiCommand::SaveMcpSettings { input } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.save_mcp_settings(input)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::SaveMcp,
                    result,
                },
            );
        }
        UiCommand::SaveMcpServer { original, input } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.save_mcp_server(original, input)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::SaveMcp,
                    result,
                },
            );
        }
        UiCommand::DeleteMcpServer { name } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.delete_mcp_server(name)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::SaveMcp,
                    result,
                },
            );
        }
        UiCommand::SetMcpEnabled {
            name,
            enabled,
            confirmed,
        } => {
            let backend = backend.clone();
            let result = flatten(
                blocking(move || backend.set_mcp_enabled_confirmed(name, enabled, confirmed)).await,
            );
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::SaveMcp,
                    result,
                },
            );
        }
        UiCommand::ClearMcpToken => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.clear_mcp_token()).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::ClearMcpToken,
                    result,
                },
            );
        }
        UiCommand::TestMcpSettings { input } => {
            let backend = backend.clone();
            let result = blocking(move || backend.test_mcp_settings(input)).await;
            if let Err(error) = result {
                tracing::warn!(%error, "MCP connection test dispatch failed");
            }
        }
        UiCommand::TestMcpServer {
            request_id,
            original,
            input,
            confirm_execution,
        } => {
            let backend = backend.clone();
            let result = blocking(move || {
                backend.test_mcp_server_with_confirmation(
                    request_id,
                    original,
                    input,
                    confirm_execution,
                )
            })
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "MCP connection test dispatch failed");
            }
        }
        UiCommand::SaveHotkeyConfig {
            primary,
            alternatives,
        } => {
            let backend = backend.clone();
            let result =
                flatten(blocking(move || backend.save_hotkey_config(&primary, alternatives)).await);
            send_ui(
                event_tx,
                UiEvent::Settings {
                    action: SettingsApply::SaveHotkey,
                    result,
                },
            );
        }
        UiCommand::StartTranslation { request_id, source } => {
            let backend = backend.clone();
            let call_source = source.clone();
            let result = flatten(blocking(move || backend.start_translation(call_source)).await);
            send_ui(
                event_tx,
                UiEvent::TranslationStart {
                    request_id,
                    source,
                    result,
                },
            );
        }
        UiCommand::CancelTranslation => {
            let backend = backend.clone();
            if let Err(error) = blocking(move || backend.cancel_translation()).await {
                tracing::warn!(%error, "cancel translation task failed");
            }
        }
        UiCommand::CommitTranslation {
            request_id,
            source,
            translated,
        } => {
            let backend = backend.clone();
            let result =
                flatten(blocking(move || backend.commit_translation(source, translated)).await);
            send_ui(
                event_tx,
                UiEvent::TranslationCommit {
                    request_id,
                    result: result.map(|_| ()),
                },
            );
        }
        UiCommand::MemoryAdd { fact } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.add_memory_fact(&fact)).await);
            send_ui(
                event_tx,
                UiEvent::Memory {
                    action: MemoryActionKind::AddFact,
                    result,
                },
            );
        }
        UiCommand::MemoryForget { target } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.forget_memory_fact(&target)).await);
            send_ui(
                event_tx,
                UiEvent::Memory {
                    action: MemoryActionKind::ForgetFact,
                    result,
                },
            );
        }
        UiCommand::MemoryUndo => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.undo_memory_change()).await);
            send_ui(
                event_tx,
                UiEvent::Memory {
                    action: MemoryActionKind::UndoLast,
                    result,
                },
            );
        }
        UiCommand::MemoryOpenPath { path } => {
            let backend = backend.clone();
            let result = flatten(blocking(move || backend.open_local_asset_path(&path)).await);
            send_ui(
                event_tx,
                UiEvent::Memory {
                    action: MemoryActionKind::OpenPath,
                    result: result.map(|()| String::new()),
                },
            );
        }
        UiCommand::RefreshMemorySkills => {
            let backend = backend.clone();
            let result = blocking(move || backend.refresh_memory_skills())
                .await
                .map(|_| String::new());
            send_ui(
                event_tx,
                UiEvent::Memory {
                    action: MemoryActionKind::Refresh,
                    result,
                },
            );
        }
        UiCommand::SetSkillEnabled { name, enabled } => {
            let backend = backend.clone();
            let task_name = name.clone();
            let result =
                flatten(blocking(move || backend.set_skill_enabled(task_name, enabled)).await);
            send_ui(
                event_tx,
                UiEvent::SkillToggle {
                    name,
                    enabled,
                    result,
                },
            );
        }
        UiCommand::Submit { .. }
        | UiCommand::SaveSettings { .. }
        | UiCommand::Flush { .. }
        | UiCommand::Shutdown { .. } => {}
    }
}

struct SubmitCommand {
    request_id: u64,
    session_hint: Option<String>,
    submit_seq: u64,
    content: String,
    attachments: Vec<ImageAttachment>,
}

async fn handle_submit(
    command: SubmitCommand,
    shared: &Arc<SharedWrites>,
    backend: &Backend,
    event_tx: &Option<UnboundedSender<PlatformEvent>>,
) {
    let SubmitCommand {
        request_id,
        session_hint,
        submit_seq,
        content,
        attachments,
    } = command;
    // Flush only updates queued at or before this submit boundary. Drafts for
    // the submit target at or before the cutoff are held separately:
    // pre-send drafts must not be resurrected on success, while anything newer
    // (typed after pressing Enter) stays pending for the post-submit flush.
    let (batch, held_target) = take_pending_for_submit(shared, session_hint.as_deref(), submit_seq);
    flush_batch(backend, batch).await;

    // Read the coordinator's live in-memory active session immediately before
    // submitting so a stale UI hint cannot be delivered to another session.
    let stale_hint = backend.active_session_id() != session_hint;
    let result = if stale_hint {
        Err(SubmitError::Internal(
            "会话已切换，消息未发送，请重试。".to_string(),
        ))
    } else {
        let backend_call = backend.clone();
        let submit_content = content.clone();
        let submit_attachments = attachments.clone();
        let expected_session = session_hint.clone();
        let submit_result = tokio::task::spawn_blocking(move || {
            if backend_call.active_session_id() != expected_session {
                return Err(SubmitError::Internal(
                    "会话已切换，消息未发送，请重试。".to_string(),
                ));
            }
            backend_call.submit_message_with_attachments(submit_content, submit_attachments)
        })
        .await;
        match submit_result {
            Ok(result) => result,
            Err(error) => Err(SubmitError::Internal(format!("后台任务执行失败：{error}"))),
        }
    };

    let outcome_session_id = match &result {
        Ok(SubmitOutcomeView::Started { session_id, .. })
        | Ok(SubmitOutcomeView::Queued { session_id, .. }) => Some(session_id.clone()),
        Err(_) => None,
    };

    // `persist_user_message` (commit_message) and the queued branch already
    // clear the stored draft atomically on success, so only failed submits
    // need the held pre-send draft put back.
    if result.is_err()
        && let Some(draft) = held_target
    {
        reinsert_pending_draft(shared, session_hint.clone(), draft);
    }

    let resolved_session_id = match outcome_session_id {
        Some(session_id) => Some(session_id),
        None if session_hint.is_none()
            && (stale_hint
                || matches!(
                    &result,
                    Err(SubmitError::Internal(_) | SubmitError::WorkspaceUnavailable(_))
                )) =>
        {
            backend.active_session_id()
        }
        None => None,
    };

    send_ui(
        event_tx,
        UiEvent::Submit {
            request_id,
            session_hint,
            resolved_session_id,
            content,
            attachments,
            result,
        },
    );
}

async fn run_search_worker(
    mut rx: watch::Receiver<Option<SearchRequest>>,
    backend: Backend,
    event_tx: Option<UnboundedSender<PlatformEvent>>,
) {
    loop {
        if rx.changed().await.is_err() {
            break;
        }
        // The watch channel keeps only the newest request and this single
        // consumer runs queries serially, so rapid edits coalesce without an
        // artificial debounce delay on the common single-query path.
        let Some(current) = rx.borrow_and_update().clone() else {
            continue;
        };
        if rx.borrow().as_ref() != Some(&current) {
            continue;
        }

        let backend_call = backend.clone();
        let request_id = current.request_id;
        let query = current.query.clone();
        let search_query = query.clone();
        let result =
            tokio::task::spawn_blocking(move || backend_call.search_sessions(&search_query)).await;
        let result = match result {
            Ok(result) => result,
            Err(error) => Err(format!("搜索会话失败：{error}")),
        };

        let still_current = rx
            .borrow()
            .as_ref()
            .is_some_and(|latest| latest.request_id == request_id && latest.query == query);
        if still_current {
            send_ui(
                &event_tx,
                UiEvent::SessionSearch {
                    request_id,
                    query,
                    result,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::MemoryCredentialStore;
    use chrono::Utc;
    use metis_core::{SessionInfo, Store};
    use tempfile::TempDir;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    struct TestBridge {
        bridge: RuntimeBridge,
        paths: AppPaths,
        rx: UnboundedReceiver<PlatformEvent>,
        _dir: TempDir,
    }

    impl TestBridge {
        fn start_with_sessions(sessions: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().expect("create temp dir");
            let paths = AppPaths::from_home(dir.path());
            paths.ensure_directories().expect("create metis dirs");
            if !sessions.is_empty() {
                let store = Store::open(paths.database_path()).expect("open fixture store");
                for (id, title) in sessions {
                    store
                        .insert_session(&SessionInfo::with_id(*id, *title, Utc::now()))
                        .expect("insert fixture session");
                }
            }
            let (tx, rx) = unbounded_channel();
            let bridge =
                RuntimeBridge::start_at(tx, paths.clone(), Arc::new(MemoryCredentialStore::new()));
            assert!(
                bridge.is_running(),
                "bridge failed to start: {:?}",
                bridge.startup_error()
            );
            Self {
                bridge,
                paths,
                rx,
                _dir: dir,
            }
        }

        fn start() -> Self {
            Self::start_with_sessions(&[])
        }

        fn store(&self) -> Store {
            Store::open(self.paths.database_path()).expect("open reader store")
        }
    }

    fn wait_ui_event(tb: &mut TestBridge, mut predicate: impl FnMut(&UiEvent) -> bool) -> UiEvent {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    panic!("timed out waiting for UiEvent");
                }
                match tokio::time::timeout(remaining, tb.rx.recv()).await {
                    Ok(Some(PlatformEvent::Ui(event))) if predicate(&event) => return event,
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("platform event channel closed"),
                    Err(_) => panic!("timed out waiting for UiEvent"),
                }
            }
        })
    }

    fn expect_no_matching_ui_event(
        tb: &mut TestBridge,
        wait: Duration,
        mut predicate: impl FnMut(&UiEvent) -> bool,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, tb.rx.recv()).await {
                    Ok(Some(PlatformEvent::Ui(event))) if predicate(&event) => {
                        panic!("unexpected UI event: {event:?}");
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        });
    }

    #[test]
    fn drafts_coalesce_flush_and_shutdown_drains_latest_values() {
        let mut tb = TestBridge::start();
        let session_id = tb
            .bridge
            .backend()
            .expect("running backend")
            .new_session()
            .expect("create session")
            .id;

        assert!(tb.bridge.queue_draft(&session_id, "draft-v1"));
        assert!(tb.bridge.queue_draft(&session_id, "draft-v2"));
        assert!(tb.bridge.queue_draft(&session_id, "draft-v3"));
        assert!(
            tb.bridge
                .queue_scroll_anchor(&session_id, Some("120.50".into()))
        );
        assert!(tb.bridge.flush());
        {
            let store = tb.store();
            assert_eq!(
                store.get_draft(&session_id).unwrap().unwrap().content,
                "draft-v3"
            );
            assert_eq!(
                store
                    .get_session(&session_id)
                    .unwrap()
                    .unwrap()
                    .scroll_anchor
                    .as_deref(),
                Some("120.50")
            );
        }

        // Real quit must drain queued writes without an explicit flush.
        assert!(tb.bridge.queue_draft(&session_id, "shutdown-latest"));
        assert!(
            tb.bridge
                .queue_scroll_anchor(&session_id, Some("240.00".into()))
        );
        tb.bridge.shutdown();
        let store = tb.store();
        assert_eq!(
            store.get_draft(&session_id).unwrap().unwrap().content,
            "shutdown-latest"
        );
        assert_eq!(
            store
                .get_session(&session_id)
                .unwrap()
                .unwrap()
                .scroll_anchor
                .as_deref(),
            Some("240.00")
        );
    }

    #[test]
    fn switch_and_new_session_boundaries_flush_before_target_and_isolate_drafts() {
        let mut tb = TestBridge::start();
        let backend = tb.bridge.backend().expect("running backend").clone();
        let a = backend.new_session().expect("create session a").id;
        let b = backend.new_session().expect("create session b").id;

        assert!(tb.bridge.queue_draft(&a, "draft-a"));
        assert!(tb.bridge.queue_scroll_anchor(&a, Some("88.25".into())));
        assert!(tb.bridge.switch_session(a.clone()).is_ok());
        let event = wait_ui_event(&mut tb, |event| {
            matches!(
                event,
                UiEvent::Operation {
                    kind: OperationKind::SwitchSession,
                    ..
                }
            )
        });
        assert!(matches!(event, UiEvent::Operation { result: Ok(()), .. }));
        {
            let store = tb.store();
            assert_eq!(store.get_draft(&a).unwrap().unwrap().content, "draft-a");
            assert_eq!(
                store
                    .get_session(&a)
                    .unwrap()
                    .unwrap()
                    .scroll_anchor
                    .as_deref(),
                Some("88.25")
            );
        }
        assert_eq!(
            backend.snapshot().active_session_id.as_deref(),
            Some(a.as_str())
        );

        // A draft for another session queued after the switch stays isolated.
        assert!(tb.bridge.queue_draft(&b, "draft-b"));
        assert!(tb.bridge.flush());
        {
            let store = tb.store();
            assert_eq!(store.get_draft(&a).unwrap().unwrap().content, "draft-a");
            assert_eq!(store.get_draft(&b).unwrap().unwrap().content, "draft-b");
        }

        // New-session boundary flushes the old session's latest draft first.
        assert!(tb.bridge.queue_draft(&a, "before-new-session"));
        assert!(tb.bridge.new_session().is_ok());
        let event = wait_ui_event(&mut tb, |event| {
            matches!(
                event,
                UiEvent::Operation {
                    kind: OperationKind::NewSession,
                    ..
                }
            )
        });
        assert!(matches!(event, UiEvent::Operation { result: Ok(()), .. }));
        let new_active = backend
            .snapshot()
            .active_session_id
            .expect("new session active");
        assert_ne!(new_active, a);
        assert_ne!(new_active, b);
        assert_eq!(
            tb.store().get_draft(&a).unwrap().unwrap().content,
            "before-new-session"
        );
    }

    #[test]
    fn failed_submit_keeps_pre_send_draft_and_newer_input_is_not_overwritten() {
        let mut tb = TestBridge::start();
        let backend = tb.bridge.backend().expect("running backend").clone();
        let a = backend.new_session().expect("create session a").id;
        let b = backend.new_session().expect("create session b").id;
        assert!(tb.bridge.switch_session(a.clone()).is_ok());
        wait_ui_event(&mut tb, |event| {
            matches!(
                event,
                UiEvent::Operation {
                    kind: OperationKind::SwitchSession,
                    ..
                }
            )
        });

        assert!(tb.bridge.queue_draft(&a, "draft-a-before"));
        assert!(tb.bridge.queue_scroll_anchor(&a, Some("55.5".into())));
        assert!(tb.bridge.queue_draft(&b, "draft-b"));
        assert!(
            tb.bridge
                .submit_message(7, Some(a.clone()), "draft-a-before".into())
        );
        // Typed after pressing Enter, before the failed result comes back.
        assert!(tb.bridge.queue_draft(&a, "typed-after-send"));

        let event = wait_ui_event(&mut tb, |event| {
            matches!(event, UiEvent::Submit { request_id: 7, .. })
        });
        match event {
            UiEvent::Submit {
                session_hint,
                resolved_session_id,
                result,
                ..
            } => {
                assert_eq!(session_hint.as_deref(), Some(a.as_str()));
                assert!(resolved_session_id.is_none());
                assert!(matches!(result, Err(SubmitError::ModelNotConfigured(_))));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        {
            let store = tb.store();
            assert_eq!(store.get_draft(&b).unwrap().unwrap().content, "draft-b");
            assert_eq!(
                store
                    .get_session(&a)
                    .unwrap()
                    .unwrap()
                    .scroll_anchor
                    .as_deref(),
                Some("55.5")
            );
        }
        assert!(tb.bridge.flush());
        assert_eq!(
            tb.store().get_draft(&a).unwrap().unwrap().content,
            "typed-after-send"
        );

        // Without newer typing, the failed pre-send draft is restored.
        assert!(tb.bridge.queue_draft(&a, "only-fail"));
        assert!(
            tb.bridge
                .submit_message(8, Some(a.clone()), "only-fail".into())
        );
        let event = wait_ui_event(&mut tb, |event| {
            matches!(event, UiEvent::Submit { request_id: 8, .. })
        });
        assert!(matches!(
            event,
            UiEvent::Submit {
                result: Err(SubmitError::ModelNotConfigured(_)),
                ..
            }
        ));
        assert!(tb.bridge.flush());
        assert_eq!(
            tb.store().get_draft(&a).unwrap().unwrap().content,
            "only-fail"
        );
    }

    #[test]
    fn stale_session_hint_is_rejected_before_submitting_to_another_session() {
        let mut tb = TestBridge::start();
        let backend = tb.bridge.backend().expect("running backend").clone();
        let a = backend.new_session().expect("create session a").id;
        let b = backend.new_session().expect("create session b").id;
        assert!(tb.bridge.switch_session(b.clone()).is_ok());
        wait_ui_event(&mut tb, |event| {
            matches!(
                event,
                UiEvent::Operation {
                    kind: OperationKind::SwitchSession,
                    ..
                }
            )
        });
        assert_eq!(
            backend.snapshot().active_session_id.as_deref(),
            Some(b.as_str())
        );

        assert!(tb.bridge.queue_draft(&a, "stale-for-a"));
        assert!(
            tb.bridge
                .submit_message(9, Some(a.clone()), "stale-for-a".into())
        );
        let event = wait_ui_event(&mut tb, |event| {
            matches!(event, UiEvent::Submit { request_id: 9, .. })
        });
        match event {
            UiEvent::Submit { result, .. } => match result {
                Err(SubmitError::Internal(message)) => {
                    assert!(
                        message.contains("会话已切换"),
                        "unexpected error: {message}"
                    );
                }
                other => panic!("unexpected result: {other:?}"),
            },
            other => panic!("unexpected event: {other:?}"),
        }

        // A stale "first turn" hint (`None`) must not deliver into the active
        // session either.
        assert!(
            tb.bridge
                .submit_message(10, None, "stale-first-turn".into())
        );
        let event = wait_ui_event(&mut tb, |event| {
            matches!(event, UiEvent::Submit { request_id: 10, .. })
        });
        assert!(matches!(
            event,
            UiEvent::Submit {
                result: Err(SubmitError::Internal(_)),
                ..
            }
        ));

        assert_eq!(
            backend.snapshot().active_session_id.as_deref(),
            Some(b.as_str())
        );
        assert!(tb.bridge.flush());
        assert_eq!(
            tb.store().get_draft(&a).unwrap().unwrap().content,
            "stale-for-a"
        );
        let current = backend.snapshot().current.expect("session b current");
        assert!(current.messages.is_empty());
    }

    #[test]
    fn search_coalesces_latest_query_and_cancel_drops_in_flight_result() {
        let mut tb = TestBridge::start_with_sessions(&[
            ("sess-alpha", "Alpha Launch Notes"),
            ("sess-beta", "Beta Migration Notes"),
        ]);

        assert!(tb.bridge.request_session_search(1, "alpha".into()));
        assert!(tb.bridge.request_session_search(2, "beta".into()));
        let event = wait_ui_event(&mut tb, |event| {
            matches!(event, UiEvent::SessionSearch { .. })
        });
        match event {
            UiEvent::SessionSearch {
                request_id,
                query,
                result,
            } => {
                assert_eq!(request_id, 2);
                assert_eq!(query, "beta");
                let hits = result.expect("search result");
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].id, "sess-beta");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        assert!(tb.bridge.request_session_search(3, "alpha".into()));
        assert!(tb.bridge.cancel_session_search());
        expect_no_matching_ui_event(&mut tb, Duration::from_millis(250), |event| {
            matches!(event, UiEvent::SessionSearch { .. })
        });
    }
}
