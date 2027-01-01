//! End-to-end tests for one-click regenerate: SQLite atomic truncation,
//! streaming replacement, history isolation, concurrency guard, config guard,
//! restart consistency, and RuntimeBridge error notices.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_core::{AppPaths, ChatMessage, MessageRole, RunStatus, Store};
use metis_desktop::backend::{
    Backend, BackendEvent, ModelSettingsInput, NoticeLevel, StateSnapshot, SubmitOutcomeView,
};
use metis_desktop::credentials::{CredentialStore, MemoryCredentialStore};
use metis_desktop::platform::PlatformEvent;
use metis_desktop::runtime::RuntimeBridge;
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-secret-123";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    backend: Backend,
    _rx: UnboundedReceiver<BackendEvent>,
}

fn open_context() -> Context {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, rx) = unbounded_channel();
    let backend =
        Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx).expect("open backend");
    Context {
        _dir: dir,
        paths,
        backend,
        _rx: rx,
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

fn user_count(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .count()
}

fn assistant_ids(messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .map(|message| message.id.clone())
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Regenerate the trailing assistant answer in place
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regenerate_tail_answer_replaces_old_reply_without_duplicating_user_prompt() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("旧回答-尾轮-OLD"),
        MockModelResponse::text("新回答-尾轮-NEW"),
    ])
    .await;

    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let outcome = ctx
        .backend
        .submit_message("请回答尾轮问题".to_string())
        .expect("submit first message");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));

    let snap = wait_run_succeeded(&ctx.backend, "旧回答-尾轮-OLD").await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let current = snap.current.as_ref().expect("current session");
    let user_id = current.messages[0].id.clone();
    let old_assistant_id = assistant_ids(&current.messages)
        .into_iter()
        .next()
        .expect("assistant message");
    assert_eq!(mock.request_count(), 1);

    let new_run_id = ctx
        .backend
        .regenerate_message(&session_id, &old_assistant_id)
        .expect("regenerate tail answer");
    assert!(!new_run_id.is_empty());
    assert_ne!(old_assistant_id, format!("assistant-{new_run_id}"));

    let snap = wait_run_succeeded(&ctx.backend, "新回答-尾轮-NEW").await;
    let current = snap.current.as_ref().expect("current after regenerate");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(user_count(&current.messages), 1);
    assert_eq!(current.messages[0].id, user_id);
    assert_eq!(current.messages[0].content, "请回答尾轮问题");
    assert_eq!(
        current.messages[1].id,
        format!("assistant-{new_run_id}"),
        "new answer must replace the old assistant row"
    );
    assert!(current.messages[1].content.contains("新回答-尾轮-NEW"));
    assert!(
        !current
            .messages
            .iter()
            .any(|message| message.content.contains("旧回答-尾轮-OLD")),
        "old answer must be removed from the transcript"
    );
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.id.as_str()),
        Some(new_run_id.as_str())
    );

    assert_eq!(mock.request_count(), 2);
    assert!(
        mock.request_contains_text(1, "请回答尾轮问题"),
        "regenerated request must include the original user prompt"
    );
    assert!(
        !mock.request_contains_text(1, "旧回答-尾轮-OLD"),
        "regenerated request must never include the deleted answer"
    );

    let store = Store::open(ctx.paths.database_path()).expect("open store");
    let persisted = store.list_messages(&session_id).expect("list messages");
    assert_eq!(persisted.len(), 2);
    assert_eq!(user_count(&persisted), 1, "user prompt must be stored once");
    assert_eq!(persisted[0].id, user_id);
    assert_eq!(persisted[1].id, format!("assistant-{new_run_id}"));
    assert!(persisted[1].content.contains("新回答-尾轮-NEW"));
    assert!(
        !persisted
            .iter()
            .any(|message| message.content.contains("旧回答-尾轮-OLD"))
    );
}

