//! End-to-end integration tests for the Metis desktop Phase 2 backend
//! pipeline: local loopback mock OpenAI SSE server + local mock MCP HTTP server
//! + in-memory credential store + temporary `METIS_HOME` SQLite database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockMcpServer, MockModelResponse, MockModelServer, MockToolCall, ToolBehavior};
use metis_agent::ConnectionErrorKind;
use metis_core::{
    AppPaths, ChatMessage, MessageRole, QueuedMessage, RunState, RunStatus, Store, ToolCallRecord,
    ToolPhase,
};
use metis_desktop::backend::{
    Backend, BackendEvent, McpSettingsInput, McpStateView, ModelSettingsInput, StateSnapshot,
    SubmitError, SubmitOutcomeView, TranslationEvent,
};
use metis_desktop::credentials::{
    CredentialStore, MODEL_CREDENTIAL_REF, MemoryCredentialStore, mcp_credential_ref,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-secret-123";
const MCP_TOKEN: &str = "mcp-secret-token-456";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    creds: Arc<MemoryCredentialStore>,
    backend: Backend,
    rx: UnboundedReceiver<BackendEvent>,
}

fn open_context() -> Context {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend");
    Context {
        _dir: dir,
        paths,
        creds,
        backend,
        rx,
    }
}

fn configure_model(backend: &Backend, base_url: &str) {
    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: base_url.to_string(),
            model_name: "mock-model".to_string(),
            api_key: MODEL_KEY.to_string(),
            clear_api_key: false,
        })
        .expect("save model settings");
}

async fn wait_snapshot<F>(backend: &Backend, timeout: Duration, mut pred: F) -> StateSnapshot
where
    F: FnMut(&StateSnapshot) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snap = backend.snapshot();
        if pred(&snap) {
            return snap;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for snapshot condition; last snapshot: {snap:?}");
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_until<F>(timeout: Duration, mut pred: F, label: &str)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {label}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_run_succeeded(backend: &Backend, needle: &str) -> StateSnapshot {
    wait_snapshot(backend, Duration::from_secs(15), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Succeeded)
                && cur.messages.iter().any(|message| {
                    message.role == MessageRole::Assistant && message.content.contains(needle)
                })
        })
    })
    .await
}

async fn wait_event<F>(
    rx: &mut UnboundedReceiver<BackendEvent>,
    timeout: Duration,
    mut pred: F,
) -> BackendEvent
where
    F: FnMut(&BackendEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for backend event");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) => {
                if pred(&event) {
                    return event;
                }
            }
            Ok(None) => panic!("backend event channel closed"),
            Err(_) => panic!("timed out waiting for backend event"),
        }
    }
}

async fn wait_translation_finished(
    rx: &mut UnboundedReceiver<BackendEvent>,
    timeout: Duration,
) -> (String, bool, bool, Option<String>, String) {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut deltas = String::new();
    let mut current_id: Option<u64> = None;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for translation");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(BackendEvent::Translation(event))) => match event {
                TranslationEvent::Started { id } => {
                    current_id = Some(id);
                    deltas.clear();
                }
                TranslationEvent::Delta { id, delta } => {
                    if current_id.is_none() || current_id == Some(id) {
                        deltas.push_str(&delta);
                    }
                }
                TranslationEvent::Finished {
                    id,
                    ok,
                    cancelled,
                    message,
                    translated,
                } => {
                    if current_id.is_none() || current_id == Some(id) {
                        return (deltas, ok, cancelled, message, translated);
                    }
                }
            },
            Ok(Some(_)) => {}
            Ok(None) => panic!("backend event channel closed"),
            Err(_) => panic!("timed out waiting for translation"),
        }
    }
}

fn config_file(paths: &AppPaths) -> String {
    std::fs::read_to_string(paths.config_path()).expect("read config.toml")
}

