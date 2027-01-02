//! End-to-end integration tests for the Metis desktop Phase 2 backend
//! pipeline: local loopback mock OpenAI SSE server + local mock MCP HTTP server
//! + in-memory credential store + temporary `METIS_HOME` SQLite database.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockMcpServer, MockModelResponse, MockModelServer, MockToolCall, ToolBehavior};
use metis_agent::ConnectionErrorKind;
use metis_core::{
    AppPaths, ChatMessage, ConfigStore, MessageRole, QueuedMessage, RunState, RunStatus, Store,
    ToolCallRecord, ToolPhase,
};
use metis_desktop::backend::{
    Backend, BackendEvent, McpSettingsInput, McpStateView, ModelSettingsInput, StateSnapshot,
    SubmitError, SubmitOutcomeView, TranslationEvent,
};
use metis_desktop::credentials::{
    CredentialStore, MODEL_CREDENTIAL_REF, MemoryCredentialStore, mcp_credential_ref,
};
use metis_desktop::platform::PlatformEvent;
use metis_desktop::runtime::{RuntimeBridge, UiEvent};
use metis_desktop::state::{
    SkillMenuItem, SkillSourceKind, SlashMenuEntry, parse_skill_invocation, slash_menu_entries,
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
    metis_core::ConfigStore::from_paths(&paths)
        .save(&metis_core::AppConfig::default())
        .unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_magpie_is_opt_in_and_discovery_grants_no_tools() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), Arc::new(MemoryCredentialStore::new()), tx).unwrap();
    let snap = backend.snapshot();
    assert!(!snap.model.configured && snap.model.selectable.is_empty());
    assert_eq!(snap.model.providers[0].name, "Magpie");
    assert!(!snap.model.providers[0].has_api_key);
    assert_eq!(snap.model.providers[1].name, "OpenCode Go");
    assert_eq!(snap.model.providers[1].models, ["deepseek-v4.1-flash"]);
    assert!(!snap.model.providers[1].has_api_key);
    assert_eq!(snap.mcp_servers.len(), 1);
    assert!(!snap.mcp.enabled && !snap.mcp.has_token);
    assert_eq!(snap.mcp.status, McpStateView::Disconnected);

    let mock = MockMcpServer::start().await;
    mock.set_catalog(&["echo"]);
    backend
        .save_mcp_server(
            Some("magpie".into()),
            McpSettingsInput {
                server_name: "magpie".into(),
                endpoint: mock.base_url(),
                enabled: false,
                ..Default::default()
            },
        )
        .unwrap();
    backend.set_mcp_enabled("magpie".into(), true).unwrap();
    wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        matches!(&snap.mcp.status, McpStateView::Connected { advertised_count: 1, allowed_tools, .. } if allowed_tools.is_empty())
    }).await;
    backend.delete_mcp_server("magpie".into()).unwrap();
    backend.delete_model_provider("magpie").unwrap();
    assert!(!backend.snapshot().model.configured);
    backend.delete_model_provider("opencode-go").unwrap();
    let saved = ConfigStore::from_paths(&paths).load_or_init().unwrap();
    assert!(saved.model_providers.is_empty() && saved.mcp_servers.is_empty());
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
            ..McpSettingsInput::default()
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
        ..McpSettingsInput::default()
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
            ..McpSettingsInput::default()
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
        ..McpSettingsInput::default()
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
        ..McpSettingsInput::default()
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
            ..McpSettingsInput::default()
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

// ---------------------------------------------------------------------------
// 15. Multi-server MCP: two real mock servers coexist, dispatch same-name
//     tools to the owning server, and isolate credentials / search hints.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_multi_servers_coexist_dispatch_same_name_tools_and_isolate_credentials() {
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_dual_alpha",
            "alpha__echo",
            json!({"value": "from-alpha"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_dual_beta",
            "beta__echo",
            json!({"value": "from-beta"}),
        )]),
        MockModelResponse::text("双服务工具派发完成"),
    ])
    .await;
    let alpha = MockMcpServer::start().await;
    let beta = MockMcpServer::start().await;
    alpha.set_catalog(&["echo", "web_search"]);
    beta.set_catalog(&["echo"]);
    alpha.set_required_bearer(Some("token-alpha"));
    beta.set_required_bearer(Some("token-beta"));

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds,
        backend,
        rx: _rx,
    } = ctx;
    configure_model(&backend, &model.base_url());

    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "alpha".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "token-alpha".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save alpha");
    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "beta".to_string(),
                endpoint: beta.base_url(),
                bearer_token: "token-beta".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save beta");

    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;
    assert_eq!(snap.mcp.server_name, "alpha");
    assert!(snap.mcp.has_token);
    assert!(snap.mcp_servers.iter().all(|view| view.has_token));
    for view in &snap.mcp_servers {
        assert_eq!(view.allowed_tools, vec!["echo".to_string()]);
    }
    assert_eq!(
        creds
            .get(&mcp_credential_ref("alpha"))
            .expect("read alpha credential")
            .as_deref(),
        Some("token-alpha")
    );
    assert_eq!(
        creds
            .get(&mcp_credential_ref("beta"))
            .expect("read beta credential")
            .as_deref(),
        Some("token-beta")
    );
    let saved_config = config_file(&paths);
    assert!(!saved_config.contains("token-alpha"));
    assert!(!saved_config.contains("token-beta"));
    assert!(saved_config.contains(&mcp_credential_ref("alpha")));
    assert!(saved_config.contains(&mcp_credential_ref("beta")));

    backend
        .submit_message("同时调用两个服务的 echo".to_string())
        .expect("submit dual mcp run");
    wait_run_succeeded(&backend, "双服务工具派发完成").await;
    assert_eq!(model.request_count(), 3);

    let first_tools = model.request_tool_names(0);
    assert!(first_tools.contains(&"alpha__echo".to_string()));
    assert!(first_tools.contains(&"beta__echo".to_string()));
    assert!(
        !first_tools
            .iter()
            .any(|name| name == &"alpha__web_search".to_string()),
        "unlisted alpha tool must not be advertised: {first_tools:?}"
    );
    assert!(
        !model.request_contains_text(0, "MCP 联网搜索工具已连接"),
        "echo-only servers must not claim a connected search tool"
    );
    assert!(
        model.request_contains_text(0, "未连接专用 MCP 联网搜索工具"),
        "search hint should be based on actually authorized search tools"
    );

    assert_eq!(alpha.calls_count("echo"), 1);
    assert_eq!(beta.calls_count("echo"), 1);
    assert_eq!(alpha.calls_count("web_search"), 0);
    assert_eq!(beta.calls_count("web_search"), 0);
    assert_eq!(alpha.calls_for("echo")[0].arguments["value"], "from-alpha");
    assert_eq!(beta.calls_for("echo")[0].arguments["value"], "from-beta");
    assert_eq!(
        alpha.calls_for("echo")[0].header("authorization"),
        Some("Bearer token-alpha")
    );
    assert_eq!(
        beta.calls_for("echo")[0].header("authorization"),
        Some("Bearer token-beta")
    );
}