// ---------------------------------------------------------------------------
// 2. Regenerate an earlier turn in a multi-turn conversation + restart
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regenerate_first_turn_truncates_trailing_turns_and_survives_restart() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("第一轮旧回答-ALPHA"),
        MockModelResponse::text("第二轮旧回答-BETA"),
        MockModelResponse::text("第一轮新回答-GAMMA"),
    ])
    .await;

    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend");
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("第一个问题".to_string())
        .expect("submit first turn");
    let snap = wait_run_succeeded(&backend, "第一轮旧回答-ALPHA").await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let first_turn = snap.current.as_ref().expect("first turn");
    let first_user_id = first_turn.messages[0].id.clone();
    let first_assistant_id = assistant_ids(&first_turn.messages)
        .into_iter()
        .next()
        .expect("first assistant");

    backend
        .submit_message("第二个问题".to_string())
        .expect("submit second turn");
    let snap = wait_snapshot(&backend, Duration::from_secs(15), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur.messages.len() == 4
                && cur.messages.iter().any(|message| {
                    message.role == MessageRole::Assistant
                        && message.content.contains("第二轮旧回答-BETA")
                })
        })
    })
    .await;
    assert_eq!(mock.request_count(), 2);
    let second_turn = snap.current.as_ref().expect("second turn");
    assert_eq!(second_turn.messages.len(), 4);
    assert_eq!(user_count(&second_turn.messages), 2);

    let new_run_id = backend
        .regenerate_message(&session_id, &first_assistant_id)
        .expect("regenerate first turn");
    let snap = wait_run_succeeded(&backend, "第一轮新回答-GAMMA").await;
    let current = snap.current.as_ref().expect("after regenerate");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(user_count(&current.messages), 1);
    assert_eq!(current.messages[0].id, first_user_id);
    assert_eq!(current.messages[0].content, "第一个问题");
    assert_eq!(current.messages[1].id, format!("assistant-{new_run_id}"));
    assert!(current.messages[1].content.contains("第一轮新回答-GAMMA"));
    assert!(
        !current.messages.iter().any(|message| {
            message.content.contains("旧回答")
                || message.content.contains("第二个问题")
                || message.content.contains("第二轮")
        }),
        "trailing turn must be truncated from the transcript"
    );
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.id.as_str()),
        Some(new_run_id.as_str())
    );

    assert_eq!(mock.request_count(), 3);
    assert!(mock.request_contains_text(2, "第一个问题"));
    assert!(!mock.request_contains_text(2, "第一轮旧回答-ALPHA"));
    assert!(!mock.request_contains_text(2, "第二轮旧回答-BETA"));
    assert!(!mock.request_contains_text(2, "第二个问题"));

    let expected_messages = current.messages.clone();
    drop(backend);

    // Durable SQLite state matches the regenerated transcript exactly.
    {
        let store = Store::open(paths.database_path()).expect("open store");
        let persisted = store.list_messages(&session_id).expect("list messages");
        assert_eq!(persisted, expected_messages);
        assert_eq!(user_count(&persisted), 1);
        assert_eq!(store.list_runs(&session_id).unwrap().len(), 1);
    }

    // Reopen a fresh Backend over the same paths: history is restored 1:1.
    let (tx2, _rx2) = unbounded_channel();
    let reopened = Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx2)
        .expect("reopen backend");
    let snap = reopened.snapshot();
    assert_eq!(snap.active_session_id.as_deref(), Some(session_id.as_str()));
    let current = snap.current.as_ref().expect("restored current session");
    assert_eq!(current.messages, expected_messages);
    assert_eq!(user_count(&current.messages), 1);
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.id.as_str()),
        Some(new_run_id.as_str())
    );
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.status),
        Some(RunStatus::Succeeded)
    );
}