// ---------------------------------------------------------------------------
// 1. Model config -> streaming reply -> persistence -> restart -> history
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_config_chat_persists_and_restart_restores_history_draft_and_followup() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("第一轮回答：你好，我是 Metis 助手"),
        MockModelResponse::text("第二轮回答：当然记得上一轮的内容"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds,
        backend,
        rx,
    } = ctx;

    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: mock.base_url(),
            model_name: "mock-model".to_string(),
            api_key: MODEL_KEY.to_string(),
            clear_api_key: false,
        })
        .expect("save model settings");

    let saved_config = config_file(&paths);
    assert!(
        !saved_config.contains(MODEL_KEY),
        "config.toml must never contain the plaintext API key"
    );
    assert!(saved_config.contains(MODEL_CREDENTIAL_REF));
    assert_eq!(
        creds.get(MODEL_CREDENTIAL_REF).expect("read credential"),
        Some(MODEL_KEY.to_string())
    );
    let snap = backend.snapshot();
    assert!(snap.model.configured);
    assert!(snap.model.has_api_key);
    assert_eq!(snap.model.model_name, "mock-model");

    let outcome = backend
        .submit_message("你好，请介绍一下你自己".to_string())
        .expect("submit first message");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));

    let snap = wait_run_succeeded(&backend, "第一轮回答").await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let current = snap.current.as_ref().expect("current session");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(current.messages[0].role, MessageRole::User);
    assert_eq!(current.messages[0].content, "你好，请介绍一下你自己");
    assert_eq!(current.messages[1].role, MessageRole::Assistant);
    assert!(current.messages[1].content.contains("第一轮回答"));
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.status),
        Some(RunStatus::Succeeded)
    );

    assert_eq!(mock.request_count(), 1);
    let requests = mock.requests();
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer sk-test-secret-123")
    );
    assert_eq!(
        requests[0]
            .body
            .get("model")
            .and_then(|value| value.as_str()),
        Some("mock-model")
    );
    assert!(mock.request_contains_text(0, "你好，请介绍一下你自己"));

    backend
        .save_draft(&session_id, "未发送的草稿内容")
        .expect("save draft");
    backend
        .save_scroll_anchor(&session_id, Some("321.50".to_string()))
        .expect("save scroll anchor");

    // Restart: drop the whole backend and reopen from the same METIS_HOME.
    drop(rx);
    drop(backend);
    let (tx2, rx2) = unbounded_channel();
    let backend2 = Backend::open(
        paths.clone(),
        creds.clone() as Arc<dyn CredentialStore>,
        tx2,
    )
    .expect("reopen backend");

    let snap2 = backend2.snapshot();
    assert_eq!(
        snap2.active_session_id.as_deref(),
        Some(session_id.as_str())
    );
    let current2 = snap2.current.as_ref().expect("restored current session");
    assert_eq!(current2.messages.len(), 2);
    assert!(current2.messages[1].content.contains("第一轮回答"));
    assert_eq!(current2.draft, "未发送的草稿内容");
    assert_eq!(current2.scroll_anchor.as_deref(), Some("321.50"));

    let followup = backend2
        .submit_message("继续追问：请引用上一轮内容".to_string())
        .expect("submit followup");
    assert!(matches!(followup, SubmitOutcomeView::Started { .. }));
    let snap3 = wait_run_succeeded(&backend2, "第二轮回答").await;
    let current3 = snap3.current.as_ref().expect("current after followup");
    assert_eq!(current3.messages.len(), 4);
    assert_eq!(current3.messages[2].role, MessageRole::User);
    assert_eq!(current3.messages[2].content, "继续追问：请引用上一轮内容");
    assert_eq!(current3.messages[3].role, MessageRole::Assistant);
    assert!(current3.messages[3].content.contains("第二轮回答"));
    assert!(
        current3.draft.is_empty(),
        "draft must be cleared after sending"
    );

    assert_eq!(mock.request_count(), 2);
    assert!(
        mock.request_contains_text(1, "第一轮回答"),
        "followup request must carry persisted assistant history"
    );
    assert!(mock.request_contains_text(1, "你好，请介绍一下你自己"));
    assert!(mock.request_contains_text(1, "继续追问：请引用上一轮内容"));

    drop(rx2);
    drop(backend2);
    let store = Store::open(paths.database_path()).expect("open sqlite directly");
    let stored = store
        .list_messages(&session_id)
        .expect("list persisted messages");
    assert_eq!(stored.len(), 4);
    assert!(stored[3].content.contains("第二轮回答"));
    assert_eq!(
        store
            .list_sessions()
            .expect("list sessions")
            .iter()
            .filter(|session| session.id == session_id)
            .count(),
        1
    );
}

// ---------------------------------------------------------------------------
// 2. /new and /resume equivalents are fully offline
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_and_resume_sessions_use_sqlite_without_model_requests() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("alpha 回答：第一段"),
        MockModelResponse::text("beta 回答：第二段"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("alpha-unique 问题".to_string())
        .expect("submit alpha");
    let snap = wait_run_succeeded(&backend, "alpha 回答").await;
    let session_alpha = snap.active_session_id.clone().expect("alpha session");
    assert_eq!(mock.request_count(), 1);

    // `/new` equivalent: create an empty session, no model request.
    let session_beta_info = backend.new_session().expect("new session");
    let session_beta = session_beta_info.id.clone();
    assert_ne!(session_alpha, session_beta);
    let snap = backend.snapshot();
    assert_eq!(
        snap.active_session_id.as_deref(),
        Some(session_beta.as_str())
    );
    assert!(
        snap.current
            .as_ref()
            .expect("beta current")
            .messages
            .is_empty()
    );
    assert_eq!(mock.request_count(), 1, "/new must not hit the model");

    backend
        .submit_message("beta-unique 问题".to_string())
        .expect("submit beta");
    let snap = wait_run_succeeded(&backend, "beta 回答").await;
    assert_eq!(
        snap.active_session_id.as_deref(),
        Some(session_beta.as_str())
    );
    assert_eq!(mock.request_count(), 2);

    backend.new_session().expect("second new session");
    assert_eq!(mock.request_count(), 2, "/new stays offline");

    // `/resume <keyword>` equivalent: SQLite search, no network.
    let alpha_hits = backend
        .search_sessions("alpha-unique")
        .expect("search alpha");
    assert_eq!(alpha_hits.len(), 1);
    assert_eq!(alpha_hits[0].id, session_alpha);
    let beta_hits = backend.search_sessions("beta-unique").expect("search beta");
    assert_eq!(beta_hits.len(), 1);
    assert_eq!(beta_hits[0].id, session_beta);

    backend
        .switch_session(&session_alpha)
        .expect("resume alpha");
    let snap = backend.snapshot();
    assert_eq!(
        snap.active_session_id.as_deref(),
        Some(session_alpha.as_str())
    );
    let current = snap.current.as_ref().expect("alpha current");
    assert_eq!(current.messages.len(), 2);
    assert!(current.messages[0].content.contains("alpha-unique"));
    assert!(current.messages[1].content.contains("alpha 回答"));

    backend.switch_session(&session_beta).expect("resume beta");
    let snap = backend.snapshot();
    let current = snap.current.as_ref().expect("beta current");
    assert_eq!(current.messages.len(), 2);
    assert!(current.messages[0].content.contains("beta-unique"));
    assert!(current.messages[1].content.contains("beta 回答"));
    assert_eq!(mock.request_count(), 2, "/resume must not hit the model");
}