// ---------------------------------------------------------------------------
// 16. Toggling/deleting one server keeps other connections untouched; backend
//     restart restores every saved server.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_server_toggle_delete_and_restart_isolate_other_servers() {
    let model = MockModelServer::start(vec![
        MockModelResponse::text("disabled-run-answer"),
        MockModelResponse::text("deleted-run-answer"),
    ])
    .await;
    let alpha = MockMcpServer::start().await;
    let beta = MockMcpServer::start().await;
    alpha.set_catalog(&["echo"]);
    beta.set_catalog(&["echo"]);
    alpha.set_required_bearer(Some("token-alpha"));
    beta.set_required_bearer(Some("token-beta"));

    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    ConfigStore::from_paths(&paths)
        .save(&metis_core::AppConfig::default())
        .unwrap();
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend");
    configure_model(&backend, &model.base_url());

    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "alpha".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "token-alpha".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save alpha");
    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "beta".to_string(),
                endpoint: beta.base_url(),
                bearer_token: "token-beta".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save beta");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;
    let beta_requests_before = beta.request_count();

    backend
        .set_mcp_enabled("alpha".to_string(), false)
        .expect("disable alpha");
    wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.mcp_servers.len() == 2
            && snap.mcp_servers.iter().any(|view| {
                view.server_name == "alpha"
                    && !view.enabled
                    && matches!(view.status, McpStateView::Disconnected)
            })
            && snap.mcp_servers.iter().any(|view| {
                view.server_name == "beta" && matches!(view.status, McpStateView::Connected { .. })
            })
    })
    .await;
    assert_eq!(
        beta.request_count(),
        beta_requests_before,
        "disabling alpha must not reconnect beta"
    );

    backend
        .submit_message("禁用 alpha 后继续聊天".to_string())
        .expect("submit after disable");
    wait_run_succeeded(&backend, "disabled-run-answer").await;
    let tools_after_disable = model.request_tool_names(0);
    assert!(tools_after_disable.contains(&"beta__echo".to_string()));
    assert!(!tools_after_disable.contains(&"alpha__echo".to_string()));
    assert_eq!(beta.request_count(), beta_requests_before);

    backend
        .set_mcp_enabled("alpha".to_string(), true)
        .expect("re-enable alpha");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;
    assert_eq!(
        beta.request_count(),
        beta_requests_before,
        "re-enabling alpha must not reconnect beta"
    );

    // Restart: a fresh backend on the same config/credentials reconnects all
    // saved servers independently.
    drop(backend);
    let (tx2, _rx2) = unbounded_channel();
    let backend = Backend::open(
        paths.clone(),
        creds.clone() as Arc<dyn CredentialStore>,
        tx2,
    )
    .expect("reopen backend");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;
    assert!(beta.request_count() > beta_requests_before);
    let beta_before_delete = beta.request_count();

    backend
        .delete_mcp_server("alpha".to_string())
        .expect("delete alpha");
    let snap = wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.mcp_servers.len() == 1
            && snap.mcp_servers[0].server_name == "beta"
            && matches!(snap.mcp_servers[0].status, McpStateView::Connected { .. })
    })
    .await;
    assert_eq!(snap.mcp.server_name, "beta");
    assert_eq!(
        beta.request_count(),
        beta_before_delete,
        "deleting alpha must not reconnect beta"
    );
    assert!(
        creds
            .get(&mcp_credential_ref("alpha"))
            .expect("read alpha credential")
            .is_none()
    );
    assert_eq!(
        creds
            .get(&mcp_credential_ref("beta"))
            .expect("read beta credential")
            .as_deref(),
        Some("token-beta")
    );
    let saved_config = config_file(&paths);
    assert!(!saved_config.contains("token-beta"));
    assert!(!saved_config.contains("name = \"alpha\""));
    assert!(saved_config.contains("name = \"beta\""));

    backend
        .submit_message("删除 alpha 后继续聊天".to_string())
        .expect("submit after delete");
    wait_run_succeeded(&backend, "deleted-run-answer").await;
    let tools_after_delete = model.request_tool_names(1);
    assert!(tools_after_delete.contains(&"beta__echo".to_string()));
    assert!(!tools_after_delete.contains(&"alpha__echo".to_string()));
}

