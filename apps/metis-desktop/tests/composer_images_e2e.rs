//! End-to-end multimodal regressions against the local loopback mock model
//! server: real `image_url` data URLs, numbered `#图片N` legends, non-contiguous
//! references after deleting the second image, attachment-only sends,
//! persistence/restart recovery, busy-run rejection and failed-run draft
//! recovery. These exercise the actual HTTP payload produced by the backend;
//! they are mock-server assertions, not real vision-model results.

mod common;

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_agent::adapter::encode_base64;
use metis_core::{
    AppConfig, AppPaths, CURRENT_MESSAGE_FORMAT_VERSION, ChatMessage, ConfigStore, ImageAttachment,
    ImageReference, MessageRole, ModelConfig, RunStatus, Store,
};
use metis_desktop::backend::{
    Backend, BackendEvent, ModelSettingsInput, StateSnapshot, SubmitError, SubmitOutcomeView,
};
use metis_desktop::credentials::{CredentialStore, MODEL_CREDENTIAL_REF, MemoryCredentialStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-secret-123";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    creds: Arc<MemoryCredentialStore>,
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
        creds,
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

fn open_context_with_image_input(base_url: &str, image_input: Option<bool>) -> Context {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let config = AppConfig {
        model: ModelConfig {
            endpoint: base_url.to_string(),
            model_name: "mock-model".to_string(),
            credential_ref: Some(MODEL_CREDENTIAL_REF.to_string()),
            image_input,
        },
        ..AppConfig::default()
    };
    ConfigStore::from_paths(&paths)
        .save(&config)
        .expect("seed config");
    let creds = Arc::new(MemoryCredentialStore::new());
    creds
        .seed(MODEL_CREDENTIAL_REF, MODEL_KEY)
        .expect("seed api key");
    let (tx, rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend");
    Context {
        _dir: dir,
        paths,
        creds,
        backend,
        _rx: rx,
    }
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

fn image_attachment(
    id: &str,
    number: u32,
    bytes: &[u8],
    reference: Option<Range<usize>>,
) -> ImageAttachment {
    ImageAttachment {
        source: None,
        id: id.to_string(),
        number,
        mime_type: "image/png".into(),
        width: 2,
        height: 2,
        bytes: bytes.to_vec(),
        reference: reference.map(|range| ImageReference {
            start: range.start,
            end: range.end,
        }),
    }
}

/// Extract the content parts of the last user message in an OpenAI-compatible
/// request body. Plain string content is normalized into a single text part.
fn last_user_parts(body: &Value) -> Vec<Value> {
    let messages = body["messages"].as_array().expect("messages array");
    let user = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .expect("user message");
    match &user["content"] {
        Value::Array(parts) => parts.clone(),
        other => vec![json!({"type": "text", "text": other})],
    }
}

fn user_messages(body: &Value) -> Vec<&Value> {
    body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|message| message["role"] == "user")
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Non-contiguous numbered images reach the model as real image payloads,
//    persist across restart and stay in follow-up history.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noncontiguous_images_send_real_payload_persist_and_survive_restart() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("已看到 #图片1 和 #图片3 两张图"),
        MockModelResponse::text("文字追问已收到"),
    ])
    .await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    // "请对比 " + "#图片1" + " 和 " + "#图片3" — the deleted #图片2 slot is
    // intentionally absent.
    let content = "请对比 #图片1 和 #图片3";
    let start1 = content.find("#图片1").unwrap();
    let start3 = content.find("#图片3").unwrap();
    let first_bytes = b"first-png-payload";
    let third_bytes = b"third-png-payload";
    let attachments = vec![
        image_attachment("img-1", 1, first_bytes, Some(start1..start1 + 8)),
        image_attachment("img-3", 3, third_bytes, Some(start3..start3 + 8)),
    ];

    let outcome = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), attachments.clone())
        .expect("submit images");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    let snap = wait_run_succeeded(&ctx.backend, "已看到 #图片1 和 #图片3").await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let current = snap.current.as_ref().expect("current session");
    assert_eq!(current.messages.len(), 2);
    assert_eq!(current.messages[0].role, MessageRole::User);
    assert_eq!(current.messages[0].content, content);
    assert_eq!(current.messages[0].attachments, attachments);
    assert_eq!(current.messages[1].role, MessageRole::Assistant);
    assert!(current.messages[1].attachments.is_empty());

    // Mock request: text legend keeps the original numbering (1 and 3, no 2)
    // and both images are inline data URLs carrying the exact bytes.
    assert_eq!(mock.request_count(), 1);
    let body = mock.request_body(0);
    let parts = last_user_parts(&body);
    assert_eq!(parts.len(), 3, "expected legend + 2 image parts: {parts:?}");
    assert_eq!(parts[0]["type"], "text");
    let legend = parts[0]["text"].as_str().unwrap();
    assert!(legend.contains(content), "legend: {legend}");
    assert!(legend.contains("#图片1（第1张）"), "legend: {legend}");
    assert!(legend.contains("#图片3（第2张）"), "legend: {legend}");
    assert!(!legend.contains("#图片2"), "legend: {legend}");
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(
        parts[1]["image_url"]["url"].as_str().unwrap(),
        format!("data:image/png;base64,{}", encode_base64(first_bytes))
    );
    assert_eq!(parts[2]["type"], "image_url");
    assert_eq!(
        parts[2]["image_url"]["url"].as_str().unwrap(),
        format!("data:image/png;base64,{}", encode_base64(third_bytes))
    );

    // Follow-up text turn resends history images and adds no image to the new
    // user message.
    let outcome = ctx
        .backend
        .submit_message("继续文字追问".to_string())
        .expect("submit followup");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    wait_run_succeeded(&ctx.backend, "文字追问已收到").await;
    assert_eq!(mock.request_count(), 2);
    let body2 = mock.request_body(1);
    let users = user_messages(&body2);
    assert_eq!(users.len(), 2);
    let history_parts = users[0]["content"].as_array().expect("history image parts");
    assert_eq!(
        history_parts
            .iter()
            .filter(|part| part["type"] == "image_url")
            .count(),
        2,
        "history must carry both images: {history_parts:?}"
    );
    let current_parts = last_user_parts(&body2);
    assert_eq!(current_parts.len(), 1);
    assert_eq!(current_parts[0]["type"], "text");
    assert!(
        current_parts[0]["text"]
            .as_str()
            .unwrap()
            .contains("继续文字追问")
    );

    // Restart: drop the backend and reopen from the same METIS_HOME/SQLite.
    drop(ctx._rx);
    drop(ctx.backend);
    let (tx2, rx2) = unbounded_channel();
    let backend2 = Backend::open(
        ctx.paths.clone(),
        ctx.creds.clone() as Arc<dyn CredentialStore>,
        tx2,
    )
    .expect("reopen backend");
    let snap2 = wait_snapshot(&backend2, Duration::from_secs(5), |snap| {
        snap.active_session_id.as_deref() == Some(session_id.as_str()) && snap.current.is_some()
    })
    .await;
    let restored = snap2.current.as_ref().expect("restored session");
    assert_eq!(restored.messages.len(), 4);
    let restored_user = &restored.messages[0];
    assert_eq!(restored_user.content, content);
    assert_eq!(restored_user.attachments.len(), 2);
    assert_eq!(restored_user.attachments[0].number, 1);
    assert_eq!(restored_user.attachments[0].bytes, first_bytes);
    assert_eq!(
        restored_user.attachments[0].reference,
        Some(ImageReference {
            start: start1,
            end: start1 + 8
        })
    );
    assert_eq!(restored_user.attachments[1].number, 3);
    assert_eq!(restored_user.attachments[1].bytes, third_bytes);
    assert_eq!(
        restored_user.attachments[1].reference,
        Some(ImageReference {
            start: start3,
            end: start3 + 8
        })
    );
    assert!(restored.messages[2].attachments.is_empty());

    drop(rx2);
    drop(backend2);
    let store = Store::open(ctx.paths.database_path()).expect("open sqlite directly");
    let stored = store
        .list_messages(&session_id)
        .expect("list stored messages");
    assert_eq!(stored.len(), 4);
    assert_eq!(stored[0].attachments, attachments);
}