// ---------------------------------------------------------------------------
// 3. Cross-session concurrency: A keeps streaming in background while B chats
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_sessions_stream_independently_without_crosstalk() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("A-answer-background-slow")
            .with_delays(Duration::from_millis(250), Duration::from_millis(120)),
        MockModelResponse::text("B-answer-fast"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("A-question-alpha".to_string())
        .expect("submit A");
    let snap_a = backend.snapshot();
    let session_a = snap_a.active_session_id.clone().expect("session A");
    wait_until(
        Duration::from_secs(5),
        || mock.request_count() >= 1,
        "A request to reach model",
    )
    .await;

    // Switch to a new session B while A streams in the background.
    let session_b = backend.new_session().expect("new session B").id;
    assert_ne!(session_a, session_b);
    let snap_b = backend.snapshot();
    assert_eq!(
        snap_b.active_session_id.as_deref(),
        Some(session_b.as_str())
    );
    assert!(
        snap_b
            .current
            .as_ref()
            .expect("B current")
            .messages
            .is_empty(),
        "background session A must not leak into current session B"
    );

    backend
        .submit_message("B-question-beta".to_string())
        .expect("submit B");
    let snap_b_done = wait_run_succeeded(&backend, "B-answer-fast").await;
    assert_eq!(
        snap_b_done.active_session_id.as_deref(),
        Some(session_b.as_str())
    );
    let current_b = snap_b_done.current.as_ref().expect("B done");
    assert_eq!(current_b.messages.len(), 2);
    assert!(current_b.messages[0].content.contains("B-question-beta"));
    assert!(current_b.messages[1].content.contains("B-answer-fast"));
    assert!(
        current_b
            .messages
            .iter()
            .all(|message| !message.content.contains("A-question")
                && !message.content.contains("A-answer")),
        "B transcript must not contain A content"
    );
    assert_eq!(mock.request_count(), 2);

    // Now resume A and verify its own background completion persisted.
    backend
        .switch_session(&session_a)
        .expect("switch back to A");
    let snap_a_done = wait_run_succeeded(&backend, "A-answer-background-slow").await;
    let current_a = snap_a_done.current.as_ref().expect("A done");
    assert_eq!(current_a.messages.len(), 2);
    assert!(current_a.messages[0].content.contains("A-question-alpha"));
    assert!(
        current_a.messages[1]
            .content
            .contains("A-answer-background-slow")
    );
    assert!(
        current_a
            .messages
            .iter()
            .all(|message| !message.content.contains("B-question")
                && !message.content.contains("B-answer")),
        "A transcript must not contain B content"
    );
}

// ---------------------------------------------------------------------------
// 4. Busy queue: enqueue, edit, delete, auto-dispatch head after completion
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_queue_supports_edit_delete_and_auto_dispatches_next() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("first-slow-answer")
            .with_delays(Duration::from_millis(200), Duration::from_millis(100)),
        MockModelResponse::text("queued-edited-answer"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    let started = backend
        .submit_message("first-running-question".to_string())
        .expect("submit first");
    assert!(matches!(started, SubmitOutcomeView::Started { .. }));
    let snap = backend.snapshot();
    let session_id = snap.active_session_id.clone().expect("active session");
    wait_until(
        Duration::from_secs(5),
        || mock.request_count() >= 1,
        "first request to reach model",
    )
    .await;
    wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.current
            .as_ref()
            .is_some_and(|current| current.active_run.is_some())
    })
    .await;

    let queued_one = backend
        .submit_message("queued-one".to_string())
        .expect("queue first");
    let id_one = match queued_one {
        SubmitOutcomeView::Queued { item_id, .. } => item_id,
        other => panic!("expected queued, got {other:?}"),
    };
    let queued_two = backend
        .submit_message("queued-two".to_string())
        .expect("queue second");
    let id_two = match queued_two {
        SubmitOutcomeView::Queued { item_id, .. } => item_id,
        other => panic!("expected queued, got {other:?}"),
    };

    let snap = backend.snapshot();
    let current = snap.current.as_ref().expect("busy current");
    assert!(current.active_run.is_some());
    assert_eq!(current.queue.len(), 2);
    assert_eq!(current.queue[0].content, "queued-one");
    assert_eq!(current.queue[1].content, "queued-two");
    assert!(!current.queue_paused);

    backend
        .edit_queued(&session_id, &id_one, "queued-one-edited".to_string())
        .expect("edit queued");
    let snap = backend.snapshot();
    let current = snap.current.as_ref().expect("after edit");
    assert_eq!(current.queue.len(), 2);
    assert_eq!(current.queue[0].content, "queued-one-edited");

    backend
        .delete_queued(&session_id, &id_two)
        .expect("delete queued");
    let snap = backend.snapshot();
    let current = snap.current.as_ref().expect("after delete");
    assert_eq!(current.queue.len(), 1);
    assert_eq!(current.queue[0].content, "queued-one-edited");

    // First run finishes, queue head is dispatched automatically.
    let snap = wait_run_succeeded(&backend, "queued-edited-answer").await;
    let current = snap.current.as_ref().expect("after queued dispatch");
    assert!(current.queue.is_empty(), "queue should be drained");
    assert!(!current.queue_paused);
    let user_texts: Vec<&str> = current
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        user_texts,
        vec!["first-running-question", "queued-one-edited"]
    );
    assert!(
        current
            .messages
            .iter()
            .all(|message| !message.content.contains("queued-two")),
        "deleted queue item must not run"
    );
    assert!(
        current
            .messages
            .iter()
            .any(|message| message.content.contains("first-slow-answer"))
    );
    assert_eq!(mock.request_count(), 2);
    assert!(mock.request_contains_text(1, "queued-one-edited"));
    assert!(mock.request_contains_text(1, "first-slow-answer"));
}