// ---------------------------------------------------------------------------
// 17. Credential isolation: reuse only for the same original server and same
//     endpoint; unsaved test drafts never mutate online config; empty
//     whitelist still returns discovered tools; duplicate/dangerous names are
//     rejected without touching config or credentials.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_credential_reuse_guards_drafts_and_name_validation() {
    let alpha = MockMcpServer::start().await;
    let beta = MockMcpServer::start().await;
    alpha.set_required_bearer(Some("token-alpha"));
    beta.set_required_bearer(Some("token-beta"));

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds,
        backend,
        mut rx,
    } = ctx;

    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "alpha".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "token-alpha".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save alpha");
    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "beta".to_string(),
                endpoint: beta.base_url(),
                bearer_token: "token-beta".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save beta");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;
    let saved_config_before = config_file(&paths);

    // 1. New-server draft pointing at alpha without a typed token must NOT
    //    reuse alpha's stored credential.
    backend.test_mcp_server(
        7,
        None,
        McpSettingsInput {
            enabled: true,
            server_name: "gamma".to_string(),
            endpoint: alpha.base_url(),
            bearer_token: String::new(),
            clear_token: false,
            allowed_tools: String::new(),
            ..McpSettingsInput::default()
        },
    );
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 7),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(!report.ok, "new draft must not borrow alpha token");
            assert!(report.catalog.is_empty());
            assert_eq!(report.server_name, "gamma");
        }
        _ => unreachable!(),
    }
    assert_eq!(
        config_file(&paths),
        saved_config_before,
        "testing an unsaved draft must not mutate config.toml"
    );

    // 2. Editing alpha draft with same original + same endpoint reuses alpha's
    //    token; an empty whitelist still discovers the full catalog, but the
    //    online saved configuration stays untouched.
    backend.test_mcp_server(
        8,
        Some("alpha".to_string()),
        McpSettingsInput {
            enabled: true,
            server_name: "alpha".to_string(),
            endpoint: alpha.base_url(),
            bearer_token: String::new(),
            clear_token: false,
            allowed_tools: String::new(),
            ..McpSettingsInput::default()
        },
    );
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 8),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(
                report.ok,
                "empty whitelist on a healthy connection must discover: {}",
                report.message
            );
            let (_, description) = report
                .catalog
                .iter()
                .find(|(tool, _)| tool == "web_search")
                .expect("catalog must include discovered web_search");
            assert_eq!(description, "Mock MCP tool web_search");
            assert!(report.catalog.iter().any(|(tool, _)| tool == "echo"));
            assert_eq!(report.server_name, "alpha");
        }
        _ => unreachable!(),
    }
    let snap = backend.snapshot();
    let alpha_view = snap
        .mcp_servers
        .iter()
        .find(|view| view.server_name == "alpha")
        .expect("alpha view");
    assert_eq!(alpha_view.allowed_tools, vec!["echo".to_string()]);
    assert!(alpha_view.has_token);
    assert!(matches!(alpha_view.status, McpStateView::Connected { .. }));
    assert_eq!(snap.mcp_servers.len(), 2);
    assert_eq!(config_file(&paths), saved_config_before);

    // 3. Same original but a changed endpoint must NOT reuse alpha's token.
    backend.test_mcp_server(
        9,
        Some("alpha".to_string()),
        McpSettingsInput {
            enabled: true,
            server_name: "alpha".to_string(),
            endpoint: beta.base_url(),
            bearer_token: String::new(),
            clear_token: false,
            allowed_tools: String::new(),
            ..McpSettingsInput::default()
        },
    );
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 9),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(!report.ok, "changed endpoint must not reuse alpha token");
            assert!(report.catalog.is_empty());
        }
        _ => unreachable!(),
    }

    // 4. New draft with a typed token works in isolation and never stores it.
    backend.test_mcp_server(
        10,
        None,
        McpSettingsInput {
            enabled: true,
            server_name: "gamma".to_string(),
            endpoint: alpha.base_url(),
            bearer_token: "token-alpha".to_string(),
            clear_token: false,
            allowed_tools: String::new(),
            ..McpSettingsInput::default()
        },
    );
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 10),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(
                report.ok,
                "typed draft token should connect: {}",
                report.message
            );
            assert!(report.catalog.iter().any(|(tool, _)| tool == "echo"));
        }
        _ => unreachable!(),
    }
    assert!(
        creds
            .get(&mcp_credential_ref("gamma"))
            .expect("read gamma credential")
            .is_none(),
        "test drafts must never persist credentials"
    );
    assert_eq!(config_file(&paths), saved_config_before);

    // 5. Renaming through save reuses the token for same original + endpoint
    //    and cleans up the old credential ref.
    backend
        .save_mcp_server(
            Some("alpha".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "alpha-renamed".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: String::new(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("rename alpha");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap.mcp_servers.iter().any(|view| {
                view.server_name == "alpha-renamed"
                    && matches!(view.status, McpStateView::Connected { .. })
            })
    })
    .await;
    assert!(
        creds
            .get(&mcp_credential_ref("alpha"))
            .expect("read old alpha credential")
            .is_none(),
        "old credential ref must not leak after rename"
    );
    assert_eq!(
        creds
            .get(&mcp_credential_ref("alpha-renamed"))
            .expect("read renamed credential")
            .as_deref(),
        Some("token-alpha")
    );
    assert_eq!(
        creds
            .get(&mcp_credential_ref("beta"))
            .expect("read beta credential")
            .as_deref(),
        Some("token-beta")
    );

    // 6. Saving an edit to a changed endpoint drops the old token instead of
    //    reusing it, and does not disturb beta.
    backend
        .save_mcp_server(
            Some("alpha-renamed".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "alpha-renamed".to_string(),
                endpoint: beta.base_url(),
                bearer_token: String::new(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save changed endpoint");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.iter().any(|view| {
            view.server_name == "alpha-renamed"
                && !view.has_token
                && matches!(view.status, McpStateView::Degraded { .. })
        }) && snap.mcp_servers.iter().any(|view| {
            view.server_name == "beta" && matches!(view.status, McpStateView::Connected { .. })
        })
    })
    .await;
    let renamed_view = snap
        .mcp_servers
        .iter()
        .find(|view| view.server_name == "alpha-renamed")
        .expect("renamed view");
    assert!(!renamed_view.has_token);
    assert_eq!(renamed_view.endpoint, beta.base_url());
    assert!(
        creds
            .get(&mcp_credential_ref("alpha-renamed"))
            .expect("read changed credential")
            .is_none()
    );
    assert_eq!(
        creds
            .get(&mcp_credential_ref("beta"))
            .expect("read beta credential")
            .as_deref(),
        Some("token-beta")
    );

    // 7. input.clear_token clears the stored token on save (same endpoint).
    backend
        .save_mcp_server(
            Some("alpha-renamed".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "alpha-renamed".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "token-alpha".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("restore alpha token");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.iter().any(|view| {
            view.server_name == "alpha-renamed"
                && view.has_token
                && matches!(view.status, McpStateView::Connected { .. })
        })
    })
    .await;
    backend
        .save_mcp_server(
            Some("alpha-renamed".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "alpha-renamed".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: String::new(),
                clear_token: true,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("clear alpha token via save");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers
            .iter()
            .any(|view| view.server_name == "alpha-renamed" && !view.has_token)
    })
    .await;
    assert!(
        creds
            .get(&mcp_credential_ref("alpha-renamed"))
            .expect("read cleared credential")
            .is_none()
    );

    // 8. Duplicate (case-insensitive) and dangerous names are rejected without
    //    modifying config or touching another server's credential.
    let config_before_reject = config_file(&paths);
    for (name, reason) in [
        ("beta", "duplicate lowercase"),
        ("BETA", "duplicate uppercase"),
        ("bad name", "whitespace"),
        ("builtin", "reserved builtin"),
        ("a__b", "double underscore"),
        ("bad/name", "path separator"),
        ("../escape", "path traversal"),
    ] {
        let result = backend.save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: name.to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "token-evil".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        );
        assert!(result.is_err(), "name {name:?} ({reason}) must be rejected");
    }
    let rename_to_existing = backend.save_mcp_server(
        Some("alpha-renamed".to_string()),
        McpSettingsInput {
            enabled: true,
            server_name: "beta".to_string(),
            endpoint: alpha.base_url(),
            bearer_token: "token-evil".to_string(),
            clear_token: false,
            allowed_tools: "echo".to_string(),
            ..McpSettingsInput::default()
        },
    );
    assert!(
        rename_to_existing.is_err(),
        "renaming onto an existing server name must fail"
    );
    assert_eq!(config_file(&paths), config_before_reject);
    assert_eq!(
        creds
            .get(&mcp_credential_ref("beta"))
            .expect("read beta credential")
            .as_deref(),
        Some("token-beta")
    );
    let snap = backend.snapshot();
    assert_eq!(snap.mcp_servers.len(), 2);
    assert!(
        snap.mcp_servers
            .iter()
            .any(|view| view.server_name == "beta")
    );
    assert!(
        snap.mcp_servers
            .iter()
            .any(|view| view.server_name == "alpha-renamed")
    );
}