// ---------------------------------------------------------------------------
// 2. Attachment-only message: empty text is synthesized into #图片N refs and
//    the vision payload still reaches the model.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_image_message_synthesizes_numbered_reference_and_sends_payload() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("仅图消息已收到")]).await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());
    let bytes = b"only-image-payload";
    let attachment = image_attachment("img-only", 2, bytes, None);

    let outcome = ctx
        .backend
        .submit_message_with_attachments("   ".to_string(), vec![attachment.clone()])
        .expect("submit only-image message");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    let snap = wait_run_succeeded(&ctx.backend, "仅图消息已收到").await;
    let current = snap.current.as_ref().expect("current session");
    let user = &current.messages[0];
    assert_eq!(user.role, MessageRole::User);
    assert_eq!(user.content, "#图片2");
    assert_eq!(user.attachments.len(), 1);
    assert_eq!(user.attachments[0].number, 2);
    let reference = user.attachments[0]
        .reference
        .expect("synthesized reference");
    assert_eq!(
        user.content.get(reference.start..reference.end),
        Some("#图片2")
    );

    let parts = last_user_parts(&mock.request_body(0));
    assert_eq!(parts.len(), 2);
    let legend = parts[0]["text"].as_str().unwrap();
    assert!(legend.contains("#图片2（第1张）"), "legend: {legend}");
    assert_eq!(
        parts[1]["image_url"]["url"].as_str().unwrap(),
        format!("data:image/png;base64,{}", encode_base64(bytes))
    );
}