// ---------------------------------------------------------------------------
// 5. Truncation/failure pauses queue, retains partial text, resume dispatches
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_run_pauses_queue_and_keeps_partial_content_until_resume() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("partial-truncated-answer-content")
            .with_finish_reason("length")
            .with_delays(Duration::from_millis(180), Duration::from_millis(80)),
        MockModelResponse::text("recovered-after-resume"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("please-generate-long-output".to_string())
        .expect("submit truncating run");
    wait_until(
        Duration::from_secs(5),
        || mock.request_count() >= 1,
        "truncating request to reach model",
    )
    .await;
    let queued = backend
        .submit_message("queued-after-truncation".to_string())
        .expect("queue while running");
    assert!(matches!(queued, SubmitOutcomeView::Queued { .. }));

    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current.as_ref().is_some_and(|current| {
            current.active_run.is_none()
                && current
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Failed)
        })
    })
    .await;
    let current = snap.current.as_ref().expect("failed current");
    assert!(current.queue_paused, "failure/truncation must pause queue");
    assert_eq!(current.queue.len(), 1);
    assert_eq!(current.queue[0].content, "queued-after-truncation");
    assert!(
        current
            .messages
            .iter()
            .any(|message| message.role == MessageRole::Assistant
                && message.content.contains("partial-truncated-answer-content")),
        "partial content must be retained"
    );
    assert!(
        current
            .messages
            .iter()
            .any(|message| message.role == MessageRole::System
                && message.content.contains("本轮输出被截断")),
        "failure/truncation notice must be persisted"
    );
    assert!(current.failure_step.is_some());
    assert!(current.failure_reason.is_some());
    assert!(current.retryable);
    assert_eq!(
        mock.request_count(),
        1,
        "paused queue must not be dispatched"
    );

    backend
        .resume_queue(&session_id_of(&snap))
        .expect("resume queue");
    let snap = wait_run_succeeded(&backend, "recovered-after-resume").await;
    let current = snap.current.as_ref().expect("after resume");
    assert!(current.queue.is_empty());
    assert!(!current.queue_paused);
    assert_eq!(mock.request_count(), 2);
    assert!(mock.request_contains_text(1, "partial-truncated-answer-content"));
    assert!(mock.request_contains_text(1, "queued-after-truncation"));
}

fn session_id_of(snap: &StateSnapshot) -> String {
    snap.active_session_id.clone().expect("active session id")
}

// ---------------------------------------------------------------------------
// 6. Cancel active run retains generated content and pauses queue
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_active_keeps_partial_output_pauses_queue_and_allows_resume() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("partial-cancel-content-abcdef")
            .with_delays(Duration::from_millis(150), Duration::from_millis(120)),
        MockModelResponse::text("after-cancel-queued-answer"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("cancel-me-please".to_string())
        .expect("submit cancellable run");
    let snap = backend.snapshot();
    let session_id = snap.active_session_id.clone().expect("active session");
    wait_until(
        Duration::from_secs(5),
        || mock.request_count() >= 1,
        "cancel request to reach model",
    )
    .await;
    wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.current.as_ref().is_some_and(|current| {
            current.messages.iter().any(|message| {
                message.role == MessageRole::Assistant && !message.content.is_empty()
            })
        })
    })
    .await;
    let queued = backend
        .submit_message("queued-after-cancel".to_string())
        .expect("queue while running");
    assert!(matches!(queued, SubmitOutcomeView::Queued { .. }));

    backend
        .cancel_active(&session_id)
        .expect("cancel active run");
    let snap = backend.snapshot();
    let current = snap.current.as_ref().expect("after cancel");
    assert!(current.active_run.is_none());
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.status),
        Some(RunStatus::Cancelled)
    );
    assert!(current.queue_paused);
    assert_eq!(current.queue.len(), 1);
    let assistant = current
        .messages
        .iter()
        .find(|message| message.role == MessageRole::Assistant)
        .expect("assistant message");
    assert!(
        !assistant.content.is_empty(),
        "partial content must be retained"
    );
    assert!(
        "partial-cancel-content-abcdef".starts_with(&assistant.content),
        "retained content must be the generated prefix, got {:?}",
        assistant.content
    );
    assert!(
        current
            .messages
            .iter()
            .any(|message| message.role == MessageRole::System
                && message.content.contains("已取消本轮")),
        "cancel notice must be persisted"
    );
    assert_eq!(
        mock.request_count(),
        1,
        "paused queue must not auto-dispatch after cancel"
    );

    backend.resume_queue(&session_id).expect("resume queue");
    let snap = wait_run_succeeded(&backend, "after-cancel-queued-answer").await;
    let current = snap.current.as_ref().expect("after resume");
    assert!(current.queue.is_empty());
    assert!(!current.queue_paused);
    assert_eq!(mock.request_count(), 2);
    assert!(mock.request_contains_text(1, "queued-after-cancel"));
}