// ---------------------------------------------------------------------------
// 18. Shared credential refs are never deleted while another server still
//     references them.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_shared_credential_ref_is_kept_until_last_reference_is_deleted() {
    let alpha = MockMcpServer::start().await;
    let beta = MockMcpServer::start().await;
    alpha.set_catalog(&["echo"]);
    beta.set_catalog(&["echo"]);
    alpha.set_required_bearer(Some("shared-secret"));
    beta.set_required_bearer(Some("shared-secret"));

    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    std::fs::create_dir_all(paths.home_dir.as_path()).expect("create metis home");
    let shared_ref = "metis/mcp/shared/token";
    let config = format!(
        r#"schema_version = 1

[[mcp_servers]]
name = "alpha"
endpoint = "{}"
credential_ref = "{}"
allowed_tools = ["echo"]
enabled = true

[[mcp_servers]]
name = "beta"
endpoint = "{}"
credential_ref = "{}"
allowed_tools = ["echo"]
enabled = true
"#,
        alpha.base_url(),
        shared_ref,
        beta.base_url(),
        shared_ref
    );
    std::fs::write(paths.config_path(), config).expect("write shared-ref config");
    let creds = Arc::new(MemoryCredentialStore::new());
    creds
        .seed(shared_ref, "shared-secret")
        .expect("seed shared credential");
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend with shared ref");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;

    backend
        .delete_mcp_server("alpha".to_string())
        .expect("delete alpha");
    wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.mcp_servers.len() == 1 && snap.mcp_servers[0].server_name == "beta"
    })
    .await;
    assert_eq!(
        creds
            .get(shared_ref)
            .expect("read shared credential")
            .as_deref(),
        Some("shared-secret"),
        "shared credential ref must survive while beta still references it"
    );

    backend
        .delete_mcp_server("beta".to_string())
        .expect("delete beta");
    wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.mcp_servers.is_empty()
    })
    .await;
    assert!(
        creds
            .get(shared_ref)
            .expect("read shared credential")
            .is_none(),
        "shared credential ref should be removed once no server references it"
    );
}

// ---------------------------------------------------------------------------
// 19. Testing an unchanged saved server must reconnect it after a failed
//     startup or failed refresh, and refresh failures must replace stale
//     Connected snapshots.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_saved_server_test_reconnects_after_failed_start_and_clears_stale_state() {
    let alpha = MockMcpServer::start().await;
    alpha.set_catalog(&["echo"]);
    alpha.set_required_bearer(Some("token-alpha"));
    alpha.set_status_override(Some(500));

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds,
        backend,
        mut rx,
    } = ctx;
    backend
        .save_mcp_server(
            None,
            McpSettingsInput {
                enabled: true,
                server_name: "alpha".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "token-alpha".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save alpha");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.iter().any(|view| {
            view.server_name == "alpha" && matches!(view.status, McpStateView::Degraded { .. })
        })
    })
    .await;
    let config_after_save = config_file(&paths);

    // The server becomes available without any config change; testing the
    // unchanged saved config must reconnect the failed live service.
    alpha.set_status_override(None);
    let saved_input = || McpSettingsInput {
        enabled: true,
        server_name: "alpha".to_string(),
        endpoint: alpha.base_url(),
        bearer_token: String::new(),
        clear_token: false,
        allowed_tools: "echo".to_string(),
        ..McpSettingsInput::default()
    };
    backend.test_mcp_server(101, Some("alpha".to_string()), saved_input());
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 101),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(
                report.ok,
                "reconnect after failed start: {}",
                report.message
            );
            assert!(matches!(report.state, McpStateView::Connected { .. }));
            assert!(report.catalog.iter().any(|(tool, _)| tool == "echo"));
        }
        _ => unreachable!(),
    }
    let snap = backend.snapshot();
    assert!(matches!(
        snap.mcp_servers[0].status,
        McpStateView::Connected { .. }
    ));

    // Once connected, a failed refresh/reconnect must not leave the old
    // Connected snapshot behind.
    alpha.set_status_override(Some(500));
    backend.test_mcp_server(102, Some("alpha".to_string()), saved_input());
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 102),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(!report.ok);
            assert!(matches!(report.state, McpStateView::Degraded { .. }));
        }
        _ => unreachable!(),
    }
    let snap = backend.snapshot();
    assert!(
        matches!(snap.mcp_servers[0].status, McpStateView::Degraded { .. }),
        "stale Connected state survived refresh failure: {:?}",
        snap.mcp_servers[0].status
    );

    // And a later test can recover again.
    alpha.set_status_override(None);
    backend.test_mcp_server(103, Some("alpha".to_string()), saved_input());
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 103),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(
                report.ok,
                "recovery after failed refresh: {}",
                report.message
            );
        }
        _ => unreachable!(),
    }
    assert!(matches!(
        backend.snapshot().mcp_servers[0].status,
        McpStateView::Connected { .. }
    ));
    assert_eq!(config_file(&paths), config_after_save);
    assert_eq!(
        creds
            .get(&mcp_credential_ref("alpha"))
            .expect("read alpha credential")
            .as_deref(),
        Some("token-alpha")
    );
}

