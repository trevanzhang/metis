//! End-to-end tests for inline user prompt editing ("修订提问"): atomic SQLite
//! update + tail truncation, run cleanup, title refresh, attachment and
//! workspace reference reconciliation, busy/config/empty guards, restart
//! consistency, and `RuntimeBridge` result events.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::{MockModelResponse, MockModelServer};
use metis_core::{
    AppPaths, CURRENT_MESSAGE_FORMAT_VERSION, ChatMessage, FileSource, ImageAttachment,
    ImageReference, MessageRole, RunStatus, Store,
};
use metis_desktop::backend::{
    Backend, BackendEvent, ModelSettingsInput, StateSnapshot, SubmitOutcomeView,
};
use metis_desktop::credentials::{CredentialStore, MemoryCredentialStore};
use metis_desktop::platform::PlatformEvent;
use metis_desktop::runtime::{RuntimeBridge, UiEvent};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-secret-123";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    _creds: Arc<MemoryCredentialStore>,
    backend: Backend,
    _rx: UnboundedReceiver<BackendEvent>,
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
        _creds: creds,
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

fn seed_message(
    store: &Store,
    session_id: &str,
    id: &str,
    role: MessageRole,
    content: &str,
    attachments: Vec<ImageAttachment>,
) {
    let message = ChatMessage {
        id: id.to_string(),
        session_id: session_id.to_string(),
        role,
        content: content.to_string(),
        sources: Vec::new(),
        format_version: CURRENT_MESSAGE_FORMAT_VERSION,
        provider_metadata: None,
        created_at: Utc::now(),
        attachments,
    };
    if role == MessageRole::User {
        store.commit_message(&message).expect("commit user message");
    } else {
        store.append_message(&message).expect("append message");
    }
}

// ---------------------------------------------------------------------------
// 1. Tail user message edit & resend
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_tail_user_message_resends_without_duplicate_and_persists() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("旧回答-尾轮-OLD"),
        MockModelResponse::text("新回答-尾轮-NEW"),
    ])
    .await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let outcome = ctx
        .backend
        .submit_message("原始尾轮提问".to_string())
        .expect("submit first message");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    let snap = wait_run_succeeded(&ctx.backend, "旧回答-尾轮-OLD").await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let current = snap.current.as_ref().expect("current session");
    let user_id = current.messages[0].id.clone();
    let old_assistant_id = current.messages[1].id.clone();

    let new_run_id = ctx
        .backend
        .edit_user_message(&session_id, &user_id, "修订后的尾轮提问".to_string(), None)
        .expect("edit user message");
    assert_ne!(new_run_id, "");

    let snap = wait_run_succeeded(&ctx.backend, "新回答-尾轮-NEW").await;
    let current = snap.current.as_ref().expect("after edit");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(user_count(&current.messages), 1);
    assert_eq!(current.messages[0].id, user_id);
    assert_eq!(current.messages[0].content, "修订后的尾轮提问");
    assert_eq!(current.messages[1].id, format!("assistant-{new_run_id}"));
    assert_ne!(current.messages[1].id, old_assistant_id);
    assert!(current.messages[1].content.contains("新回答-尾轮-NEW"));
    assert!(
        !current
            .messages
            .iter()
            .any(|m| m.content.contains("旧回答-尾轮-OLD"))
    );

    assert_eq!(mock.request_count(), 2);
    assert!(mock.request_contains_text(1, "修订后的尾轮提问"));
    assert!(!mock.request_contains_text(1, "原始尾轮提问"));
    assert!(!mock.request_contains_text(1, "旧回答-尾轮-OLD"));

    let store = Store::open(ctx.paths.database_path()).expect("open store");
    let persisted = store.list_messages(&session_id).expect("list messages");
    assert_eq!(persisted.len(), 2);
    assert_eq!(persisted, current.messages);
    assert_eq!(persisted[0].content, "修订后的尾轮提问");
    assert_eq!(store.list_runs(&session_id).unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// 2. Earlier (first) turn edit truncates trailing turns, refreshes auto title,
//    and survives a Backend restart 1:1.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_first_user_message_truncates_turns_refreshes_title_and_survives_restart() {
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
    let current = snap.current.as_ref().expect("first turn");
    assert_eq!(current.title, "第一个问题");
    let first_user_id = current.messages[0].id.clone();

    backend
        .submit_message("第二个问题".to_string())
        .expect("submit second turn");
    let snap = wait_snapshot(&backend, Duration::from_secs(15), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur.messages.len() == 4
                && cur.messages.iter().any(|m| {
                    m.role == MessageRole::Assistant && m.content.contains("第二轮旧回答-BETA")
                })
        })
    })
    .await;
    assert_eq!(snap.current.as_ref().unwrap().messages.len(), 4);
    assert_eq!(mock.request_count(), 2);

    let new_run_id = backend
        .edit_user_message(
            &session_id,
            &first_user_id,
            "修订后的首轮问题".to_string(),
            None,
        )
        .expect("edit first user message");
    let snap = wait_run_succeeded(&backend, "第一轮新回答-GAMMA").await;
    let current = snap.current.as_ref().expect("after edit");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(user_count(&current.messages), 1);
    assert_eq!(current.messages[0].id, first_user_id);
    assert_eq!(current.messages[0].content, "修订后的首轮问题");
    assert_eq!(current.messages[1].id, format!("assistant-{new_run_id}"));
    assert_eq!(current.title, "修订后的首轮问题");
    assert!(current.messages.iter().all(|m| {
        !m.content.contains("ALPHA")
            && !m.content.contains("BETA")
            && !m.content.contains("第二个问题")
    }));

    assert_eq!(mock.request_count(), 3);
    assert!(mock.request_contains_text(2, "修订后的首轮问题"));
    assert!(!mock.request_contains_text(2, "第一个问题"));
    assert!(!mock.request_contains_text(2, "第二个问题"));
    assert!(!mock.request_contains_text(2, "第一轮旧回答-ALPHA"));

    let expected_messages = current.messages.clone();
    let session_summary_title = current.title.clone();
    drop(backend);

    {
        let store = Store::open(paths.database_path()).expect("open store");
        assert_eq!(store.list_messages(&session_id).unwrap(), expected_messages);
        assert_eq!(store.list_runs(&session_id).unwrap().len(), 1);
        let session = store.get_session(&session_id).unwrap().unwrap();
        assert_eq!(session.title, session_summary_title);
    }

    let (tx2, _rx2) = unbounded_channel();
    let reopened = Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx2)
        .expect("reopen backend");
    let snap = reopened.snapshot();
    let restored = snap.current.as_ref().expect("restored session");
    assert_eq!(restored.id, session_id);
    assert_eq!(restored.messages, expected_messages);
    assert_eq!(restored.title, "修订后的首轮问题");
}

