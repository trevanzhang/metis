//! Regression coverage for P0 streaming persistence checkpoints.
//!
//! Uses only loopback mock servers and an isolated temporary home.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_core::{AppEventKind, AppPaths, MessageRole, RunStatus, Store};
use metis_desktop::backend::{Backend, BackendEvent, ModelSettingsInput, SubmitOutcomeView};
use metis_desktop::credentials::MemoryCredentialStore;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_flush_checkpoints_streaming_text_and_run_progress_before_completion() {
    let text = "流式内容abc".repeat(24);
    let response = MockModelResponse::text(&text)
        .with_delays(Duration::from_millis(0), Duration::from_millis(45));
    let server = MockModelServer::start(vec![response]).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let backend = Backend::open_with_shared_skills_dir(
        paths.clone(),
        None,
        Arc::new(MemoryCredentialStore::new()),
        tx,
    )
    .expect("open backend");
    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: server.base_url(),
            model_name: "mock-model".to_string(),
            api_key: "mock".to_string(),
            clear_api_key: false,
        })
        .expect("save model settings");

    let reader = Store::open(paths.database_path()).expect("open reader store");
    let SubmitOutcomeView::Started { session_id, run_id } = backend
        .submit_message("stream-checkpoint".to_string())
        .expect("submit message")
    else {
        panic!("expected a started run");
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut saw_partial_checkpoint = false;
    let mut saw_succeeded = false;
    let mut final_content = String::new();
    while tokio::time::Instant::now() < deadline {
        let messages = reader.list_messages(&session_id).expect("read messages");
        let content = messages
            .iter()
            .find(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content.clone())
            .unwrap_or_default();
        if let Some(run) = reader.get_run(&run_id).expect("read run") {
            if run.status == RunStatus::Running
                && !content.is_empty()
                && content.len() < text.len()
                && run.last_seq > 0
            {
                saw_partial_checkpoint = true;
            }
            if run.status == RunStatus::Succeeded && content == text {
                final_content = content;
                saw_succeeded = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert!(
        saw_partial_checkpoint,
        "expected a mid-stream checkpoint with partial text and run progress"
    );
    assert!(
        saw_succeeded,
        "expected the final assistant text to be durably persisted"
    );
    assert_eq!(final_content, text);
    assert_eq!(server.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_cancel_persists_every_delta_already_sent_to_ui() {
    let text = "取消流式分片测试".repeat(12);
    let response = MockModelResponse::text(&text)
        .with_delays(Duration::from_millis(0), Duration::from_millis(80));
    let server = MockModelServer::start(vec![response]).await;

    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let backend = Backend::open_with_shared_skills_dir(
        paths.clone(),
        None,
        Arc::new(MemoryCredentialStore::new()),
        tx,
    )
    .expect("open backend");
    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: server.base_url(),
            model_name: "mock-model".to_string(),
            api_key: "mock".to_string(),
            clear_api_key: false,
        })
        .expect("save model settings");

    let reader = Store::open(paths.database_path()).expect("open reader store");
    let SubmitOutcomeView::Started { session_id, run_id } = backend
        .submit_message("cancel-checkpoint".to_string())
        .expect("submit message")
    else {
        panic!("expected a started run");
    };

    let mut ui_deltas = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while ui_deltas.chars().count() < 8 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected streaming deltas before deadline"
        );
        let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        else {
            continue;
        };
        if let BackendEvent::App(app) = event
            && app.run_id == run_id
            && let AppEventKind::TextDelta { delta } = app.kind
        {
            ui_deltas.push_str(&delta);
        }
    }

    backend
        .cancel_active(&session_id)
        .expect("cancel active run");

    let drain = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<BackendEvent>, ui: &mut String| {
        while let Ok(event) = rx.try_recv() {
            if let BackendEvent::App(app) = event
                && app.run_id == run_id
                && let AppEventKind::TextDelta { delta } = app.kind
            {
                ui.push_str(&delta);
            }
        }
    };
    drain(&mut rx, &mut ui_deltas);
    assert!(!ui_deltas.is_empty());
    assert!(ui_deltas.len() < text.len());

    let persisted_content = |reader: &Store| {
        reader
            .list_messages(&session_id)
            .expect("read messages")
            .into_iter()
            .find(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content)
            .unwrap_or_default()
    };
    assert_eq!(
        persisted_content(&reader),
        ui_deltas,
        "DB assistant body must cover every delta emitted to the UI"
    );
    let run = reader.get_run(&run_id).expect("read run").expect("run row");
    assert_eq!(run.status, RunStatus::Cancelled);

    // Let any lingering timer tick window pass; cancellation terminal state and
    // the persisted body must remain authoritative.
    tokio::time::sleep(Duration::from_millis(250)).await;
    drain(&mut rx, &mut ui_deltas);
    assert_eq!(persisted_content(&reader), ui_deltas);
    let run_after = reader
        .get_run(&run_id)
        .expect("read run after wait")
        .expect("run row");
    assert_eq!(run_after.status, RunStatus::Cancelled);
    assert_eq!(run_after.last_seq, run.last_seq);
}

// A queued flush must not consume edits made after a later submit was queued.
// Pause the ordered lane in a credential write so the interleaving is exact.
#[test]
fn earlier_flush_must_not_lose_typing_after_successful_submit() {
    use metis_desktop::credentials::{CredentialError, CredentialStore};
    use metis_desktop::runtime::RuntimeBridge;
    use std::sync::{Mutex, mpsc};

    struct PausedCredentials {
        inner: MemoryCredentialStore,
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl CredentialStore for PausedCredentials {
        fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
            self.inner.get(key)
        }
        fn set(&self, key: &str, value: &str) -> Result<(), CredentialError> {
            self.entered.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            self.inner.set(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), CredentialError> {
            self.inner.delete(key)
        }
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(MockModelServer::start(vec![MockModelResponse::text(
        "test",
    )]));
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    paths.ensure_directories().unwrap();
    let store = Store::open(paths.database_path()).unwrap();
    let id = store.create_session("draft test").unwrap().id;
    store.switch_active_session(&id, None).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (entered, ready) = mpsc::channel();
    let (go, release) = mpsc::channel();
    let creds = PausedCredentials {
        inner: MemoryCredentialStore::new(),
        entered,
        release: Mutex::new(release),
    };
    let bridge = RuntimeBridge::start_at(tx, paths, Arc::new(creds));
    bridge
        .save_model_settings(ModelSettingsInput {
            endpoint: server.base_url(),
            model_name: "mock".into(),
            api_key: "mock".into(),
            clear_api_key: false,
        })
        .unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(bridge.queue_draft(&id, "send now"));
    assert!(bridge.request_flush());
    assert!(bridge.submit_message(1, Some(id.clone()), "send now".into()));
    assert!(bridge.queue_draft(&id, "keep me"));
    go.send(()).unwrap();
    assert!(bridge.flush());
    assert!(
        store
            .list_messages(&id)
            .unwrap()
            .iter()
            .any(|m| m.role == MessageRole::User && m.content == "send now")
    );
    assert_eq!(
        store.get_draft(&id).unwrap().map(|d| d.content),
        Some("keep me".into())
    );
}