// ---------------------------------------------------------------------------
// 20. Empty or partially stale whitelists still publish the discovered
//     catalog to settings; report text uses counts instead of tool lists.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_partial_whitelist_report_returns_catalog_with_counts_only() {
    let alpha = MockMcpServer::start().await;
    alpha.set_catalog(&["echo", "web_search", "web_fetch"]);

    let ctx = open_context();
    let Context {
        _dir,
        paths,
        creds: _,
        backend,
        mut rx,
    } = ctx;
    let input = || McpSettingsInput {
        enabled: true,
        server_name: "alpha".to_string(),
        endpoint: alpha.base_url(),
        bearer_token: String::new(),
        clear_token: false,
        allowed_tools: "echo, ghost_tool".to_string(),
        ..McpSettingsInput::default()
    };
    backend
        .save_mcp_server(None, input())
        .expect("save partial whitelist");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.iter().any(|view| {
            view.server_name == "alpha" && matches!(view.status, McpStateView::Degraded { .. })
        })
    })
    .await;
    let saved_config = config_file(&paths);

    backend.test_mcp_server(201, Some("alpha".to_string()), input());
    let event = wait_event(
        &mut rx,
        Duration::from_secs(10),
        |event| matches!(event, BackendEvent::McpTest(report) if report.request_id == 201),
    )
    .await;
    match event {
        BackendEvent::McpTest(report) => {
            assert!(
                report.ok,
                "partial whitelist must still give settings the catalog: {}",
                report.message
            );
            assert!(report.catalog.iter().any(|(tool, _)| tool == "echo"));
            assert!(report.catalog.iter().any(|(tool, _)| tool == "web_search"));
            assert!(report.catalog.iter().any(|(tool, _)| tool == "web_fetch"));
            match &report.state {
                McpStateView::Degraded {
                    reason,
                    missing_whitelist,
                    ..
                } => {
                    assert_eq!(missing_whitelist, &vec!["ghost_tool".to_string()]);
                    assert!(
                        !reason.contains("ghost_tool"),
                        "degraded reason should count missing tools: {reason}"
                    );
                }
                other => panic!("expected degraded state, got {other:?}"),
            }
            assert!(report.message.contains("1 个白名单工具缺失"));
            assert!(!report.message.contains("ghost_tool"));
            assert!(!report.message.contains("web_search"));
            assert!(!report.message.contains("web_fetch"));
        }
        _ => unreachable!(),
    }
    assert_eq!(config_file(&paths), saved_config);
    let snap = backend.snapshot();
    match &snap.mcp_servers[0].status {
        McpStateView::Degraded { reason, .. } => {
            assert!(!reason.contains("ghost_tool"));
        }
        other => panic!("expected degraded snapshot state, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 21. Unrelated same-named credentials are never probed, overwritten or
//     deleted when adding/deleting servers without a credential config.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_servers_without_credentials_leave_unrelated_secrets_untouched() {
    let mock = MockMcpServer::start().await;
    mock.set_catalog(&["echo"]);
    let ctx = open_context();
    let Context {
        _dir,
        paths: _,
        creds,
        backend,
        rx: _rx,
    } = ctx;
    let orphan_ref = mcp_credential_ref("orphan");
    let ghost_ref = mcp_credential_ref("ghost");
    creds
        .seed(&orphan_ref, "keep-orphan-secret")
        .expect("seed orphan secret");
    creds
        .seed(&ghost_ref, "keep-ghost-secret")
        .expect("seed ghost secret");

    for (name, reference, secret) in [
        ("orphan", &orphan_ref, "keep-orphan-secret"),
        ("ghost", &ghost_ref, "keep-ghost-secret"),
    ] {
        backend
            .save_mcp_server(
                None,
                McpSettingsInput {
                    enabled: true,
                    server_name: name.to_string(),
                    endpoint: mock.base_url(),
                    bearer_token: String::new(),
                    clear_token: false,
                    allowed_tools: "echo".to_string(),
                    ..McpSettingsInput::default()
                },
            )
            .expect("save credential-less server");
        wait_snapshot(&backend, Duration::from_secs(10), |snap| {
            snap.mcp_servers.iter().any(|view| {
                view.server_name == name
                    && !view.has_token
                    && matches!(view.status, McpStateView::Connected { .. })
            })
        })
        .await;
        assert_eq!(
            creds
                .get(reference)
                .expect("read unrelated secret")
                .as_deref(),
            Some(secret),
            "saving a server without a token must not touch an unrelated credential"
        );
        backend
            .delete_mcp_server(name.to_string())
            .expect("delete credential-less server");
        assert_eq!(
            creds
                .get(reference)
                .expect("read unrelated secret")
                .as_deref(),
            Some(secret),
            "deleting a credential-less server must not delete a same-named unrelated credential"
        );
    }
}

// ---------------------------------------------------------------------------
// 22. A shared credential ref is never overwritten by editing one server.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_shared_credential_is_not_overwritten_by_one_server_edit() {
    let alpha = MockMcpServer::start().await;
    let beta = MockMcpServer::start().await;
    alpha.set_catalog(&["echo"]);
    beta.set_catalog(&["echo"]);
    alpha.set_required_bearer(Some("shared-secret"));
    beta.set_required_bearer(Some("shared-secret"));

    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    std::fs::create_dir_all(paths.home_dir.as_path()).expect("create metis home");
    let shared_ref = "metis/mcp/shared/token";
    let config = format!(
        r#"schema_version = 1

[[mcp_servers]]
name = "alpha"
endpoint = "{}"
credential_ref = "{}"
allowed_tools = ["echo"]
enabled = true

[[mcp_servers]]
name = "beta"
endpoint = "{}"
credential_ref = "{}"
allowed_tools = ["echo"]
enabled = true
"#,
        alpha.base_url(),
        shared_ref,
        beta.base_url(),
        shared_ref
    );
    std::fs::write(paths.config_path(), config).expect("write shared-ref config");
    let creds = Arc::new(MemoryCredentialStore::new());
    creds
        .seed(shared_ref, "shared-secret")
        .expect("seed shared credential");
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend with shared ref");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 2
            && snap
                .mcp_servers
                .iter()
                .all(|view| matches!(view.status, McpStateView::Connected { .. }))
    })
    .await;
    let beta_requests = beta.request_count();

    // Editing beta with an empty token on the same endpoint keeps its old
    // shared reference untouched.
    backend
        .save_mcp_server(
            Some("beta".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "beta".to_string(),
                endpoint: beta.base_url(),
                bearer_token: String::new(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save beta with empty token");
    assert_eq!(
        creds
            .get(shared_ref)
            .expect("read shared credential")
            .as_deref(),
        Some("shared-secret")
    );
    assert!(
        config_file(&paths).matches(shared_ref).count() >= 2,
        "beta must keep the shared credential ref"
    );
    assert_eq!(beta.request_count(), beta_requests);

    // Typing a new token for alpha must not overwrite the shared secret;
    // alpha gets its own target and beta keeps working.
    backend
        .save_mcp_server(
            Some("alpha".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "alpha".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: "new-alpha-token".to_string(),
                clear_token: false,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("save alpha with new token");
    assert_eq!(
        creds
            .get(shared_ref)
            .expect("read shared credential")
            .as_deref(),
        Some("shared-secret"),
        "shared credential must never be overwritten"
    );
    assert_eq!(
        creds
            .get(&mcp_credential_ref("alpha"))
            .expect("read new alpha credential")
            .as_deref(),
        Some("new-alpha-token")
    );
    assert_eq!(beta.request_count(), beta_requests);
    let snap = backend.snapshot();
    let beta_view = snap
        .mcp_servers
        .iter()
        .find(|view| view.server_name == "beta")
        .expect("beta view");
    assert!(matches!(beta_view.status, McpStateView::Connected { .. }));
    assert!(config_file(&paths).contains(shared_ref));

    // Clearing alpha's newly allocated token removes only alpha's target.
    backend
        .save_mcp_server(
            Some("alpha".to_string()),
            McpSettingsInput {
                enabled: true,
                server_name: "alpha".to_string(),
                endpoint: alpha.base_url(),
                bearer_token: String::new(),
                clear_token: true,
                allowed_tools: "echo".to_string(),
                ..McpSettingsInput::default()
            },
        )
        .expect("clear alpha token");
    assert!(
        creds
            .get(&mcp_credential_ref("alpha"))
            .expect("read alpha credential")
            .is_none()
    );
    assert_eq!(
        creds
            .get(shared_ref)
            .expect("read shared credential")
            .as_deref(),
        Some("shared-secret")
    );
    assert!(matches!(
        backend
            .snapshot()
            .mcp_servers
            .iter()
            .find(|view| view.server_name == "beta")
            .expect("beta view")
            .status,
        McpStateView::Connected { .. }
    ));
}

// ---------------------------------------------------------------------------
// 23. Legacy/existing config conflicts (case-insensitive duplicates, reserved
//     names) are refused execution while ordinary servers keep working.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_existing_config_conflicts_are_refused_while_ordinary_server_runs() {
    let model = MockModelServer::start(vec![MockModelResponse::text("conflict-safe-answer")]).await;
    let mock = MockMcpServer::start().await;
    mock.set_catalog(&["echo"]);

    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    std::fs::create_dir_all(paths.home_dir.as_path()).expect("create metis home");
    let config = format!(
        r#"schema_version = 1

[[mcp_servers]]
name = "alpha"
endpoint = "{}"
allowed_tools = ["echo"]
enabled = true

[[mcp_servers]]
name = "ALPHA"
endpoint = "{}"
allowed_tools = ["echo"]
enabled = true

[[mcp_servers]]
name = "builtin"
endpoint = "{}"
allowed_tools = ["echo"]
enabled = true

[[mcp_servers]]
name = "good"
endpoint = "{}"
allowed_tools = ["echo"]
enabled = true
"#,
        mock.base_url(),
        mock.base_url(),
        mock.base_url(),
        mock.base_url()
    );
    std::fs::write(paths.config_path(), config).expect("write conflict config");
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend with conflicting config");
    configure_model(&backend, &model.base_url());
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.len() == 4
            && snap.mcp_servers.iter().any(|view| {
                view.server_name == "good" && matches!(view.status, McpStateView::Connected { .. })
            })
    })
    .await;
    for conflict in ["alpha", "ALPHA", "builtin"] {
        let view = snap
            .mcp_servers
            .iter()
            .find(|view| view.server_name == conflict)
            .expect("conflict view");
        assert!(
            !matches!(view.status, McpStateView::Connected { .. }),
            "conflicting server {conflict} must not connect: {:?}",
            view.status
        );
        match &view.status {
            McpStateView::Degraded { reason, .. } => {
                assert!(
                    reason.contains("拒绝") || reason.contains("无效"),
                    "conflict reason should explain refusal: {reason}"
                );
            }
            other => panic!("conflicting server {conflict} status: {other:?}"),
        }
    }

    backend
        .submit_message("只有普通服务可用".to_string())
        .expect("submit after conflict config");
    wait_run_succeeded(&backend, "conflict-safe-answer").await;
    let tools = model.request_tool_names(0);
    assert!(tools.contains(&"good__echo".to_string()));
    assert!(!tools.contains(&"alpha__echo".to_string()));
    assert!(!tools.contains(&"builtin__echo".to_string()));
    assert!(!tools.contains(&"ALPHA__echo".to_string()));
    assert!(tools.contains(&"builtin__read_file".to_string()));
}

// ---------------------------------------------------------------------------
// Memory & skills settings: blacklist lifecycle, snapshot metadata, cache stamps
// ---------------------------------------------------------------------------

fn open_isolated_skills_backend() -> (
    TempDir,
    AppPaths,
    PathBuf,
    Backend,
    UnboundedReceiver<BackendEvent>,
) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let home = dir.path().join("metis-home");
    let shared_dir = dir.path().join("agents-skills");
    std::fs::create_dir_all(&home).expect("create metis home");
    std::fs::create_dir_all(&shared_dir).expect("create shared skills dir");
    let paths = AppPaths::from_home(&home);
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, rx) = unbounded_channel();
    let backend = Backend::open_with_shared_skills_dir(
        paths.clone(),
        Some(shared_dir.clone()),
        creds as Arc<dyn CredentialStore>,
        tx,
    )
    .expect("open backend with isolated shared skills dir");
    (dir, paths, shared_dir, backend, rx)
}