// ---------------------------------------------------------------------------
// 3. Busy session rejects image submits (keeping the draft) instead of
//    queueing images behind a running turn.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_session_rejects_image_submit_and_keeps_draft() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("慢回答完成")
            .with_delays(Duration::from_millis(800), Duration::ZERO),
    ])
    .await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let first = ctx
        .backend
        .submit_message("先发一条文字".to_string())
        .expect("submit first message");
    let session_id = match first {
        SubmitOutcomeView::Started { session_id, .. } => session_id,
        other => panic!("expected started, got {other:?}"),
    };

    // Wait until the slow model request is in flight (recorded by the server
    // before its initial delay) so the session is definitely busy.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while mock.request_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "first model request never reached the mock server"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let bytes = b"busy-image";
    let content = "补发图片 #图片1";
    let attachment = image_attachment("img-busy", 1, bytes, Some(5..13));
    let error: SubmitError = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), vec![attachment.clone()])
        .expect_err("busy session must reject image submit");
    let message = error.to_string();
    assert!(
        message.contains("带图片的消息请在本轮结束后发送") && message.contains("草稿已保留"),
        "unexpected error: {message}"
    );
    assert_eq!(
        mock.request_count(),
        1,
        "rejected image submit must not hit the model"
    );

    // The caller keeps the draft; saving it must survive the running turn.
    ctx.backend
        .save_draft_with_attachments(&session_id, content, std::slice::from_ref(&attachment), 3)
        .expect("save draft with image");
    wait_run_succeeded(&ctx.backend, "慢回答完成").await;
    let snap = ctx.backend.snapshot();
    let current = snap.current.as_ref().expect("current session");
    assert_eq!(current.active_run, None);
    assert_eq!(current.draft, content);
    assert_eq!(current.draft_attachments, vec![attachment]);
    assert_eq!(current.draft_next_number, 3);
    assert_eq!(mock.request_count(), 1);
}