// ---------------------------------------------------------------------------
// 3. Regenerate is rejected while the session has an active run
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regenerate_rejected_while_session_is_generating() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("慢回答-KEEP")
            .with_delays(Duration::from_millis(600), Duration::ZERO),
    ])
    .await;

    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let outcome = ctx
        .backend
        .submit_message("正在生成的问题".to_string())
        .expect("submit message");
    let SubmitOutcomeView::Started { session_id, run_id } = outcome else {
        panic!("expected a started run, got {outcome:?}");
    };
    let assistant_id = format!("assistant-{run_id}");

    let error = ctx
        .backend
        .regenerate_message(&session_id, &assistant_id)
        .expect_err("regenerate must be rejected while the session is running");
    assert!(
        error.contains("当前会话正在生成，请先停止后再重做"),
        "unexpected error: {error}"
    );

    // The in-flight run is untouched: same assistant row, same single request.
    let snap = wait_run_succeeded(&ctx.backend, "慢回答-KEEP").await;
    let current = snap.current.as_ref().expect("current after run");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(user_count(&current.messages), 1);
    assert_eq!(current.messages[1].id, assistant_id);
    assert!(current.messages[1].content.contains("慢回答-KEEP"));
    assert_eq!(mock.request_count(), 1);
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.id.as_str()),
        Some(run_id.as_str())
    );
}

// ---------------------------------------------------------------------------
// 4. Regenerate is rejected when the model is not configured / key missing
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn regenerate_rejected_when_model_not_configured_and_keeps_old_messages() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());

    let session_id = {
        let store = Store::open(paths.database_path()).expect("open store");
        let session = store.create_session("已有会话").expect("create session");
        let now = chrono::Utc::now();
        let user = ChatMessage {
            id: "user-seed".to_string(),
            session_id: session.id.clone(),
            role: MessageRole::User,
            content: "旧问题".to_string(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at: now,
            attachments: Vec::new(),
        };
        store.commit_message(&user).expect("commit user");
        let assistant = ChatMessage {
            id: "assistant-seed".to_string(),
            session_id: session.id.clone(),
            role: MessageRole::Assistant,
            content: "旧回答".to_string(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at: now,
            attachments: Vec::new(),
        };
        store.append_message(&assistant).expect("append assistant");
        store
            .set_active_session_id(Some(&session.id))
            .expect("set active session");
        session.id
    };

    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, _rx) = unbounded_channel();
    let backend =
        Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx).expect("open backend");

    let error = backend
        .regenerate_message(&session_id, "assistant-seed")
        .expect_err("unconfigured model must reject regenerate");
    assert!(error.contains("模型尚未配置"), "unexpected error: {error}");

    // Endpoint/model saved but no API key stored: still rejected.
    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: "http://127.0.0.1:9/v1".to_string(),
            model_name: "mock-model".to_string(),
            api_key: String::new(),
            clear_api_key: false,
        })
        .expect("save endpoint without key");
    let error = backend
        .regenerate_message(&session_id, "assistant-seed")
        .expect_err("missing API key must reject regenerate");
    assert!(error.contains("API Key"), "unexpected error: {error}");

    let snap = backend.snapshot();
    let current = snap.current.as_ref().expect("current session");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(current.messages[0].content, "旧问题");
    assert_eq!(current.messages[1].content, "旧回答");
    assert!(current.active_run.is_none());
    assert!(current.latest_run.is_none());

    drop(backend);
    let store = Store::open(paths.database_path()).expect("open store");
    let persisted = store.list_messages(&session_id).expect("list messages");
    assert_eq!(persisted.len(), 2);
    assert_eq!(persisted[0].content, "旧问题");
    assert_eq!(persisted[1].content, "旧回答");
}

// ---------------------------------------------------------------------------
// 5. RuntimeBridge forwards regenerate failures as error notices
// ---------------------------------------------------------------------------

#[test]
fn runtime_bridge_regenerate_surfaces_backend_errors_as_notices() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, mut rx) = unbounded_channel::<PlatformEvent>();
    let bridge = RuntimeBridge::start_at(tx, paths, creds as Arc<dyn CredentialStore>);
    assert!(bridge.is_running());

    assert!(bridge.regenerate("missing-session", "missing-message"));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build test runtime");
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for error notice");
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(PlatformEvent::Backend(BackendEvent::Notice(notice)))) => {
                    assert_eq!(notice.level, NoticeLevel::Error);
                    assert!(
                        notice.message.contains("模型尚未配置")
                            || notice.message.contains("会话不存在"),
                        "unexpected notice: {notice:?}"
                    );
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("platform event channel closed"),
                Err(_) => panic!("timed out waiting for error notice"),
            }
        }
    });
}