// ---------------------------------------------------------------------------
// 7. Independent translation: isolated prompt/tools/storage + commit
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn translation_is_isolated_until_explicitly_committed() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("主会话回答：已收到 MAIN-HIST-TOKEN"),
        MockModelResponse::text("独立译文：你好世界"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds: _,
        backend,
        mut rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("主会话历史 MAIN-HIST-TOKEN".to_string())
        .expect("submit main message");
    let snap = wait_run_succeeded(&backend, "主会话回答").await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let before_count = snap.current.as_ref().expect("current").messages.len();
    assert_eq!(before_count, 2);
    assert_eq!(mock.request_count(), 1);

    backend
        .start_translation("Hello world".to_string())
        .expect("start translation");
    let (deltas, ok, cancelled, message, translated) =
        wait_translation_finished(&mut rx, Duration::from_secs(10)).await;
    assert!(ok, "translation should succeed: {message:?}");
    assert!(!cancelled);
    assert!(message.is_none());
    assert!(deltas.contains("独立译文"), "streamed deltas: {deltas:?}");
    assert!(translated.contains("独立译文"));

    assert_eq!(mock.request_count(), 2);
    assert!(
        mock.request_contains_text(1, "Hello world"),
        "translation request must contain the input text"
    );
    assert!(
        !mock.request_contains_text(1, "MAIN-HIST-TOKEN"),
        "translation must not carry main session history"
    );
    assert!(
        !mock.request_contains_text(1, "主会话回答"),
        "translation must not carry main assistant history"
    );
    assert!(
        mock.request_tool_names(1).is_empty(),
        "translation must not expose MCP/model tools, got {:?}",
        mock.request_tool_names(1)
    );

    let snap_after = backend.snapshot();
    let current_after = snap_after
        .current
        .as_ref()
        .expect("current after translate");
    assert_eq!(
        current_after.messages.len(),
        before_count,
        "translation must not write into SQLite before explicit commit"
    );
    assert_eq!(
        snap_after.active_session_id.as_deref(),
        Some(session_id.as_str())
    );

    backend
        .commit_translation("Hello world".to_string(), translated.clone())
        .expect("commit translation");
    let snap_commit = backend.snapshot();
    let current_commit = snap_commit.current.as_ref().expect("after commit");
    assert_eq!(current_commit.messages.len(), before_count + 1);
    let committed = current_commit.messages.last().expect("committed message");
    assert!(
        committed.content.contains("你好世界") || committed.content.contains("Hello world"),
        "committed message content: {}",
        committed.content
    );

    drop(rx);
    drop(backend);
    let store = Store::open(paths.database_path()).expect("open sqlite");
    let stored = store.list_messages(&session_id).expect("list messages");
    assert_eq!(stored.len(), before_count + 1);
}