// ---------------------------------------------------------------------------
// 4. Model failure (e.g. vision unsupported) preserves history and the
//    restorable image draft; restart restores the draft attachments.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_image_run_preserves_message_and_restorable_draft() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("unused")
            .with_error(400, "image input is not supported by this model"),
    ])
    .await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let content = "请看 #图片1 和 #图片3";
    let start1 = content.find("#图片1").unwrap();
    let start3 = content.find("#图片3").unwrap();
    let attachments = vec![
        image_attachment("img-1", 1, b"fail-one", Some(start1..start1 + 8)),
        image_attachment("img-3", 3, b"fail-three", Some(start3..start3 + 8)),
    ];
    let outcome = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), attachments.clone())
        .expect("submit image message");
    let session_id = match outcome {
        SubmitOutcomeView::Started { session_id, .. } => session_id,
        other => panic!("expected started, got {other:?}"),
    };

    let snap = wait_snapshot(&ctx.backend, Duration::from_secs(15), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Failed)
        })
    })
    .await;
    let current = snap.current.as_ref().expect("current session");
    assert_eq!(current.messages[0].role, MessageRole::User);
    assert_eq!(current.messages[0].content, content);
    assert_eq!(current.messages[0].attachments, attachments);
    let latest = current.latest_run.as_ref().expect("latest run");
    assert_eq!(latest.status, RunStatus::Failed);
    assert!(
        latest
            .error_message
            .as_deref()
            .is_some_and(|error| !error.is_empty()),
        "failed run should carry a model error message"
    );

    // The UI restores the failed image draft (text + attachments + the
    // monotonic next number), which must persist and reload after restart.
    ctx.backend
        .save_draft_with_attachments(&session_id, content, &attachments, 4)
        .expect("restore failed image draft");
    let snap = ctx.backend.snapshot();
    let current = snap.current.as_ref().expect("current session");
    assert_eq!(current.draft, content);
    assert_eq!(current.draft_attachments, attachments);
    assert_eq!(current.draft_next_number, 4);

    drop(ctx._rx);
    drop(ctx.backend);
    let (tx2, rx2) = unbounded_channel();
    let backend2 = Backend::open(
        ctx.paths.clone(),
        ctx.creds.clone() as Arc<dyn CredentialStore>,
        tx2,
    )
    .expect("reopen backend");
    let snap2 = wait_snapshot(&backend2, Duration::from_secs(5), |snap| {
        snap.active_session_id.as_deref() == Some(session_id.as_str()) && snap.current.is_some()
    })
    .await;
    let restored = snap2.current.as_ref().expect("restored session");
    assert_eq!(restored.draft, content);
    assert_eq!(restored.draft_attachments, attachments);
    assert_eq!(restored.draft_next_number, 4);
    assert_eq!(restored.messages[0].attachments, attachments);
    drop(rx2);
}

// ---------------------------------------------------------------------------
// 5. Attachment-only drafts (empty text, no references) survive restart.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_image_draft_persists_and_restores_after_restart() {
    let ctx = open_context();
    let session = ctx.backend.new_session().expect("create session");
    let attachment = image_attachment("img-draft-only", 2, b"draft-only-bytes", None);
    ctx.backend
        .save_draft_with_attachments(&session.id, "", std::slice::from_ref(&attachment), 3)
        .expect("save only-image draft");

    drop(ctx._rx);
    drop(ctx.backend);
    let (tx2, rx2) = unbounded_channel();
    let backend2 = Backend::open(
        ctx.paths.clone(),
        ctx.creds.clone() as Arc<dyn CredentialStore>,
        tx2,
    )
    .expect("reopen backend");
    let snap = wait_snapshot(&backend2, Duration::from_secs(5), |snap| {
        snap.active_session_id.as_deref() == Some(session.id.as_str())
            && snap
                .current
                .as_ref()
                .is_some_and(|cur| !cur.draft_attachments.is_empty())
    })
    .await;
    let current = snap.current.as_ref().expect("restored session");
    assert_eq!(current.draft, "");
    assert_eq!(current.draft_attachments, vec![attachment]);
    assert_eq!(current.draft_next_number, 3);
    drop(rx2);
}

// ---------------------------------------------------------------------------
// 6. Legacy sessions with no attachments remain readable and send plain text.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_session_without_attachments_loads_and_sends_text_only() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("旧会话追问回答")]).await;
    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    paths.ensure_directories().expect("create dirs");
    let now = chrono::Utc::now();
    let session_id = {
        let store = Store::open(paths.database_path()).expect("seed store");
        let session = store.create_session("旧会话").expect("seed session");
        store
            .commit_message(&ChatMessage {
                id: "legacy-user".into(),
                session_id: session.id.clone(),
                role: MessageRole::User,
                content: "旧问题".into(),
                sources: Vec::new(),
                format_version: CURRENT_MESSAGE_FORMAT_VERSION,
                provider_metadata: None,
                created_at: now,
                attachments: Vec::new(),
            })
            .expect("commit legacy user");
        store
            .append_message(&ChatMessage {
                id: "legacy-assistant".into(),
                session_id: session.id.clone(),
                role: MessageRole::Assistant,
                content: "旧回答".into(),
                sources: Vec::new(),
                format_version: CURRENT_MESSAGE_FORMAT_VERSION,
                provider_metadata: None,
                created_at: now,
                attachments: Vec::new(),
            })
            .expect("append legacy assistant");
        store
            .set_active_session_id(Some(&session.id))
            .expect("set active");
        session.id
    };

    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, rx) = unbounded_channel();
    let backend =
        Backend::open(paths.clone(), creds as Arc<dyn CredentialStore>, tx).expect("open backend");
    configure_model(&backend, &mock.base_url());
    let snap = wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.active_session_id.as_deref() == Some(session_id.as_str()) && snap.current.is_some()
    })
    .await;
    let current = snap.current.as_ref().expect("restored session");
    assert_eq!(current.messages.len(), 2);
    assert!(
        current
            .messages
            .iter()
            .all(|message| message.attachments.is_empty())
    );
    assert!(current.draft_attachments.is_empty());
    assert_eq!(current.draft_next_number, 0);

    let outcome = backend
        .submit_message("旧会话继续追问".to_string())
        .expect("submit text on legacy session");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    wait_run_succeeded(&backend, "旧会话追问回答").await;
    let body = mock.request_body(0);
    assert!(body["messages"].to_string().contains("旧会话继续追问"));
    assert!(
        !body["messages"].to_string().contains("image_url"),
        "text-only request must not contain image_url parts"
    );
    drop(rx);
}