// ---------------------------------------------------------------------------
// 3. Busy-session rejection leaves DB and active run untouched.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_rejected_while_session_is_generating() {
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
        panic!("expected started run");
    };
    let snap = wait_snapshot(&ctx.backend, Duration::from_secs(5), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_some() && cur.messages.iter().any(|m| m.role == MessageRole::User)
        })
    })
    .await;
    let user_id = snap.current.as_ref().unwrap().messages[0].id.clone();

    let error = ctx
        .backend
        .edit_user_message(&session_id, &user_id, "不应写入的修订".to_string(), None)
        .expect_err("busy session must reject edit");
    assert!(
        error.contains("当前会话正在生成，请先停止后再修订"),
        "unexpected error: {error}"
    );

    {
        let store = Store::open(ctx.paths.database_path()).expect("open store");
        let persisted = store.list_messages(&session_id).unwrap();
        assert_eq!(persisted.len(), 2);
        assert_eq!(persisted[0].content, "正在生成的问题");
    }

    let snap = wait_run_succeeded(&ctx.backend, "慢回答-KEEP").await;
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.messages.len(), 2);
    assert_eq!(current.messages[0].content, "正在生成的问题");
    assert_eq!(
        current.latest_run.as_ref().map(|run| run.id.as_str()),
        Some(run_id.as_str())
    );
    assert_eq!(mock.request_count(), 1);
}