fn write_phase2_skill(root: &Path, dir_name: &str, frontmatter_extra: &str) -> PathBuf {
    let skill_dir = root.join(dir_name);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    let skill_file = skill_dir.join("SKILL.md");
    std::fs::write(
        &skill_file,
        format!(
            "---\nname: {dir_name}\ndescription: Phase2 skill {dir_name}\n{frontmatter_extra}---\n# {dir_name} body\n"
        ),
    )
    .expect("write SKILL.md");
    skill_file
}

fn slash_skill_names(input: &str, skills: &[SkillMenuItem]) -> Vec<String> {
    slash_menu_entries(input, &[], skills)
        .into_iter()
        .filter_map(|entry| match entry {
            SlashMenuEntry::Skill(item) => Some(item.name),
            _ => None,
        })
        .collect()
}

fn skill_item<'a>(skills: &'a [SkillMenuItem], name: &str) -> &'a SkillMenuItem {
    skills
        .iter()
        .find(|skill| skill.name == name)
        .unwrap_or_else(|| panic!("skill {name} missing from snapshot: {skills:?}"))
}

fn collect_content_strings(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::String(text) => {
            out.push_str(text);
            out.push('\n');
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_content_strings(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for value in map.values() {
                collect_content_strings(value, out);
            }
        }
        _ => {}
    }
}