// ---------------------------------------------------------------------------
// 7. Known text-only capability (explicit config) is rejected before any
//    request/session mutation and the image draft is preserved.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_config_image_input_false_rejects_before_request_and_preserves_draft() {
    let mock = MockModelServer::start(vec![MockModelResponse::text("unused")]).await;
    let ctx = open_context_with_image_input(&mock.base_url(), Some(false));
    let session = ctx.backend.new_session().expect("create session");
    let content = "已知纯文本 #图片1";
    let start = content.find("#图片1").unwrap();
    let attachment = image_attachment("img-known", 1, b"known-text-only", Some(start..start + 8));
    ctx.backend
        .save_draft_with_attachments(&session.id, content, std::slice::from_ref(&attachment), 2)
        .expect("save draft");

    let error = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), vec![attachment.clone()])
        .expect_err("known unsupported model must reject before sending");
    assert!(matches!(error, SubmitError::VisionUnsupported(_)));
    let message = error.to_string();
    assert!(
        message.contains("不支持图片输入") && message.contains("草稿已保留"),
        "unexpected error: {message}"
    );
    assert_eq!(
        mock.request_count(),
        0,
        "pre-send capability rejection must not hit the model"
    );
    let snap = ctx.backend.snapshot();
    let current = snap.current.as_ref().expect("current session");
    assert!(current.messages.is_empty());
    assert!(current.active_run.is_none());
    assert_eq!(current.draft, content);
    assert_eq!(current.draft_attachments, vec![attachment]);
    assert_eq!(current.draft_next_number, 2);
}

// ---------------------------------------------------------------------------
// 8. An explicit provider vision refusal is remembered (pre-send rejection on
//    repeat, retry rejected) while a text follow-up still works and replaces
//    historical images with a note.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_provider_vision_rejection_is_remembered_and_text_followup_works() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("unused")
            .with_error(400, "image input is not supported by this model"),
        MockModelResponse::text("纯文本继续"),
    ])
    .await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let content = "看图 #图片1";
    let start = content.find("#图片1").unwrap();
    let attachments = vec![image_attachment(
        "img-remember",
        1,
        b"remember-bytes",
        Some(start..start + 8),
    )];
    let outcome = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), attachments.clone())
        .expect("first image attempt starts");
    let session_id = match outcome {
        SubmitOutcomeView::Started { session_id, .. } => session_id,
        other => panic!("expected started, got {other:?}"),
    };
    let snap = wait_snapshot(&ctx.backend, Duration::from_secs(15), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Failed)
        })
    })
    .await;
    let current = snap.current.as_ref().expect("current session");
    let error_message = current
        .latest_run
        .as_ref()
        .and_then(|run| run.error_message.clone())
        .unwrap_or_default();
    assert!(
        error_message.contains("image input is not supported"),
        "unexpected failure message: {error_message}"
    );
    assert_eq!(mock.request_count(), 1);

    // Second image submit is rejected before any HTTP request.
    let error = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), attachments.clone())
        .expect_err("learned rejection must block pre-send");
    assert!(matches!(error, SubmitError::VisionUnsupported(_)));
    assert!(
        error.to_string().contains("明确拒绝"),
        "unexpected error: {error}"
    );
    assert_eq!(mock.request_count(), 1);

    // Retry of the failed image message is also rejected before starting.
    let retry_error = ctx
        .backend
        .retry_last(&session_id)
        .expect_err("retry with images must be blocked pre-send");
    assert!(
        retry_error.contains("明确拒绝"),
        "unexpected: {retry_error}"
    );
    assert_eq!(mock.request_count(), 1);

    // Text-only follow-up works and does not send image_url on the wire.
    ctx.backend.resume_queue(&session_id).expect("resume queue");
    let outcome = ctx
        .backend
        .submit_message("继续文字".to_string())
        .expect("text follow-up starts");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    wait_run_succeeded(&ctx.backend, "纯文本继续").await;
    assert_eq!(mock.request_count(), 2);
    let body = mock.request_body(1)["messages"].to_string();
    assert!(
        !body.contains("image_url"),
        "text-only follow-up must not send historical images: {body}"
    );
    assert!(
        body.contains("takes no image input"),
        "historical image should be replaced with the not-sent note: {body}"
    );
}