// ---------------------------------------------------------------------------
// 4. Unconfigured model / missing API key / empty prompt leave DB untouched.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_rejected_for_missing_model_key_or_empty_prompt_without_db_changes() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("不应请求")]).await;
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());

    let (session_id, user_id) = {
        let store = Store::open(paths.database_path()).expect("open store");
        let session = store.create_session("已有会话").expect("create session");
        seed_message(
            &store,
            &session.id,
            "u-keep",
            MessageRole::User,
            "旧问题",
            Vec::new(),
        );
        seed_message(
            &store,
            &session.id,
            "a-keep",
            MessageRole::Assistant,
            "旧回答",
            Vec::new(),
        );
        store
            .set_active_session_id(Some(&session.id))
            .expect("set active session");
        (session.id, "u-keep".to_string())
    };

    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, _rx) = unbounded_channel();
    let backend =
        Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx).expect("open backend");

    let error = backend
        .edit_user_message(&session_id, &user_id, "改后".into(), None)
        .expect_err("unconfigured model must reject");
    assert!(error.contains("模型尚未配置"), "unexpected error: {error}");

    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: mock.base_url(),
            model_name: "mock-model".to_string(),
            api_key: String::new(),
            clear_api_key: false,
        })
        .expect("save endpoint without key");
    let error = backend
        .edit_user_message(&session_id, &user_id, "改后".into(), None)
        .expect_err("missing API key must reject");
    assert!(error.contains("API Key"), "unexpected error: {error}");

    configure_model(&backend, &mock.base_url());
    let error = backend
        .edit_user_message(&session_id, &user_id, "   \n  ".to_string(), None)
        .expect_err("empty prompt must reject");
    assert_eq!(error, "请输入修订后的提示词");

    let error = backend
        .edit_user_message(&session_id, "a-keep", "改助手".into(), None)
        .expect_err("non-user target must reject");
    assert!(
        error.contains("只能修订用户提问"),
        "unexpected error: {error}"
    );

    assert_eq!(mock.request_count(), 0);
    drop(backend);
    let store = Store::open(paths.database_path()).expect("open store");
    let persisted = store.list_messages(&session_id).expect("list messages");
    assert_eq!(persisted.len(), 2);
    assert_eq!(persisted[0].content, "旧问题");
    assert_eq!(persisted[1].content, "旧回答");
}

// ---------------------------------------------------------------------------
// 5. Attachment preservation & workspace reference reconciliation.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_reconciles_workspace_reference_and_preserves_external_attachment() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("附件修订回答-1"),
        MockModelResponse::text("附件修订回答-2"),
    ])
    .await;

    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let root = paths.workspace_dir.clone();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("demo.rs"), "fn demo() {}").unwrap();

    let label = "@demo.rs".to_string();
    let initial_content = format!("请看 {label} 分析");
    let initial_start = initial_content.find(&label).unwrap();
    let workspace_att = ImageAttachment {
        source: Some(FileSource::Workspace {
            root: root.clone(),
            relative: "demo.rs".to_string(),
        }),
        id: "ref-ws-1".to_string(),
        number: 0,
        mime_type: "application/x-metis-reference".to_string(),
        width: 0,
        height: 0,
        bytes: Vec::new(),
        reference: Some(ImageReference {
            start: initial_start,
            end: initial_start + label.len(),
        }),
    };
    let external_att = ImageAttachment {
        source: Some(FileSource::External("spec.md".to_string())),
        id: "ext-1".to_string(),
        number: 0,
        mime_type: "text/plain".to_string(),
        width: 0,
        height: 0,
        bytes: b"EXTERNAL_SNAPSHOT".to_vec(),
        reference: None,
    };

    let session_id = {
        let store = Store::open(paths.database_path()).expect("open store");
        let session = store
            .create_session("附件修订会话")
            .expect("create session");
        seed_message(
            &store,
            &session.id,
            "u-att-1",
            MessageRole::User,
            &initial_content,
            vec![workspace_att.clone(), external_att.clone()],
        );
        seed_message(
            &store,
            &session.id,
            "a-att-1",
            MessageRole::Assistant,
            "初始附件回答",
            Vec::new(),
        );
        store
            .set_active_session_id(Some(&session.id))
            .expect("set active session");
        session.id
    };

    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, _rx) = unbounded_channel();
    let backend =
        Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx).expect("open backend");
    configure_model(&backend, &mock.base_url());
    assert_eq!(
        backend.snapshot().active_session_id.as_deref(),
        Some(session_id.as_str())
    );

    // 1st edit: shift the @ref span; updated_references moves its span.
    let shifted_content = format!("补充修订背景：{label} 重点看边界");
    let shifted_start = shifted_content.find(&label).unwrap();
    let mut refs = HashMap::new();
    refs.insert(
        "ref-ws-1".to_string(),
        ImageReference {
            start: shifted_start,
            end: shifted_start + label.len(),
        },
    );
    backend
        .edit_user_message(&session_id, "u-att-1", shifted_content.clone(), Some(refs))
        .expect("edit with shifted workspace reference");
    let snap = wait_run_succeeded(&backend, "附件修订回答-1").await;
    let messages = &snap.current.as_ref().unwrap().messages;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].content, shifted_content);
    assert_eq!(messages[0].attachments.len(), 2);
    let kept_ws = messages[0]
        .attachments
        .iter()
        .find(|att| att.id == "ref-ws-1")
        .expect("workspace reference kept");
    let expected_span = ImageReference {
        start: shifted_start,
        end: shifted_start + label.len(),
    };
    assert_eq!(kept_ws.reference, Some(expected_span));
    assert!(
        messages[0]
            .attachments
            .iter()
            .any(|att| att.id == "ext-1" && att.bytes == b"EXTERNAL_SNAPSHOT".to_vec())
    );
    assert_eq!(mock.request_count(), 1);
    assert!(mock.request_contains_text(0, "EXTERNAL_SNAPSHOT"));
    assert!(mock.request_contains_text(0, "补充修订背景"));

    // 2nd edit: remove @demo.rs from text -> workspace ref dropped, external kept.
    let no_ref_content = "去掉引用后的纯文本修订".to_string();
    backend
        .edit_user_message(
            &session_id,
            "u-att-1",
            no_ref_content.clone(),
            Some(HashMap::new()),
        )
        .expect("edit removing workspace reference");
    let snap = wait_run_succeeded(&backend, "附件修订回答-2").await;
    let messages = &snap.current.as_ref().unwrap().messages;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].content, no_ref_content);
    assert_eq!(messages[0].attachments.len(), 1);
    assert_eq!(messages[0].attachments[0].id, "ext-1");
    assert_eq!(mock.request_count(), 2);
}