fn available_skills_section(mock: &MockModelServer, index: usize) -> String {
    let body = mock.request_body(index);
    let mut system_text = String::new();
    if let Some(messages) = body.get("messages").and_then(|value| value.as_array()) {
        for msg in messages
            .iter()
            .filter(|msg| msg.get("role").and_then(|role| role.as_str()) == Some("system"))
        {
            if let Some(content) = msg.get("content") {
                collect_content_strings(content, &mut system_text);
            }
        }
    }
    let start = system_text
        .find("<available_skills>")
        .unwrap_or_else(|| panic!("missing <available_skills> in system prompt: {system_text}"));
    let end = system_text[start..]
        .find("</available_skills>")
        .map(|offset| start + offset + "</available_skills>".len())
        .unwrap_or_else(|| panic!("missing </available_skills> in system prompt: {system_text}"));
    system_text[start..end].to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_blacklist_lifecycle_persists_and_filters_menu_and_prompt() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("禁用期回答"),
        MockModelResponse::text("恢复后回答"),
    ])
    .await;
    let (_dir, paths, shared_dir, backend, rx) = open_isolated_skills_backend();

    let home_skill_file = write_phase2_skill(&paths.skills_dir(), "home-toggle", "");
    let shared_skill_file = write_phase2_skill(&shared_dir, "shared-toggle", "");

    let initial = backend.snapshot().memory_skills;
    let home_item = skill_item(&initial.skills, "home-toggle");
    assert_eq!(home_item.source, SkillSourceKind::MetisHome);
    assert_eq!(home_item.skill_file, home_skill_file.display().to_string());
    assert!(home_item.enabled);
    let shared_item = skill_item(&initial.skills, "shared-toggle");
    assert_eq!(shared_item.source, SkillSourceKind::SharedAgents);
    assert_eq!(
        shared_item.skill_file,
        shared_skill_file.display().to_string()
    );
    assert!(shared_item.enabled);
    assert!(slash_skill_names("/", &initial.skills).contains(&"home-toggle".to_string()));
    assert!(slash_skill_names("/skills ", &initial.skills).contains(&"shared-toggle".to_string()));

    // Disable both skills through the backend API.
    backend
        .set_skill_enabled("home-toggle".to_string(), false)
        .expect("disable home-toggle");
    backend
        .set_skill_enabled("shared-toggle".to_string(), false)
        .expect("disable shared-toggle");

    let persisted = ConfigStore::from_paths(&paths).load().expect("load config");
    assert_eq!(persisted.disabled_skills.len(), 2);
    assert!(persisted.is_skill_disabled("home-toggle"));
    assert!(persisted.is_skill_disabled("shared-toggle"));
    let raw_config = config_file(&paths);
    assert!(raw_config.contains("disabled_skills"), "{raw_config}");
    assert!(raw_config.contains("home-toggle") && raw_config.contains("shared-toggle"));

    let disabled_view = backend.snapshot().memory_skills;
    assert!(!skill_item(&disabled_view.skills, "home-toggle").enabled);
    assert!(!skill_item(&disabled_view.skills, "shared-toggle").enabled);
    assert!(
        skill_item(&disabled_view.skills, "create-skill").enabled,
        "unrelated skills must stay enabled"
    );
    let root_menu = slash_skill_names("/", &disabled_view.skills);
    assert!(
        !root_menu.contains(&"home-toggle".to_string()),
        "{root_menu:?}"
    );
    let public_menu = slash_skill_names("/skills ", &disabled_view.skills);
    assert!(
        !public_menu.contains(&"shared-toggle".to_string()),
        "{public_menu:?}"
    );
    assert!(
        parse_skill_invocation("/home-toggle 执行", &disabled_view.skills).is_none(),
        "disabled home skill must not parse as invocation"
    );
    assert!(
        parse_skill_invocation("/shared-toggle 执行", &disabled_view.skills).is_none(),
        "disabled shared skill must not parse as invocation"
    );

    // Fresh Backend on the same AppPaths must reload disabled_skills from config.toml.
    drop(rx);
    drop(backend);
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx2, _rx2) = unbounded_channel();
    let backend2 = Backend::open_with_shared_skills_dir(
        paths.clone(),
        Some(shared_dir.clone()),
        creds as Arc<dyn CredentialStore>,
        tx2,
    )
    .expect("reopen backend on same AppPaths");

    let reopened_skills = backend2.snapshot().memory_skills.skills;
    assert!(!skill_item(&reopened_skills, "home-toggle").enabled);
    assert!(!skill_item(&reopened_skills, "shared-toggle").enabled);

    configure_model(&backend2, &mock.base_url());
    backend2
        .submit_message("禁用期提问".to_string())
        .expect("submit while disabled");
    wait_run_succeeded(&backend2, "禁用期回答").await;
    assert_eq!(mock.request_count(), 1);
    let disabled_section = available_skills_section(&mock, 0);
    assert!(
        !disabled_section.contains("- home-toggle (metis):"),
        "disabled home skill leaked into prompt: {disabled_section}"
    );
    assert!(
        !disabled_section.contains("- shared-toggle (shared):"),
        "disabled shared skill leaked into prompt: {disabled_section}"
    );
    assert!(
        disabled_section.contains("- create-skill (metis):"),
        "enabled skill missing from prompt: {disabled_section}"
    );

    // Re-enable and verify config cleanup plus full restoration.
    backend2
        .set_skill_enabled("home-toggle".to_string(), true)
        .expect("re-enable home-toggle");
    backend2
        .set_skill_enabled("shared-toggle".to_string(), true)
        .expect("re-enable shared-toggle");
    let reloaded = ConfigStore::from_paths(&paths)
        .load()
        .expect("reload config");
    assert!(reloaded.disabled_skills.is_empty());
    assert!(!config_file(&paths).contains("home-toggle"));

    let restored_skills = backend2.snapshot().memory_skills.skills;
    assert!(skill_item(&restored_skills, "home-toggle").enabled);
    assert!(skill_item(&restored_skills, "shared-toggle").enabled);
    assert!(slash_skill_names("/", &restored_skills).contains(&"home-toggle".to_string()));
    assert!(slash_skill_names("/skills ", &restored_skills).contains(&"shared-toggle".to_string()));
    assert!(parse_skill_invocation("/home-toggle 执行", &restored_skills).is_some());
    assert!(parse_skill_invocation("/shared-toggle 执行", &restored_skills).is_some());

    backend2
        .submit_message("恢复后提问".to_string())
        .expect("submit after re-enable");
    wait_run_succeeded(&backend2, "恢复后回答").await;
    assert_eq!(mock.request_count(), 2);
    let restored_section = available_skills_section(&mock, 1);
    assert!(
        restored_section.contains("- home-toggle (metis):"),
        "re-enabled home skill missing from prompt: {restored_section}"
    );
    assert!(
        restored_section.contains("- shared-toggle (shared):"),
        "re-enabled shared skill missing from prompt: {restored_section}"
    );
}

static SHARED_SKILLS_ENV_LOCK: Mutex<()> = Mutex::new(());

struct SharedSkillsEnvScope {
    previous: Option<std::ffi::OsString>,
}

impl SharedSkillsEnvScope {
    fn set(value: &Path) -> Self {
        let previous = std::env::var_os("METIS_SHARED_SKILLS_DIR");
        unsafe { std::env::set_var("METIS_SHARED_SKILLS_DIR", value) };
        Self { previous }
    }
}

impl Drop for SharedSkillsEnvScope {
    fn drop(&mut self) {
        unsafe {
            match self.previous.take() {
                Some(value) => std::env::set_var("METIS_SHARED_SKILLS_DIR", value),
                None => std::env::remove_var("METIS_SHARED_SKILLS_DIR"),
            }
        }
    }
}

fn wait_for_bridge_toggle(
    rx: &mut UnboundedReceiver<PlatformEvent>,
    expected_name: &str,
    expected_enabled: bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match rx.try_recv() {
            Ok(PlatformEvent::Ui(UiEvent::SkillToggle {
                name,
                enabled,
                result,
            })) if name == expected_name && enabled == expected_enabled => {
                result.expect("RuntimeBridge::set_skill_enabled reported error");
                return;
            }
            Ok(_) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                panic!("platform event channel closed before SkillToggle event");
            }
        }
    }
    panic!("timed out waiting for SkillToggle({expected_name}, {expected_enabled})");
}

