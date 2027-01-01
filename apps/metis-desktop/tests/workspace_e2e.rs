//! Desktop end-to-end coverage for per-session workspace semantics:
//! persistence/defaults, in-place vs new-session transitions, draft/history
//! preservation, unavailable roots without fallback, queue pausing, active run
//! isolation, prompt/path propagation in both access modes, and protected path
//! boundaries.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer, MockToolCall};
use metis_core::{AccessMode, AppPaths, MessageRole, RunStatus, ToolPhase, normalize_path};
use metis_desktop::backend::{
    Backend, BackendEvent, ModelSettingsInput, NoticeAction, NoticeLevel, StateSnapshot,
    SubmitError, SubmitOutcomeView,
};
use metis_desktop::credentials::{CredentialStore, MemoryCredentialStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-workspace-key";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    backend: Backend,
    rx: UnboundedReceiver<BackendEvent>,
}

fn open_backend(
    paths: AppPaths,
    creds: Arc<MemoryCredentialStore>,
) -> (Backend, UnboundedReceiver<BackendEvent>) {
    let (tx, rx) = unbounded_channel();
    let backend =
        Backend::open(paths, creds as Arc<dyn CredentialStore>, tx).expect("open backend");
    (backend, rx)
}

fn open_context() -> Context {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (backend, rx) = open_backend(paths.clone(), Arc::clone(&creds));
    Context {
        _dir: dir,
        paths,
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

async fn wait_run_succeeded(backend: &Backend, needle: &str) -> StateSnapshot {
    wait_snapshot(backend, Duration::from_secs(20), |snap| {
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

fn value_contains_str(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => text.contains(needle),
        Value::Array(items) => items.iter().any(|item| value_contains_str(item, needle)),
        Value::Object(map) => map.values().any(|item| value_contains_str(item, needle)),
        _ => false,
    }
}

fn request_contains(mock: &MockModelServer, index: usize, needle: &str) -> bool {
    value_contains_str(&mock.request_body(index), needle)
}

fn expected_root(_paths: &AppPaths, path: &Path) -> PathBuf {
    let canonical = normalize_path(&std::fs::canonicalize(path).expect("canonicalize test root"));
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    canonical
}

fn default_root(backend: &Backend) -> PathBuf {
    normalize_path(&backend.paths().default_workspace_root())
}

fn create_dir_link(source: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(source, link).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, link).is_ok()
    }
}

fn write_same_named_workspace_files(root: &Path, content: &str) {
    std::fs::create_dir_all(root.join("notes")).unwrap();
    std::fs::write(root.join("notes/shared.txt"), content).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_change_before_first_message_updates_in_place_and_preserves_draft() {
    let backend_tmp = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    let custom = roots.path().join("alpha-project");
    std::fs::create_dir_all(&custom).unwrap();

    let paths = AppPaths::from_home(backend_tmp.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (backend, _rx) = open_backend(paths.clone(), Arc::clone(&creds));

    let session = backend.new_session().expect("new session");
    assert_eq!(session.workspace_root, None);
    assert_eq!(backend.snapshot().workspace.root, default_root(&backend));
    assert!(backend.snapshot().workspace.is_default);
    assert!(backend.snapshot().workspace.available);

    backend
        .save_draft(&session.id, "未发送的草稿")
        .expect("save draft");
    let change = backend
        .set_session_workspace(Some(&session.id), Some(&custom))
        .expect("set custom workspace");
    assert!(!change.created_new);
    assert_eq!(change.session_id, session.id);
    assert_eq!(change.workspace.root, expected_root(&paths, &custom));
    assert!(!change.workspace.is_default);
    assert!(change.workspace.available);

    let snap = backend.snapshot();
    assert_eq!(snap.current.as_ref().unwrap().id, session.id);
    assert_eq!(snap.current.as_ref().unwrap().draft, "未发送的草稿");
    assert_eq!(snap.workspace.root, expected_root(&paths, &custom));
    assert_eq!(
        snap.current.as_ref().unwrap().workspace.root,
        expected_root(&paths, &custom)
    );
    assert_eq!(snap.sessions.len(), 1);

    // Restoring the built-in default also updates an empty session in place.
    let restored = backend
        .set_session_workspace(Some(&session.id), None)
        .expect("restore default");
    assert!(!restored.created_new);
    assert_eq!(restored.session_id, session.id);
    assert!(restored.workspace.is_default);
    assert_eq!(restored.workspace.root, default_root(&backend));
    assert_eq!(
        backend.snapshot().current.as_ref().unwrap().draft,
        "未发送的草稿"
    );
    drop(backend);
    let _ = (paths, creds);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_change_after_messages_creates_new_session_preserving_original() {
    let roots = tempfile::tempdir().unwrap();
    let custom_a = roots.path().join("project-a");
    let custom_b = roots.path().join("project-b");
    std::fs::create_dir_all(&custom_a).unwrap();
    std::fs::create_dir_all(&custom_b).unwrap();
    write_same_named_workspace_files(&custom_a, "alpha content");

    let mock = MockModelServer::start(vec![MockModelResponse::text("第一轮回复完成")]).await;
    let home = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(home.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let (backend, _rx) = open_backend(paths.clone(), Arc::clone(&creds));
    configure_model(&backend, &mock.base_url());

    let session = backend.new_session().expect("new session");
    backend
        .set_session_workspace(Some(&session.id), Some(&custom_a))
        .expect("set workspace A");
    backend.save_draft(&session.id, "原始草稿").unwrap();
    backend
        .submit_message("原始会话消息".to_string())
        .expect("submit first message");
    let snap = wait_run_succeeded(&backend, "第一轮回复完成").await;
    let original_id = snap.current.as_ref().unwrap().id.clone();
    assert_eq!(original_id, session.id);
    assert_eq!(
        backend.snapshot().current.as_ref().unwrap().workspace.root,
        expected_root(&paths, &custom_a)
    );
    assert!(request_contains(&mock, 0, "原始会话消息"));
    let prompt_a = expected_root(&paths, &custom_a).display().to_string();
    assert!(
        request_contains(&mock, 0, &prompt_a),
        "system prompt must mention the custom workspace root {prompt_a}"
    );

    backend
        .save_draft(&original_id, "保留在原始会话的草稿")
        .unwrap();
    let change = backend
        .set_session_workspace(Some(&original_id), Some(&custom_b))
        .expect("choose workspace B");
    assert!(change.created_new, "history must open a new session");
    assert_ne!(change.session_id, original_id);
    assert_eq!(change.workspace.root, expected_root(&paths, &custom_b));
    let new_id = change.session_id.clone();

    let snap = backend.snapshot();
    assert_eq!(snap.active_session_id.as_deref(), Some(new_id.as_str()));
    let current = snap.current.as_ref().expect("new current");
    assert!(current.messages.is_empty());
    assert!(current.draft.is_empty());
    assert_eq!(current.workspace.root, expected_root(&paths, &custom_b));
    assert_eq!(snap.sessions.len(), 2);

    // Original session keeps its history, draft and workspace A.
    backend
        .switch_session(&original_id)
        .expect("switch original");
    let snap = wait_snapshot(&backend, Duration::from_secs(2), |snap| {
        snap.active_session_id.as_deref() == Some(original_id.as_str())
    })
    .await;
    let original = snap.current.as_ref().unwrap();
    assert_eq!(original.workspace.root, expected_root(&paths, &custom_a));
    assert_eq!(original.draft, "保留在原始会话的草稿");
    assert!(
        original
            .messages
            .iter()
            .any(|m| m.content == "原始会话消息")
    );
    assert!(
        original
            .messages
            .iter()
            .any(|m| m.content == "第一轮回复完成")
    );

    drop(backend);

    // Reopen the same database and verify persistence/resume for both sessions.
    let (reopened, _rx2) = open_backend(paths.clone(), Arc::clone(&creds));
    let snap = reopened.snapshot();
    let summary_ids: Vec<&str> = snap.sessions.iter().map(|s| s.id.as_str()).collect();
    assert!(summary_ids.contains(&original_id.as_str()));
    assert!(summary_ids.contains(&new_id.as_str()));
    reopened
        .switch_session(&original_id)
        .expect("switch original after reopen");
    let snap = wait_snapshot(&reopened, Duration::from_secs(2), |snap| {
        snap.active_session_id.as_deref() == Some(original_id.as_str())
    })
    .await;
    assert_eq!(
        snap.current.as_ref().unwrap().workspace.root,
        expected_root(&paths, &custom_a)
    );
    assert_eq!(snap.current.as_ref().unwrap().draft, "保留在原始会话的草稿");
    assert!(
        snap.current
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .any(|m| m.content == "第一轮回复完成")
    );
    reopened
        .switch_session(&new_id)
        .expect("switch new after reopen");
    let snap = wait_snapshot(&reopened, Duration::from_secs(2), |snap| {
        snap.active_session_id.as_deref() == Some(new_id.as_str())
    })
    .await;
    assert_eq!(
        snap.current.as_ref().unwrap().workspace.root,
        expected_root(&paths, &custom_b)
    );
    assert!(snap.current.as_ref().unwrap().messages.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_workspace_root_is_unavailable_never_falls_back_and_can_relocate() {
    let roots = tempfile::tempdir().unwrap();
    let custom = roots.path().join("vanishing-project");
    std::fs::create_dir_all(&custom).unwrap();
    let mock = MockModelServer::start(vec![MockModelResponse::text("默认工作区恢复成功")]).await;
    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
        ..
    } = open_context();
    configure_model(&backend, &mock.base_url());

    let custom_expected = expected_root(&paths, &custom);
    let session = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session.id), Some(&custom))
        .expect("set custom workspace");
    backend.save_draft(&session.id, "草稿仍在").unwrap();

    std::fs::remove_dir_all(&custom).unwrap();
    let snap = backend.snapshot();
    assert_eq!(snap.workspace.root, custom_expected);
    assert!(!snap.workspace.is_default);
    assert!(!snap.workspace.available);
    assert_eq!(snap.current.as_ref().unwrap().workspace, snap.workspace);

    let error = backend
        .submit_message("不能发送".to_string())
        .expect_err("missing root must reject submission");
    match &error {
        SubmitError::WorkspaceUnavailable(message) => {
            assert!(message.contains("工作区不可用"), "{message}");
            assert!(message.contains("vanishing-project"), "{message}");
            assert!(message.contains("重新定位原工作区"), "{message}");
        }
        other => panic!("expected WorkspaceUnavailable, got {other:?}"),
    }
    assert_eq!(
        mock.request_count(),
        0,
        "must never fall back to default root"
    );
    let snap = backend.snapshot();
    assert!(snap.current.as_ref().unwrap().messages.is_empty());
    assert_eq!(snap.current.as_ref().unwrap().draft, "草稿仍在");
    assert_eq!(snap.active_session_id.as_deref(), Some(session.id.as_str()));

    // Invalid and protected selections are rejected before mutating state.
    let file_path = roots.path().join("plain-file.txt");
    std::fs::write(&file_path, "not a dir").unwrap();
    let rejected = [
        backend.paths().data_dir.clone(),
        backend.paths().home_dir.clone(),
        roots.path().join("does-not-exist"),
        file_path,
    ];
    for candidate in rejected {
        let result = backend.set_session_workspace(Some(&session.id), Some(&candidate));
        assert!(
            result.is_err(),
            "candidate {} should be rejected",
            candidate.display()
        );
        let snap = backend.snapshot();
        assert!(!snap.workspace.available);
        assert_eq!(snap.workspace.root, custom_expected);
        assert_eq!(snap.active_session_id.as_deref(), Some(session.id.as_str()));
    }

    // Relocating to the default updates the empty session in place.
    let restored = backend
        .set_session_workspace(Some(&session.id), None)
        .expect("restore default");
    assert!(!restored.created_new);
    assert_eq!(restored.session_id, session.id);
    assert!(restored.workspace.is_default);
    assert!(restored.workspace.available);
    assert_eq!(restored.workspace.root, default_root(&backend));

    backend
        .save_draft(&session.id, "")
        .expect("clear draft before submit");
    backend
        .submit_message("恢复后发送".to_string())
        .expect("submit after relocating");
    wait_run_succeeded(&backend, "默认工作区恢复成功").await;
    let default_path = default_root(&backend).display().to_string();
    assert!(request_contains(&mock, 0, &default_path));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relocate_repairs_unavailable_workspace_preserving_history_draft_and_paused_queue() {
    let roots = tempfile::tempdir().unwrap();
    let custom_a = roots.path().join("relocate-a");
    let custom_b = roots.path().join("relocate-b");
    let custom_c = roots.path().join("relocate-c");
    std::fs::create_dir_all(&custom_a).unwrap();
    std::fs::create_dir_all(&custom_b).unwrap();
    std::fs::create_dir_all(&custom_c).unwrap();
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("第一轮完成")
            .with_delays(Duration::from_millis(1200), Duration::ZERO),
        MockModelResponse::text("重定位后排队完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        mut rx,
        ..
    } = open_context();
    configure_model(&backend, &mock.base_url());

    let expected_a = expected_root(&paths, &custom_a);
    let expected_b = expected_root(&paths, &custom_b);
    let expected_c = expected_root(&paths, &custom_c);
    let session = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session.id), Some(&custom_a))
        .expect("set workspace A");

    let first = backend
        .submit_message("第一条消息".to_string())
        .expect("submit first");
    assert!(matches!(first, SubmitOutcomeView::Started { .. }));
    let second = backend
        .submit_message("排队消息".to_string())
        .expect("queue second");
    assert!(matches!(second, SubmitOutcomeView::Queued { .. }));

    // Explicit relocation rejects an original root that is still available.
    let err = backend
        .relocate_session_workspace(Some(&session.id), Some(&custom_b))
        .expect_err("available original root must reject relocation");
    assert!(err.contains("原工作区仍可用"), "{err}");
    let snap = backend.snapshot();
    assert_eq!(snap.active_session_id.as_deref(), Some(session.id.as_str()));
    assert_eq!(snap.current.as_ref().unwrap().workspace.root, expected_a);
    assert_eq!(snap.sessions.len(), 1);

    // Remove A while the first run is still active: unavailable now, but the
    // active run must still reject in-place relocation.
    std::fs::remove_dir_all(&custom_a).unwrap();
    let err = backend
        .relocate_session_workspace(Some(&session.id), Some(&custom_b))
        .expect_err("active run must reject relocation");
    assert!(err.contains("运行"), "{err}");
    let snap = backend.snapshot();
    assert_eq!(snap.current.as_ref().unwrap().id, session.id);
    assert_eq!(snap.current.as_ref().unwrap().workspace.root, expected_a);
    assert!(!snap.workspace.available);
    assert_eq!(snap.sessions.len(), 1);

    // Wait until the first run finalizes; the missing root pauses the queue.
    let event = wait_event(&mut rx, Duration::from_secs(20), |event| {
        matches!(
            event,
            BackendEvent::Notice(notice)
                if notice.action == Some(NoticeAction::ChooseWorkspace)
        )
    })
    .await;
    match event {
        BackendEvent::Notice(notice) => {
            assert!(notice.message.contains("队列已暂停"), "{}", notice.message);
        }
        _ => unreachable!(),
    }
    let snap = backend.snapshot();
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.id, session.id);
    assert!(current.active_run.is_none());
    assert!(current.queue_paused);
    assert_eq!(current.queue.len(), 1);
    assert!(current.messages.iter().any(|m| m.content == "第一条消息"));
    assert!(current.messages.iter().any(|m| m.content == "第一轮完成"));
    assert_eq!(mock.request_count(), 1);
    backend
        .save_draft(&session.id, "修复时保留草稿")
        .expect("save draft before relocation");

    // Invalid or protected replacement roots are rejected without touching
    // the original session, history, draft or paused queue.
    for candidate in [
        backend.paths().data_dir.clone(),
        backend.paths().home_dir.clone(),
        roots.path().join("missing-target"),
    ] {
        let err = backend
            .relocate_session_workspace(Some(&session.id), Some(&candidate))
            .expect_err("unsafe replacement root must be rejected");
        assert!(!err.is_empty());
        let snap = backend.snapshot();
        let current = snap.current.as_ref().unwrap();
        assert_eq!(current.id, session.id);
        assert_eq!(current.workspace.root, expected_a);
        assert!(!current.workspace.available);
        assert_eq!(current.draft, "修复时保留草稿");
        assert!(current.queue_paused);
        assert_eq!(current.queue.len(), 1);
        assert_eq!(mock.request_count(), 1);
    }

    // A normal workspace change with history/queue still opens a new session
    // and leaves the original paused session intact.
    let normal = backend
        .set_session_workspace(Some(&session.id), Some(&custom_c))
        .expect("normal change creates a new session");
    assert!(normal.created_new);
    assert!(!normal.relocated);
    assert_ne!(normal.session_id, session.id);
    assert_eq!(normal.workspace.root, expected_c);
    let snap = backend.snapshot();
    assert_eq!(
        snap.active_session_id.as_deref(),
        Some(normal.session_id.as_str())
    );
    assert!(snap.current.as_ref().unwrap().messages.is_empty());
    assert_eq!(snap.sessions.len(), 2);

    backend
        .switch_session(&session.id)
        .expect("switch back to original session");
    let snap = wait_snapshot(&backend, Duration::from_secs(2), |snap| {
        snap.active_session_id.as_deref() == Some(session.id.as_str())
    })
    .await;
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.workspace.root, expected_a);
    assert!(!current.workspace.available);
    assert_eq!(current.draft, "修复时保留草稿");
    assert!(current.queue_paused);
    assert_eq!(current.queue.len(), 1);
    assert!(current.messages.iter().any(|m| m.content == "第一轮完成"));

    // Explicit relocation repairs the original session in place, preserving
    // history, draft and queue without replaying the queued message.
    let relocated = backend
        .relocate_session_workspace(Some(&session.id), Some(&custom_b))
        .expect("relocate original session to safe root B");
    assert!(relocated.relocated);
    assert!(!relocated.created_new);
    assert_eq!(relocated.session_id, session.id);
    assert_eq!(relocated.workspace.root, expected_b);
    assert!(relocated.workspace.available);
    assert!(!relocated.workspace.is_default);
    let snap = backend.snapshot();
    assert_eq!(snap.active_session_id.as_deref(), Some(session.id.as_str()));
    assert_eq!(snap.workspace.root, expected_b);
    assert_eq!(
        snap.sessions.len(),
        2,
        "relocation must not create a session"
    );
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.id, session.id);
    assert_eq!(current.workspace.root, expected_b);
    assert!(current.messages.iter().any(|m| m.content == "第一条消息"));
    assert!(current.messages.iter().any(|m| m.content == "第一轮完成"));
    assert_eq!(current.draft, "修复时保留草稿");
    assert!(current.active_run.is_none());
    assert!(
        current.queue_paused,
        "relocation must not implicitly resume"
    );
    assert_eq!(current.queue.len(), 1);
    assert!(current.queue[0].content.contains("排队消息"));
    assert_eq!(
        mock.request_count(),
        1,
        "relocation must not implicitly replay queued messages"
    );

    // Only an explicit resume dispatches the preserved queue against B.
    backend
        .resume_queue(&session.id)
        .expect("explicit resume after relocation");
    let snap = wait_run_succeeded(&backend, "重定位后排队完成").await;
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.id, session.id);
    assert_eq!(current.workspace.root, expected_b);
    assert!(current.queue.is_empty());
    assert!(!current.queue_paused);
    assert!(current.messages.iter().any(|m| m.content == "排队消息"));
    assert!(current.messages.iter().any(|m| m.content == "第一条消息"));
    assert!(current.messages.iter().any(|m| m.content == "第一轮完成"));
    assert_eq!(mock.request_count(), 2);
    assert!(
        request_contains(&mock, 1, &expected_b.display().to_string()),
        "resumed queued run must bind to the relocated root B"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_workspace_pauses_queue_and_blocks_resume_without_fallback() {
    let roots = tempfile::tempdir().unwrap();
    let custom = roots.path().join("queued-project");
    std::fs::create_dir_all(&custom).unwrap();
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("第一轮完成")
            .with_delays(Duration::from_millis(800), Duration::ZERO),
        MockModelResponse::text("排队消息完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        mut rx,
        ..
    } = open_context();
    configure_model(&backend, &mock.base_url());

    let session = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session.id), Some(&custom))
        .expect("set custom workspace");

    let first = backend
        .submit_message("第一条消息".to_string())
        .expect("submit first");
    assert!(matches!(first, SubmitOutcomeView::Started { .. }));
    let second = backend
        .submit_message("排队消息".to_string())
        .expect("queue second");
    assert!(matches!(second, SubmitOutcomeView::Queued { .. }));

    // Remove the bound folder while the first run is active. Its already
    // captured workspace paths stay bound to the original root.
    std::fs::remove_dir_all(&custom).unwrap();
    let event = wait_event(&mut rx, Duration::from_secs(20), |event| {
        matches!(
            event,
            BackendEvent::Notice(notice)
                if notice.action == Some(NoticeAction::ChooseWorkspace)
        )
    })
    .await;
    match event {
        BackendEvent::Notice(notice) => {
            assert_eq!(notice.level, NoticeLevel::Warning);
            assert!(notice.message.contains("队列已暂停"), "{}", notice.message);
            assert!(
                notice.message.contains("工作区不可用"),
                "{}",
                notice.message
            );
        }
        _ => unreachable!(),
    }

    let snap = backend.snapshot();
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.id, session.id);
    assert!(current.queue_paused);
    assert_eq!(current.queue.len(), 1);
    assert!(current.active_run.is_none());
    assert_eq!(mock.request_count(), 1, "queued message must not dispatch");
    assert!(current.messages.iter().any(|m| m.content == "第一轮完成"));

    let err = backend
        .resume_queue(&session.id)
        .expect_err("resume must reject unavailable workspace");
    assert!(err.contains("工作区不可用"), "{err}");
    assert_eq!(mock.request_count(), 1);
    assert!(backend.snapshot().current.as_ref().unwrap().queue_paused);

    // Recreate the original root; the queued run resumes bound to it.
    std::fs::create_dir_all(&custom).unwrap();
    let expected = expected_root(&paths, &custom);
    backend.resume_queue(&session.id).expect("resume queue");
    let snap = wait_run_succeeded(&backend, "排队消息完成").await;
    let current = snap.current.as_ref().unwrap();
    assert!(current.queue.is_empty());
    assert!(!current.queue_paused);
    assert!(current.messages.iter().any(|m| m.content == "排队消息"));
    assert_eq!(mock.request_count(), 2);
    assert!(
        request_contains(&mock, 1, &expected.display().to_string()),
        "queued run must use the original session workspace root"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_run_stays_bound_to_original_workspace_after_folder_change() {
    let roots = tempfile::tempdir().unwrap();
    let custom_a = roots.path().join("active-a");
    let custom_b = roots.path().join("active-b");
    std::fs::create_dir_all(&custom_a).unwrap();
    std::fs::create_dir_all(&custom_b).unwrap();
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_write_active",
            "builtin__write_file",
            json!({"path": "active-only.txt", "content": "written-by-original-run"}),
        )])
        .with_delays(Duration::from_millis(600), Duration::ZERO),
        MockModelResponse::text("原工作区任务完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
        ..
    } = open_context();
    configure_model(&backend, &mock.base_url());

    let session = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session.id), Some(&custom_a))
        .expect("set workspace A");
    backend
        .submit_message("在 A 中写入文件".to_string())
        .expect("submit active run");

    // Change the active session's folder while the run is still streaming.
    let change = backend
        .set_session_workspace(Some(&session.id), Some(&custom_b))
        .expect("choose workspace B during active run");
    assert!(change.created_new);
    let new_session_id = change.session_id.clone();
    assert_ne!(new_session_id, session.id);
    assert_eq!(change.workspace.root, expected_root(&paths, &custom_b));

    // Return to the original session; its in-flight run must finish in A.
    backend
        .switch_session(&session.id)
        .expect("switch back to original");
    let snap = wait_run_succeeded(&backend, "原工作区任务完成").await;
    assert_eq!(snap.current.as_ref().unwrap().id, session.id);
    assert_eq!(
        snap.current.as_ref().unwrap().workspace.root,
        expected_root(&paths, &custom_a)
    );

    let written_in_a = expected_root(&paths, &custom_a).join("active-only.txt");
    assert_eq!(
        std::fs::read_to_string(&written_in_a).expect("write must land in original root A"),
        "written-by-original-run"
    );
    assert!(
        !expected_root(&paths, &custom_b)
            .join("active-only.txt")
            .exists(),
        "active run must never write into the newly selected root B"
    );
    assert_eq!(
        backend
            .snapshot()
            .current
            .as_ref()
            .unwrap()
            .tool_calls
            .len(),
        1
    );
    assert_eq!(
        backend.snapshot().current.as_ref().unwrap().tool_calls[0].phase,
        ToolPhase::Completed
    );
    assert!(request_contains(
        &mock,
        0,
        &expected_root(&paths, &custom_a).display().to_string()
    ));

    // The new session B kept its own empty history and workspace root.
    backend
        .switch_session(&new_session_id)
        .expect("switch to B");
    let snap = wait_snapshot(&backend, Duration::from_secs(2), |snap| {
        snap.active_session_id.as_deref() == Some(new_session_id.as_str())
    })
    .await;
    let b = snap.current.as_ref().unwrap();
    assert_eq!(b.workspace.root, expected_root(&paths, &custom_b));
    assert!(b.messages.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_named_relative_files_resolve_in_each_sessions_workspace_root() {
    let roots = tempfile::tempdir().unwrap();
    let custom_a = roots.path().join("same-a");
    let custom_b = roots.path().join("same-b");
    write_same_named_workspace_files(&custom_a, "alpha content");
    write_same_named_workspace_files(&custom_b, "beta content");
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_read_a",
            "builtin__read_file",
            json!({"path": "notes/shared.txt"}),
        )]),
        MockModelResponse::text("A读取完成"),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_read_b",
            "builtin__read_file",
            json!({"path": "notes/shared.txt"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_write_b",
            "builtin__write_file",
            json!({"path": "notes/shared.txt", "content": "beta updated"}),
        )]),
        MockModelResponse::text("B更新完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
        ..
    } = open_context();
    configure_model(&backend, &mock.base_url());

    let session_a = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session_a.id), Some(&custom_a))
        .expect("set workspace A");
    backend
        .submit_message("读取同名文件".to_string())
        .expect("submit A");
    let snap = wait_run_succeeded(&backend, "A读取完成").await;
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.tool_calls.len(), 1);
    assert_eq!(current.tool_calls[0].phase, ToolPhase::Completed);
    assert!(request_contains(&mock, 1, "alpha content"));
    assert!(!request_contains(&mock, 1, "beta content"));
    assert_eq!(
        std::fs::read_to_string(custom_a.join("notes/shared.txt")).unwrap(),
        "alpha content"
    );

    let change = backend
        .set_session_workspace(Some(&session_a.id), Some(&custom_b))
        .expect("choose workspace B");
    assert!(change.created_new);
    let session_b = change.session_id;
    backend
        .submit_message("更新同名文件".to_string())
        .expect("submit B");
    let snap = wait_run_succeeded(&backend, "B更新完成").await;
    let current = snap.current.as_ref().unwrap();
    assert_eq!(current.id, session_b);
    assert_eq!(current.workspace.root, expected_root(&paths, &custom_b));
    assert_eq!(current.tool_calls.len(), 2);
    assert!(
        current
            .tool_calls
            .iter()
            .all(|record| record.phase == ToolPhase::Completed)
    );
    assert!(request_contains(&mock, 3, "beta content"));
    assert!(!request_contains(&mock, 3, "alpha content"));
    assert!(request_contains(
        &mock,
        2,
        &expected_root(&paths, &custom_b).display().to_string()
    ));
    assert!(request_contains(&mock, 4, "beta updated"));
    assert_eq!(
        std::fs::read_to_string(custom_a.join("notes/shared.txt")).unwrap(),
        "alpha content",
        "session B edits must never touch session A's same-named file"
    );
    assert_eq!(
        std::fs::read_to_string(custom_b.join("notes/shared.txt")).unwrap(),
        "beta updated"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_root_propagates_to_prompt_paths_shell_and_protected_boundaries() {
    let roots = tempfile::tempdir().unwrap();
    let custom = roots.path().join("tool-workspace");
    std::fs::create_dir_all(&custom).unwrap();
    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
        ..
    } = open_context();
    let protected_file = paths.data_dir.join("forbidden-write.txt");
    let symlink_escape_created = create_dir_link(&paths.data_dir, &custom.join("escape"));
    let mut script = vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_write_rel",
            "builtin__write_file",
            json!({"path": "notes/a.txt", "content": "restricted-relative-content"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_read_rel",
            "builtin__shell",
            json!({"command": "Get-Content -Path notes/a.txt"}),
        )]),
        MockModelResponse::text("限制模式完成"),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_write_full_rel",
            "builtin__write_file",
            json!({"path": "notes/full.txt", "content": "full-access-relative"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_write_rel",
            "builtin__shell",
            json!({"command": "Set-Content -Path full-shell.txt -Value full-shell -Encoding utf8"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_protected_write",
            "builtin__write_file",
            json!({"path": protected_file.to_string_lossy(), "content": "must-not-write"}),
        )]),
    ];
    if symlink_escape_created {
        script.push(MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_protected_symlink_write",
            "builtin__write_file",
            json!({"path": "escape/forbidden-symlink.txt", "content": "must-not-write"}),
        )]));
    }
    script.push(MockModelResponse::text("完整模式完成"));
    let mock = MockModelServer::start(script).await;
    configure_model(&backend, &mock.base_url());
    let root_text = expected_root(&paths, &custom).display().to_string();

    let session = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session.id), Some(&custom))
        .expect("set custom workspace");
    backend.set_access_mode(AccessMode::Restricted).unwrap();
    backend
        .submit_message("限制模式写入并读取".to_string())
        .expect("submit restricted run");
    let snap = wait_run_succeeded(&backend, "限制模式完成").await;
    let current = snap.current.as_ref().unwrap();
    assert!(current.pending_approval.is_none());
    assert_eq!(current.tool_calls.len(), 2);
    assert!(
        current
            .tool_calls
            .iter()
            .all(|record| record.phase == ToolPhase::Completed),
        "{:?}",
        current.tool_calls
    );
    assert_eq!(
        std::fs::read_to_string(custom.join("notes/a.txt")).unwrap(),
        "restricted-relative-content"
    );
    assert!(request_contains(&mock, 0, &root_text));
    assert!(request_contains(&mock, 0, "Restricted"));
    assert!(
        request_contains(&mock, 2, "restricted-relative-content"),
        "shell cwd must resolve relative paths inside the custom root"
    );

    backend.set_access_mode(AccessMode::FullAccess).unwrap();
    backend
        .submit_message("完整模式写入并测试保护路径".to_string())
        .expect("submit full access run");
    let snap = wait_run_succeeded(&backend, "完整模式完成").await;
    let current = snap.current.as_ref().unwrap();
    assert!(current.pending_approval.is_none());
    let expected_tools = if symlink_escape_created { 4 } else { 3 };
    assert_eq!(
        current.tool_calls.len(),
        expected_tools,
        "{:?}",
        current.tool_calls
    );
    assert_eq!(current.tool_calls[0].tool_call_id, "call_write_full_rel");
    assert_eq!(current.tool_calls[0].phase, ToolPhase::Completed);
    assert_eq!(current.tool_calls[1].tool_call_id, "call_shell_write_rel");
    assert_eq!(current.tool_calls[1].phase, ToolPhase::Completed);
    assert_eq!(current.tool_calls[2].tool_call_id, "call_protected_write");
    assert_eq!(
        current.tool_calls[2].phase,
        ToolPhase::Denied,
        "protected data path must be denied even in FullAccess: {:?}",
        current.tool_calls[2]
    );
    if symlink_escape_created {
        assert_eq!(
            current.tool_calls[3].tool_call_id,
            "call_protected_symlink_write"
        );
        assert_eq!(
            current.tool_calls[3].phase,
            ToolPhase::Denied,
            "symlink into protected data must be denied: {:?}",
            current.tool_calls[3]
        );
        assert!(
            !paths.data_dir.join("forbidden-symlink.txt").exists(),
            "symlink escape must not write protected data"
        );
    }

    assert_eq!(
        std::fs::read_to_string(custom.join("notes/full.txt")).unwrap(),
        "full-access-relative"
    );
    assert_eq!(
        std::fs::read_to_string(custom.join("full-shell.txt"))
            .unwrap()
            .trim_start_matches('\u{feff}')
            .trim(),
        "full-shell"
    );
    assert!(
        !protected_file.exists(),
        "protected data path must not be written"
    );
    assert!(request_contains(&mock, 3, &root_text));
    assert!(request_contains(&mock, 3, "FullAccess"));
    let final_request = if symlink_escape_created { 7 } else { 6 };
    assert!(request_contains(
        &mock,
        final_request,
        &protected_file.display().to_string()
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_selection_rejects_protected_invalid_and_symlink_candidates() {
    let roots = tempfile::tempdir().unwrap();
    let custom = roots.path().join("valid-project");
    let subdir = roots.path().join("valid-subdir");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::create_dir_all(&subdir).unwrap();
    let file_path = roots.path().join("file.txt");
    std::fs::write(&file_path, "file").unwrap();

    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
        ..
    } = open_context();
    let session = backend.new_session().unwrap();
    backend
        .set_session_workspace(Some(&session.id), Some(&custom))
        .expect("set valid workspace");
    let baseline = backend.snapshot().workspace.clone();
    assert_eq!(baseline.root, expected_root(&paths, &custom));

    let mut candidates = vec![
        paths.home_dir.clone(),
        paths.data_dir.clone(),
        paths.home_dir.join("skills"),
        paths.home_dir.join("memory"),
        // Ancestor of the isolated Metis home directory.
        paths.home_dir.parent().expect("home parent").to_path_buf(),
        roots.path().join("missing"),
        file_path,
    ];

    #[cfg(windows)]
    let symlink_created =
        std::os::windows::fs::symlink_dir(&paths.data_dir, roots.path().join("data-link")).is_ok();
    #[cfg(unix)]
    let symlink_created =
        std::os::unix::fs::symlink(&paths.data_dir, roots.path().join("data-link")).is_ok();
    if symlink_created {
        candidates.push(roots.path().join("data-link"));
    }

    for candidate in candidates {
        let result = backend.set_session_workspace(Some(&session.id), Some(&candidate));
        assert!(
            result.is_err(),
            "candidate {} must be rejected",
            candidate.display()
        );
        let snap = backend.snapshot();
        assert_eq!(
            snap.workspace, baseline,
            "rejected selection must not mutate"
        );
        assert_eq!(snap.active_session_id.as_deref(), Some(session.id.as_str()));
    }
}