// ---------------------------------------------------------------------------
// 6. RuntimeBridge emits UiEvent::EditUserMessage for error and success paths.
// ---------------------------------------------------------------------------

#[test]
fn runtime_bridge_edit_user_message_emits_event_for_error_and_success() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, mut rx) = unbounded_channel::<PlatformEvent>();
    let mut bridge = RuntimeBridge::start_at(tx, paths, creds as Arc<dyn CredentialStore>);
    assert!(bridge.is_running());

    assert!(bridge.edit_user_message(
        41,
        "missing-session",
        "missing-message",
        "修订".to_string(),
        HashMap::new(),
    ));

    // Seed a real session + model config through the backend handle and run a
    // real mock-free edit failure (model not configured) first, then configure
    // a loopback mock server for the success path using a tokio runtime.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build test runtime");
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for error UiEvent");
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(PlatformEvent::Ui(UiEvent::EditUserMessage {
                    request_id: 41,
                    result,
                    ..
                }))) => {
                    assert!(result.is_err(), "expected error result, got {result:?}");
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("platform event channel closed"),
                Err(_) => panic!("timed out waiting for error UiEvent"),
            }
        }

        let mock = MockModelServer::start(vec![
            MockModelResponse::text("桥接旧回答"),
            MockModelResponse::text("桥接修订新回答"),
        ])
        .await;
        let backend = bridge.backend().expect("bridge backend").clone();
        configure_model(&backend, &mock.base_url());
        backend
            .submit_message("桥接原始问题".to_string())
            .expect("submit via backend");
        wait_run_succeeded(&backend, "桥接旧回答").await;
        let session_id = backend
            .snapshot()
            .active_session_id
            .expect("active session");
        let user_id = Store::open(backend_paths_db(&bridge))
            .map(|s| s.list_messages(&session_id).unwrap()[0].id.clone())
            .unwrap();

        assert!(bridge.edit_user_message(
            42,
            session_id.clone(),
            user_id.clone(),
            "桥接修订后的提问".to_string(),
            HashMap::new(),
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for success UiEvent"
            );
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(PlatformEvent::Ui(UiEvent::EditUserMessage {
                    request_id: 42,
                    session_id: got_session,
                    message_id: got_message,
                    result,
                }))) => {
                    assert_eq!(got_session, session_id);
                    assert_eq!(got_message, user_id);
                    assert!(result.is_ok(), "expected ok result, got {result:?}");
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("platform event channel closed"),
                Err(_) => panic!("timed out waiting for success UiEvent"),
            }
        }
        wait_run_succeeded(&backend, "桥接修订新回答").await;
    });

    bridge.shutdown();
}

fn backend_paths_db(bridge: &RuntimeBridge) -> std::path::PathBuf {
    bridge.backend().expect("backend").paths().database_path()
}