// ---------------------------------------------------------------------------
// 9. A generic 400 (even mentioning image models) is never remembered as a
//    vision capability rejection; the next image attempt still hits the model.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_400_is_not_remembered_as_vision_rejection() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("unused")
            .with_error(400, "max_tokens is not supported for image models"),
        MockModelResponse::text("第二次成功"),
    ])
    .await;
    let ctx = open_context();
    configure_model(&ctx.backend, &mock.base_url());

    let content = "再试一次 #图片1";
    let start = content.find("#图片1").unwrap();
    let attachments = vec![image_attachment(
        "img-generic",
        1,
        b"generic-bytes",
        Some(start..start + 8),
    )];
    let outcome = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), attachments.clone())
        .expect("first image attempt starts");
    let session_id = match outcome {
        SubmitOutcomeView::Started { session_id, .. } => session_id,
        other => panic!("expected started, got {other:?}"),
    };
    wait_snapshot(&ctx.backend, Duration::from_secs(15), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Failed)
        })
    })
    .await;
    assert_eq!(mock.request_count(), 1);

    ctx.backend.resume_queue(&session_id).expect("resume queue");
    let outcome = ctx
        .backend
        .submit_message_with_attachments(content.to_string(), attachments)
        .expect("generic 400 must not block the next image attempt");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    wait_run_succeeded(&ctx.backend, "第二次成功").await;
    assert_eq!(mock.request_count(), 2);
    let body = mock.request_body(1)["messages"].to_string();
    assert!(
        body.contains("image_url"),
        "second attempt should include real image content: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_snapshot_and_reference_use_text_model_and_survive_follow_up() {
    use metis_core::FileSource;
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("first-ok"),
        MockModelResponse::text("second-ok"),
    ])
    .await;
    let ctx = open_context_with_image_input(&mock.base_url(), Some(false));
    let root = ctx.paths.workspace_dir.clone();
    std::fs::write(root.join("demo.rs"), "PRIVATE_WORKSPACE_CONTENT").unwrap();
    let mut external = image_attachment("external", 0, b"snapshot-original", None);
    external.source = Some(FileSource::External("spec.md".into()));
    external.mime_type = "text/plain".into();
    let prompt = "@demo.rs";
    let mut reference = image_attachment("ref", 0, &[], Some(0..prompt.len()));
    reference.mime_type = "application/x-metis-reference".into();
    reference.source = Some(FileSource::Workspace {
        root: root.clone(),
        relative: "demo.rs".into(),
    });
    let files = vec![external, reference];
    ctx.backend
        .submit_message_with_attachments(prompt.into(), files.clone())
        .unwrap();
    let snapshot = wait_run_succeeded(&ctx.backend, "first-ok").await;
    assert_eq!(snapshot.current.unwrap().messages[0].attachments, files);
    ctx.backend.submit_message("continue".into()).unwrap();
    wait_run_succeeded(&ctx.backend, "second-ok").await;
    for index in 0..2 {
        let body = mock.request_body(index).to_string();
        assert!(
            body.contains("snapshot-original")
                && body.contains("spec.md")
                && body.contains("@demo.rs")
        );
        assert!(!body.contains("PRIVATE_WORKSPACE_CONTENT") && !body.contains("image_url"));
    }
    std::fs::remove_file(root.join("demo.rs")).unwrap();
    assert!(
        ctx.backend
            .submit_message_with_attachments(prompt.into(), files)
            .is_err()
    );
    assert_eq!(mock.request_count(), 2);
}