// ---------------------------------------------------------------------------
// 8. MCP: connect with bearer token, whitelisted web_search, sources, then
//    disconnect and verify plain chat + translation still succeed.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_web_search_attaches_sources_and_disconnect_does_not_break_chat_or_translation() {
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_search_1",
            "magpie__web_search",
            json!({"query": "rust lang", "max_results": 2}),
        )]),
        MockModelResponse::text("根据搜索结果的综合回答"),
        MockModelResponse::text("普通聊天在断开 MCP 后仍然成功"),
        MockModelResponse::text("断开 MCP 后的独立译文"),
    ])
    .await;
    let mcp = MockMcpServer::start().await;
    mcp.set_required_bearer(Some(MCP_TOKEN));

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds,
        backend,
        mut rx,
    } = ctx;
    configure_model(&backend, &model.base_url());

    backend
        .save_mcp_settings(McpSettingsInput {
            enabled: true,
            server_name: "magpie".to_string(),
            endpoint: mcp.base_url(),
            bearer_token: MCP_TOKEN.to_string(),
            clear_token: false,
            allowed_tools: "web_search, web_fetch".to_string(),
        })
        .expect("save mcp settings");

    let saved_config = config_file(&paths);
    assert!(
        !saved_config.contains(MCP_TOKEN),
        "config.toml must never contain the MCP bearer token"
    );
    assert!(saved_config.contains(&mcp_credential_ref("magpie")));
    assert_eq!(
        creds
            .get(&mcp_credential_ref("magpie"))
            .expect("read mcp credential"),
        Some(MCP_TOKEN.to_string())
    );

    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        matches!(snap.mcp.status, McpStateView::Connected { .. })
    })
    .await;
    match &snap.mcp.status {
        McpStateView::Connected {
            tool_count,
            allowed_tools,
            advertised_count,
            missing_whitelist,
        } => {
            assert_eq!(*tool_count, 2);
            assert_eq!(
                allowed_tools,
                &vec!["web_search".to_string(), "web_fetch".to_string()]
            );
            assert!(*advertised_count >= 2);
            assert!(missing_whitelist.is_empty());
        }
        other => panic!("expected connected MCP, got {other:?}"),
    }
    assert!(snap.mcp.has_token);
    assert!(snap.mcp.server_name == "magpie");

    // Refresh / test connected MCP.
    backend.test_mcp_settings(McpSettingsInput {
        enabled: true,
        server_name: "magpie".to_string(),
        endpoint: mcp.base_url(),
        bearer_token: String::new(),
        clear_token: false,
        allowed_tools: "web_search, web_fetch".to_string(),
    });
    let report_event = wait_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, BackendEvent::McpTest(_))
    })
    .await;
    match report_event {
        BackendEvent::McpTest(report) => {
            assert!(report.ok, "refresh should succeed: {}", report.message);
            assert!(matches!(report.state, McpStateView::Connected { .. }));
        }
        _ => unreachable!(),
    }

    let outcome = backend
        .submit_message("帮我联网搜索 rust lang".to_string())
        .expect("submit search chat");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    let snap = wait_run_succeeded(&backend, "根据搜索结果的综合回答").await;
    assert_eq!(model.request_count(), 2, "tool turn + final answer turn");
    assert_eq!(mcp.calls_count("web_search"), 1);
    assert_eq!(mcp.total_calls(), 1);
    let call = &mcp.calls_for("web_search")[0];
    assert_eq!(call.arguments["query"], "rust lang");
    assert_eq!(call.arguments["max_results"], 2);
    assert_eq!(
        call.header("authorization"),
        Some(format!("Bearer {MCP_TOKEN}").as_str())
    );

    let requested_tools = model.request_tool_names(0);
    assert!(requested_tools.contains(&"magpie__web_search".to_string()));
    assert!(requested_tools.contains(&"magpie__web_fetch".to_string()));
    assert!(!requested_tools.iter().any(|name| name.contains("bash")
        || name.contains("hidden_admin")
        || name.contains("echo")));
    assert!(model.request_contains_text(1, "Mock result"));

    let current = snap.current.as_ref().expect("current after tool run");
    let tool_call = current
        .tool_calls
        .iter()
        .find(|record| record.tool_call_id == "call_search_1")
        .expect("tool call record persisted");
    assert_eq!(tool_call.server_name, "magpie");
    assert_eq!(tool_call.tool_name, "web_search");
    assert_eq!(tool_call.phase, ToolPhase::Completed);
    assert!(tool_call.verifiable);
    let answer = current
        .messages
        .iter()
        .find(|message| {
            message.role == MessageRole::Assistant
                && message.content.contains("根据搜索结果的综合回答")
        })
        .expect("final assistant message");
    assert!(!answer.sources.is_empty(), "sources must be attached");
    assert!(
        answer
            .sources
            .iter()
            .any(|source| source.url.starts_with("https://mock.example/")),
        "sources: {:?}",
        answer.sources
    );

    // Drain queued backend events and verify ToolRequested / ToolFinished /
    // SourcesAttached were emitted.
    let mut saw_tool_requested = false;
    let mut saw_tool_finished = false;
    let mut saw_sources = false;
    while let Ok(event) = rx.try_recv() {
        if let BackendEvent::App(app) = event {
            match app.kind {
                metis_core::AppEventKind::ToolRequested {
                    tool_call_id,
                    server_name,
                    tool_name,
                    ..
                } if tool_call_id == "call_search_1" => {
                    assert_eq!(server_name, "magpie");
                    assert_eq!(tool_name, "web_search");
                    saw_tool_requested = true;
                }
                metis_core::AppEventKind::ToolFinished { receipt }
                    if receipt.tool_call_id == "call_search_1" =>
                {
                    assert_eq!(receipt.phase, ToolPhase::Completed);
                    saw_tool_finished = true;
                }
                metis_core::AppEventKind::SourcesAttached { sources } if !sources.is_empty() => {
                    saw_sources = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_tool_requested, "ToolRequested event must be emitted");
    assert!(saw_tool_finished, "ToolFinished event must be emitted");
    assert!(saw_sources, "SourcesAttached event must be emitted");

    // Disconnect / disable MCP; plain chat and translation must keep working.
    backend
        .save_mcp_settings(McpSettingsInput {
            enabled: false,
            server_name: "magpie".to_string(),
            endpoint: mcp.base_url(),
            bearer_token: String::new(),
            clear_token: false,
            allowed_tools: "web_search, web_fetch".to_string(),
        })
        .expect("disable mcp");
    let snap = wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        !matches!(snap.mcp.status, McpStateView::Connected { .. })
    })
    .await;
    assert!(matches!(
        snap.mcp.status,
        McpStateView::Disconnected | McpStateView::NotConfigured
    ));

    backend
        .submit_message("普通聊天问题".to_string())
        .expect("submit plain chat after mcp disabled");
    let snap = wait_run_succeeded(&backend, "普通聊天在断开 MCP 后仍然成功").await;
    assert_eq!(model.request_count(), 3);
    assert!(snap.current.is_some());

    backend
        .start_translation("Translate after disconnect".to_string())
        .expect("start translation after mcp disabled");
    let (_deltas, ok, cancelled, message, translated) =
        wait_translation_finished(&mut rx, Duration::from_secs(10)).await;
    assert!(ok, "translation after disconnect failed: {message:?}");
    assert!(!cancelled);
    assert!(translated.contains("断开 MCP 后的独立译文"));
    assert_eq!(model.request_count(), 4);
    assert!(model.request_tool_names(3).is_empty());
}