#[test]
fn runtime_bridge_set_skill_enabled_persists_with_isolated_shared_dir() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let home = dir.path().join("metis-home");
    let shared_dir = dir.path().join("agents-skills");
    std::fs::create_dir_all(&home).expect("create metis home");
    std::fs::create_dir_all(&shared_dir).expect("create shared dir");
    let paths = AppPaths::from_home(&home);

    write_phase2_skill(&paths.skills_dir(), "bridge-home", "");
    write_phase2_skill(&shared_dir, "bridge-shared", "");

    // RuntimeBridge::start_at opens Backend via AppPaths::resolve_shared_skills_dir();
    // scope METIS_SHARED_SKILLS_DIR to that synchronous open and restore it right away.
    let (mut bridge, mut platform_rx) = {
        let _lock = SHARED_SKILLS_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _env = SharedSkillsEnvScope::set(&shared_dir);
        let (tx, rx) = unbounded_channel::<PlatformEvent>();
        let bridge =
            RuntimeBridge::start_at(tx, paths.clone(), Arc::new(MemoryCredentialStore::new()));
        (bridge, rx)
    };
    assert!(
        bridge.is_running(),
        "bridge failed: {:?}",
        bridge.startup_error()
    );
    let backend = bridge.backend().expect("bridge backend").clone();

    let initial = backend.snapshot().memory_skills;
    assert_eq!(
        initial.shared_skills_dir.as_deref(),
        Some(shared_dir.display().to_string().as_str()),
        "RuntimeBridge backend must use isolated METIS_SHARED_SKILLS_DIR"
    );
    let shared_item = skill_item(&initial.skills, "bridge-shared");
    assert_eq!(shared_item.source, SkillSourceKind::SharedAgents);
    assert!(shared_item.enabled);

    bridge
        .set_skill_enabled("bridge-shared".to_string(), false)
        .expect("enqueue bridge disable");
    wait_for_bridge_toggle(&mut platform_rx, "bridge-shared", false);

    assert!(
        ConfigStore::from_paths(&paths)
            .load()
            .expect("load config")
            .is_skill_disabled("bridge-shared")
    );
    assert!(config_file(&paths).contains("bridge-shared"));
    let disabled = backend.snapshot().memory_skills;
    assert!(!skill_item(&disabled.skills, "bridge-shared").enabled);
    assert!(skill_item(&disabled.skills, "bridge-home").enabled);
    assert!(
        !slash_skill_names("/skills ", &disabled.skills).contains(&"bridge-shared".to_string())
    );
    assert!(parse_skill_invocation("/bridge-shared run", &disabled.skills).is_none());

    bridge
        .set_skill_enabled("bridge-shared".to_string(), true)
        .expect("enqueue bridge re-enable");
    wait_for_bridge_toggle(&mut platform_rx, "bridge-shared", true);

    assert!(
        ConfigStore::from_paths(&paths)
            .load()
            .expect("load config")
            .disabled_skills
            .is_empty()
    );
    let restored = backend.snapshot().memory_skills;
    assert!(skill_item(&restored.skills, "bridge-shared").enabled);
    assert!(slash_skill_names("/skills ", &restored.skills).contains(&"bridge-shared".to_string()));
    assert!(parse_skill_invocation("/bridge-shared run", &restored.skills).is_some());

    bridge.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_skills_snapshot_metadata_and_journal_cache_invalidation() {
    let (_dir, paths, _shared_dir, backend, _rx) = open_isolated_skills_backend();

    let soul_body = "# Soul\n\n- 直接回答\n- 术语保留英文";
    std::fs::write(paths.soul_path(), format!("{soul_body}\n")).expect("write SOUL.md");
    std::fs::create_dir_all(paths.memory_dir()).expect("create memory dir");
    std::fs::write(paths.memory_dir().join("beta-topic.md"), "# Beta\n").expect("write topic");
    std::fs::write(paths.memory_dir().join("alpha-topic.md"), "# Alpha\n").expect("write topic");
    std::fs::write(paths.memory_dir().join("ignored.txt"), "not markdown\n").expect("write txt");

    write_phase2_skill(
        &paths.skills_dir(),
        "rich-skill",
        "version: \"3.1.4\"\nallowed-tools: \"read_file, shell\"\n",
    );
    let rich_dir = paths.skills_dir().join("rich-skill");
    for sub in ["references", "templates", "scripts"] {
        std::fs::create_dir_all(rich_dir.join(sub)).expect("create skill asset subdir");
    }
    write_phase2_skill(&paths.skills_dir(), "plain-skill", "");

    // Populate the memory/skills cache before adding journal files.
    let before = backend.snapshot().memory_skills;
    assert_eq!(before.soul_content.as_deref(), Some(soul_body));
    assert_eq!(before.soul_line_count, soul_body.lines().count());
    assert!(before.has_soul);
    assert_eq!(before.soul_path, paths.soul_path().display().to_string());
    assert_eq!(before.topic_files, vec!["alpha-topic.md", "beta-topic.md"]);
    assert_eq!(
        before.memory_journal_dir,
        paths.memory_journal_dir().display().to_string()
    );
    assert!(
        before.journal_files.is_empty(),
        "{:?}",
        before.journal_files
    );

    let rich = skill_item(&before.skills, "rich-skill");
    assert_eq!(rich.version.as_deref(), Some("3.1.4"));
    assert_eq!(rich.allowed_tools.as_deref(), Some("read_file, shell"));
    assert!(rich.has_references && rich.has_templates && rich.has_scripts);
    assert_eq!(rich.skill_dir, rich_dir.display().to_string());
    assert_eq!(
        rich.skill_file,
        rich_dir.join("SKILL.md").display().to_string()
    );

    let plain = skill_item(&before.skills, "plain-skill");
    assert_eq!(plain.version, None);
    assert_eq!(plain.allowed_tools, None);
    assert!(!plain.has_references && !plain.has_templates && !plain.has_scripts);

    // Creating a monthly journal must invalidate the cached view without an
    // explicit refresh call (journal dir mtime stamp changes).
    std::thread::sleep(Duration::from_millis(30));
    std::fs::create_dir_all(paths.memory_journal_dir()).expect("create journal dir");
    std::fs::write(paths.memory_journal_dir().join("2027-01.md"), "# 2027-01\n")
        .expect("write journal");
    let with_journal = backend.snapshot().memory_skills;
    assert_eq!(with_journal.journal_files, vec!["2027-01.md".to_string()]);
    assert_eq!(
        with_journal.memory_journal_dir,
        paths.memory_journal_dir().display().to_string()
    );

    std::thread::sleep(Duration::from_millis(30));
    std::fs::write(paths.memory_journal_dir().join("2026-12.md"), "# 2026-12\n")
        .expect("write older journal");
    let with_two_journals = backend.snapshot().memory_skills;
    assert_eq!(
        with_two_journals.journal_files,
        vec!["2027-01.md".to_string(), "2026-12.md".to_string()]
    );
}