// ---------------------------------------------------------------------------
// 9. Connection tests: model (success + 401) and MCP failure reporting
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_connection_test_reports_success_and_structured_auth_error() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("ok"),
        MockModelResponse::text("").with_error(401, "invalid api key"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        mut rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend.test_model_settings(ModelSettingsInput {
        endpoint: mock.base_url(),
        model_name: "mock-model".to_string(),
        api_key: MODEL_KEY.to_string(),
        clear_api_key: false,
    });
    let event = wait_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, BackendEvent::ModelTest(_))
    })
    .await;
    match event {
        BackendEvent::ModelTest(result) => {
            assert!(result.ok, "expected success: {}", result.message);
            assert!(result.kind.is_none());
            assert!(!result.message.contains(MODEL_KEY));
        }
        _ => unreachable!(),
    }

    backend.test_model_settings(ModelSettingsInput {
        endpoint: mock.base_url(),
        model_name: "mock-model".to_string(),
        api_key: String::new(),
        clear_api_key: false,
    });
    let event = wait_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, BackendEvent::ModelTest(_))
    })
    .await;
    match event {
        BackendEvent::ModelTest(result) => {
            assert!(!result.ok);
            assert_eq!(result.kind, Some(ConnectionErrorKind::Auth));
            assert_eq!(result.http_status, Some(401));
            assert!(!result.message.contains(MODEL_KEY));
        }
        _ => unreachable!(),
    }
    assert_eq!(mock.request_count(), 2);
    let bodies = mock.requests();
    assert_eq!(
        bodies[0].body.get("max_tokens").and_then(|v| v.as_u64()),
        Some(1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_connection_test_reports_structured_failure_without_leaking_token() {
    let mcp = MockMcpServer::start().await;
    mcp.set_required_bearer(Some(MCP_TOKEN));

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        mut rx,
    } = ctx;

    // Wrong token -> 401 -> degraded report.
    backend.test_mcp_settings(McpSettingsInput {
        enabled: true,
        server_name: "magpie".to_string(),
        endpoint: mcp.base_url(),
        bearer_token: "wrong-token-value".to_string(),
        clear_token: false,
        allowed_tools: "web_search, web_fetch".to_string(),
    });
    let event = wait_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, BackendEvent::McpTest(_))
    })
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(!report.ok);
            assert!(
                report.message.contains("401") || report.message.to_lowercase().contains("auth"),
                "report: {}",
                report.message
            );
            assert!(!report.message.contains("wrong-token-value"));
        }
        _ => unreachable!(),
    }

    // Correct token on the typed settings -> connected report with tools.
    backend.test_mcp_settings(McpSettingsInput {
        enabled: true,
        server_name: "magpie".to_string(),
        endpoint: mcp.base_url(),
        bearer_token: MCP_TOKEN.to_string(),
        clear_token: false,
        allowed_tools: "web_search, web_fetch".to_string(),
    });
    let event = wait_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(event, BackendEvent::McpTest(_))
    })
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(report.ok, "report: {}", report.message);
            match report.state {
                McpStateView::Connected {
                    tool_count,
                    allowed_tools,
                    ..
                } => {
                    assert_eq!(tool_count, 2);
                    assert!(allowed_tools.contains(&"web_search".to_string()));
                }
                other => panic!("expected connected state, got {other:?}"),
            }
            assert!(!report.message.contains(MCP_TOKEN));
        }
        _ => unreachable!(),
    }
}

// ---------------------------------------------------------------------------
// 10. Clear history physically removes sessions/messages/etc.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_history_removes_all_local_data() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("clear-test-answer")]).await;

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());
    backend
        .submit_message("clear-test-question".to_string())
        .expect("submit");
    let snap = wait_run_succeeded(&backend, "clear-test-answer").await;
    let session_id = snap.active_session_id.clone().expect("session");
    backend
        .save_draft(&session_id, "draft before clear")
        .expect("draft");

    let summary = backend.clear_history().expect("clear history");
    assert!(summary.sessions >= 1);
    assert!(summary.messages >= 2);
    assert!(summary.drafts >= 1);

    let snap = backend.snapshot();
    assert!(snap.sessions.is_empty());
    assert!(snap.active_session_id.is_none());
    assert!(snap.current.is_none());

    drop(backend);
    let store = Store::open(paths.database_path()).expect("open sqlite");
    assert!(store.list_sessions().expect("sessions").is_empty());
    assert!(
        store
            .list_messages(&session_id)
            .expect("messages")
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// 11. Crash recovery: Running -> Unverified, Dispatched -> Unknown, queue paused
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_recovery_marks_unverified_runs_unknown_tools_and_pauses_queue() {
    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    paths.ensure_directories().expect("create dirs");

    let session_id = {
        let store = Store::open(paths.database_path()).expect("open store");
        let session = store.create_session("崩溃会话").expect("create session");
        store
            .append_message(&ChatMessage {
                id: "user-crash-1".to_string(),
                session_id: session.id.clone(),
                role: MessageRole::User,
                content: "崩溃前已提交的问题".to_string(),
                sources: Vec::new(),
                format_version: 1,
                provider_metadata: None,
                created_at: chrono::Utc::now(),
                attachments: Vec::new(),
            })
            .expect("insert user message");
        let run = RunState::new(session.id.clone(), chrono::Utc::now());
        store.upsert_run(&run).expect("insert running run");
        let mut tool_call = ToolCallRecord::from_request(
            session.id.clone(),
            run.id.clone(),
            "call-crash-1",
            "magpie",
            "web_search",
            "{\"query\":\"[redacted]\"}",
            chrono::Utc::now(),
        );
        tool_call.phase = ToolPhase::Dispatched;
        store
            .upsert_tool_call(&tool_call)
            .expect("insert tool call");
        let queued = QueuedMessage {
            id: "queue-crash-1".to_string(),
            session_id: session.id.clone(),
            position: 1,
            content: "崩溃前排队的问题".to_string(),
            created_at: chrono::Utc::now(),
        };
        store
            .insert_queued_message(&queued, false)
            .expect("insert queued message");
        store
            .set_active_session_id(Some(&session.id))
            .expect("set active session");
        session.id
    };

    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, _rx) = unbounded_channel();
    let backend =
        Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx).expect("open backend");

    let snap = backend.snapshot();
    assert_eq!(snap.recovery.unverified_run_ids.len(), 1);
    assert_eq!(
        snap.recovery.unknown_tool_call_ids,
        vec!["call-crash-1".to_string()]
    );
    assert!(snap.recovery.paused_sessions.contains(&session_id));
    assert_eq!(snap.active_session_id.as_deref(), Some(session_id.as_str()));
    let current = snap.current.as_ref().expect("recovered current");
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.status),
        Some(RunStatus::Unverified)
    );
    assert!(current.queue_paused, "recovered queue must be paused");
    assert_eq!(current.queue.len(), 1);
    assert_eq!(current.queue[0].content, "崩溃前排队的问题");
    let tool = current
        .tool_calls
        .iter()
        .find(|record| record.tool_call_id == "call-crash-1")
        .expect("recovered tool call");
    assert_eq!(tool.phase, ToolPhase::Unknown);
    assert!(current.failure_step.is_some());
    assert!(current.retryable);
}

// ---------------------------------------------------------------------------
// 12. Missing model config keeps draft/error handling on the backend boundary
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unconfigured_model_rejects_submit_with_clear_error() {
    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;

    let error = backend
        .submit_message("未配置模型时的问题".to_string())
        .expect_err("must reject unconfigured model");
    assert!(matches!(error, SubmitError::ModelNotConfigured(_)));
    assert!(error.to_string().contains("模型尚未配置"));
    assert!(backend.snapshot().sessions.is_empty());
}

// ---------------------------------------------------------------------------
// 13. Mid-run steering is forwarded to the active agent run
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_mid_run_is_injected_into_next_model_request() {
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_steer_1",
            "magpie__web_search",
            json!({"query": "steer-original"}),
        )]),
        MockModelResponse::text("已按调整要求简洁回答"),
    ])
    .await;
    let mcp = MockMcpServer::start().await;
    mcp.set_behavior(
        "web_search",
        ToolBehavior::DelayNormal(Duration::from_millis(500)),
    );

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &model.base_url());
    backend
        .save_mcp_settings(McpSettingsInput {
            enabled: true,
            server_name: "magpie".to_string(),
            endpoint: mcp.base_url(),
            bearer_token: String::new(),
            clear_token: false,
            allowed_tools: "web_search, web_fetch".to_string(),
        })
        .expect("save mcp settings");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        matches!(snap.mcp.status, McpStateView::Connected { .. })
    })
    .await;

    backend
        .submit_message("帮我联网搜索 steer-original".to_string())
        .expect("submit steerable run");
    let session_id = session_id_of(&backend.snapshot());
    wait_until(
        Duration::from_secs(5),
        || mcp.calls_count("web_search") == 1,
        "web_search call to start",
    )
    .await;

    backend
        .steer(&session_id, "请改为更简洁的回答".to_string())
        .expect("steer active run");

    let snap = wait_run_succeeded(&backend, "已按调整要求简洁回答").await;
    assert_eq!(model.request_count(), 2);
    assert!(
        model.request_contains_text(1, "请改为更简洁的回答"),
        "steer text must appear in the next model request"
    );
    let current = snap.current.as_ref().expect("current after steer");
    assert!(current.messages.iter().any(|message| {
        message.role == MessageRole::System
            && message.content.contains("已调整当前任务")
            && message.content.contains("请改为更简洁的回答")
    }));
}

// ---------------------------------------------------------------------------
// 14. Hard model failure pauses queue and retry_last re-runs the request
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_run_surfaces_step_reason_and_retry_last_recovers() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("").with_error(500, "upstream exploded"),
        MockModelResponse::text("retry-succeeded-answer"),
    ])
    .await;

    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds: _,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("会被上游错误打断的问题".to_string())
        .expect("submit failing run");
    let session_id = session_id_of(&backend.snapshot());
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current.as_ref().is_some_and(|current| {
            current.active_run.is_none()
                && current
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Failed)
        })
    })
    .await;
    let current = snap.current.as_ref().expect("failed current");
    assert!(current.queue_paused, "failed run must pause the queue");
    assert_eq!(
        current.failure_step.as_deref(),
        Some("连接"),
        "HTTP 500 should be classified as a connection-step failure"
    );
    assert!(
        current
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("500") || reason.contains("upstream"))
    );
    assert!(current.retryable);
    assert_eq!(mock.request_count(), 1);

    backend.retry_last(&session_id).expect("retry last request");
    let snap = wait_run_succeeded(&backend, "retry-succeeded-answer").await;
    let current = snap.current.as_ref().expect("after retry");
    assert!(current.queue.is_empty());
    assert!(current.failure_step.is_none());
    assert!(current.failure_reason.is_none());
    assert_eq!(mock.request_count(), 2);
    assert!(mock.request_contains_text(1, "会被上游错误打断的问题"));
    assert!(
        current
            .messages
            .iter()
            .any(|message| message.role == MessageRole::Assistant
                && message.content.contains("retry-succeeded-answer"))
    );
}
