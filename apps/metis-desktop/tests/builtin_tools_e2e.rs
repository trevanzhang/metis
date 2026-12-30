//! Desktop end-to-end coverage for native built-in tools and the async
//! approval gate: loopback MockModelServer + temporary AppPaths, no MCP.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer, MockToolCall};
use metis_core::{AccessMode, AppEvent, AppEventKind, AppPaths, RunStatus, ToolPhase};
use metis_desktop::backend::{
    Backend, BackendEvent, ModelSettingsInput, StateSnapshot, TranslationEvent,
};
use metis_desktop::credentials::{CredentialStore, MemoryCredentialStore};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-secret-123";

struct Context {
    _dir: TempDir,
    paths: AppPaths,
    backend: Backend,
    rx: UnboundedReceiver<BackendEvent>,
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
                    message.role == metis_core::MessageRole::Assistant
                        && message.content.contains(needle)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_readonly_shell_and_workspace_files_auto_allow_without_mcp() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_ro",
            "builtin__shell",
            json!({"command": "Get-Date"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_write_ws",
            "builtin__write_file",
            json!({"path": "notes/e2e.txt", "content": "hello from builtin write"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_read_ws",
            "builtin__read_file",
            json!({"path": "notes/e2e.txt"}),
        )]),
        MockModelResponse::text("内置工具调用完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("读取机器时间并保存读取一个工作区文件".to_string())
        .expect("submit message");
    let snap = wait_run_succeeded(&backend, "内置工具调用完成").await;
    let current = snap.current.as_ref().expect("current session");

    assert!(
        current.pending_approval.is_none(),
        "auto-allowed calls must not leave a pending approval"
    );
    assert_eq!(current.tool_calls.len(), 3, "{:?}", current.tool_calls);
    for record in &current.tool_calls {
        assert_eq!(record.server_name, "builtin");
        assert_eq!(record.phase, ToolPhase::Completed, "{record:?}");
    }
    assert_eq!(
        std::fs::read_to_string(paths.workspace_dir.join("notes/e2e.txt")).unwrap(),
        "hello from builtin write"
    );

    let requested = mock.request_tool_names(0);
    for expected in [
        "builtin__read_file",
        "builtin__write_file",
        "builtin__edit_file",
        "builtin__shell",
    ] {
        assert!(
            requested.contains(&expected.to_string()),
            "missing builtin tool {expected} in {requested:?}"
        );
    }
    assert!(
        !requested.iter().any(|name| name.starts_with("magpie__")),
        "no MCP tools should be advertised without MCP: {requested:?}"
    );
    assert_eq!(mock.request_count(), 4);
    assert!(
        mock.request_contains_text(3, "hello from builtin write"),
        "read_file result must be sent back to the model"
    );
    assert!(
        mock.request_contains_text(0, "builtin__shell"),
        "system prompt should mention builtin shell"
    );

    let meter = &current.meter;
    assert!(meter.message_count >= 2, "meter: {meter:?}");
    assert!(meter.estimated_chars > 0, "meter: {meter:?}");
    assert!(meter.estimated_tokens > 0, "meter: {meter:?}");
    assert!(meter.last_turn_ms.is_some(), "meter: {meter:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_readonly_shell_requires_approval_and_executes_after_resolve_true() {
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_file = outside.path().join("approval-probe.txt");
    let command = format!(
        "Set-Content -Path \"{}\" -Value 'approved-ok'",
        outside_file.display()
    );
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_approve_1",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("审批后执行完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        mut rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("写入审批测试文件".to_string())
        .expect("submit message");
    let approval_event = wait_event(&mut rx, Duration::from_secs(10), |event| {
        matches!(
            event,
            BackendEvent::App(AppEvent {
                kind: AppEventKind::ToolApprovalRequired { tool_call_id, .. },
                ..
            }) if tool_call_id == "call_approve_1"
        )
    })
    .await;
    let BackendEvent::App(AppEvent {
        kind:
            AppEventKind::ToolApprovalRequired {
                server_name,
                tool_name,
                summary,
                ..
            },
        ..
    }) = approval_event
    else {
        unreachable!();
    };
    assert_eq!(server_name, "builtin");
    assert_eq!(tool_name, "shell");
    assert!(summary.contains(&command), "summary: {summary}");
    assert!(
        summary.contains(&paths.workspace_dir.to_string_lossy().to_string()),
        "summary must include cwd: {summary}"
    );

    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.pending_approval.is_some()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::WaitingApproval)
        })
    })
    .await;
    let current = snap.current.as_ref().expect("current");
    let pending = current.pending_approval.clone().expect("pending approval");
    assert_eq!(pending.tool_call_id, "call_approve_1");
    assert_eq!(pending.server_name, "builtin");
    assert_eq!(pending.tool_name, "shell");
    assert_eq!(pending.display_name(), "builtin__shell");
    assert!(pending.summary.contains(&command));
    assert!(
        !outside_file.exists(),
        "non-readonly shell must not execute before approval"
    );
    let session_id = snap.active_session_id.clone().expect("active session");
    let run_id = current
        .active_run
        .as_ref()
        .map(|run| run.id.clone())
        .or_else(|| current.latest_run.as_ref().map(|run| run.id.clone()))
        .expect("run");

    backend
        .resolve_approval(&session_id, "call_approve_1", true)
        .expect("approve");
    assert!(
        backend
            .resolve_approval(&session_id, "call_approve_1", true)
            .is_err(),
        "resolving the same approval twice must fail"
    );
    let snap = wait_run_succeeded(&backend, "审批后执行完成").await;
    let current = snap.current.as_ref().expect("current after approval");
    assert!(current.pending_approval.is_none());
    let record = current
        .tool_calls
        .iter()
        .find(|record| record.tool_call_id == "call_approve_1")
        .expect("tool call record");
    assert_eq!(record.run_id, run_id);
    assert_eq!(record.server_name, "builtin");
    assert_eq!(record.tool_name, "shell");
    assert_eq!(record.phase, ToolPhase::Completed);
    // Receipt / event phase must have passed through WaitingApproval.
    let approval_events = snap
        .current
        .as_ref()
        .map(|cur| {
            cur.tool_calls
                .iter()
                .filter(|record| record.tool_call_id == "call_approve_1")
                .count()
        })
        .unwrap_or(0);
    assert_eq!(approval_events, 1, "exactly one tool call record");
    let content = std::fs::read_to_string(&outside_file).unwrap();
    assert_eq!(content.trim(), "approved-ok");
    assert_eq!(mock.request_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_shell_approval_does_not_execute_and_model_continues() {
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_file = outside.path().join("rejected-probe.txt");
    let command = format!(
        "Set-Content -Path \"{}\" -Value 'should-not-exist'",
        outside_file.display()
    );
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_reject_1",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("已拒绝执行该命令"),
    ])
    .await;
    let Context {
        _dir,
        paths: _,
        backend,
        mut rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("执行一个会被拒绝的命令".to_string())
        .expect("submit message");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current
            .as_ref()
            .is_some_and(|cur| cur.pending_approval.is_some())
    })
    .await;
    let session_id = snap.active_session_id.clone().expect("active session");
    let pending = snap
        .current
        .as_ref()
        .and_then(|cur| cur.pending_approval.clone())
        .expect("pending");
    assert_eq!(pending.tool_call_id, "call_reject_1");
    assert!(!outside_file.exists());

    backend
        .resolve_approval(&session_id, "call_reject_1", false)
        .expect("reject");
    let snap = wait_run_succeeded(&backend, "已拒绝执行该命令").await;
    let current = snap.current.as_ref().expect("current");
    assert!(current.pending_approval.is_none());
    assert!(
        !outside_file.exists(),
        "rejected command must never execute"
    );
    let record = current
        .tool_calls
        .iter()
        .find(|record| record.tool_call_id == "call_reject_1")
        .expect("tool call record");
    assert_eq!(record.phase, ToolPhase::Denied);
    assert_eq!(mock.request_count(), 2);
    let saw_denied = wait_event(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            BackendEvent::App(AppEvent {
                kind: AppEventKind::ToolFinished { receipt },
                ..
            }) if receipt.tool_call_id == "call_reject_1" && receipt.phase == ToolPhase::Denied
        )
    })
    .await;
    assert!(matches!(saw_denied, BackendEvent::App(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_sessions_keeps_background_run_waiting_approval() {
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_file = outside.path().join("background-probe.txt");
    let command = format!(
        "Set-Content -Path \"{}\" -Value 'from-background'",
        outside_file.display()
    );
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_bg_1",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("后台会话执行完成"),
    ])
    .await;
    let Context {
        _dir,
        paths: _,
        backend,
        rx: _rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("后台等待审批".to_string())
        .expect("submit");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current
            .as_ref()
            .is_some_and(|cur| cur.pending_approval.is_some())
    })
    .await;
    let origin_session = snap.active_session_id.clone().expect("origin session");
    let tool_call_id = snap
        .current
        .as_ref()
        .and_then(|cur| cur.pending_approval.as_ref())
        .map(|pending| pending.tool_call_id.clone())
        .expect("pending tool call");

    let other = backend.new_session().expect("new session");
    let snap = wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.active_session_id.as_deref() == Some(other.id.as_str())
    })
    .await;
    let other_current = snap.current.as_ref().expect("other current");
    assert!(
        other_current.pending_approval.is_none(),
        "pending approval belongs to the original session"
    );
    let origin_summary = snap
        .sessions
        .iter()
        .find(|summary| summary.id == origin_session)
        .expect("origin summary");
    assert_eq!(origin_summary.status, Some(RunStatus::WaitingApproval));
    assert!(
        !outside_file.exists(),
        "background run must stay paused waiting approval"
    );

    backend
        .switch_session(&origin_session)
        .expect("switch back");
    let snap = wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.active_session_id.as_deref() == Some(origin_session.as_str())
            && snap
                .current
                .as_ref()
                .is_some_and(|cur| cur.pending_approval.is_some())
    })
    .await;
    assert_eq!(
        snap.current
            .as_ref()
            .and_then(|cur| cur.pending_approval.as_ref())
            .map(|pending| pending.tool_call_id.as_str()),
        Some(tool_call_id.as_str())
    );
    backend
        .resolve_approval(&origin_session, &tool_call_id, true)
        .expect("approve background run");
    let snap = wait_run_succeeded(&backend, "后台会话执行完成").await;
    assert_eq!(
        snap.active_session_id.as_deref(),
        Some(origin_session.as_str())
    );
    let content = std::fs::read_to_string(&outside_file).unwrap();
    assert_eq!(content.trim(), "from-background");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_sessions_and_cancelling_pending_approval_clears_it() {
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_file = outside.path().join("cancel-probe.txt");
    let command = format!(
        "Set-Content -Path \"{}\" -Value 'should-not-exist'",
        outside_file.display()
    );
    let mock = MockModelServer::start(vec![MockModelResponse::tool_calls(vec![
        MockToolCall::new(
            "call_cancel_1",
            "builtin__shell",
            json!({"command": command}),
        ),
    ])])
    .await;
    let Context {
        _dir,
        paths: _,
        backend,
        rx: _rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("取消等待审批".to_string())
        .expect("submit");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current
            .as_ref()
            .is_some_and(|cur| cur.pending_approval.is_some())
    })
    .await;
    let session_id = snap.active_session_id.clone().expect("session");
    backend.cancel_active(&session_id).expect("cancel active");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur.pending_approval.is_none()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::Cancelled)
        })
    })
    .await;
    assert!(
        !outside_file.exists(),
        "cancelled approval must never execute"
    );
    assert!(
        backend
            .resolve_approval(&session_id, "call_cancel_1", true)
            .is_err(),
        "approval after cancellation must fail"
    );
    let _ = snap;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_translation_exposes_no_builtin_tools() {
    let mock = MockModelServer::start(vec![
        MockModelResponse::text("普通聊天回答"),
        MockModelResponse::text("独立翻译结果"),
    ])
    .await;
    let Context {
        _dir,
        paths: _paths,
        backend,
        mut rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());

    backend
        .submit_message("你好".to_string())
        .expect("submit chat");
    wait_run_succeeded(&backend, "普通聊天回答").await;
    assert_eq!(mock.request_count(), 1);
    let chat_tools = mock.request_tool_names(0);
    assert!(chat_tools.contains(&"builtin__read_file".to_string()));
    assert!(chat_tools.contains(&"builtin__shell".to_string()));

    backend
        .start_translation("Translate this".to_string())
        .expect("start translation");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "translation timeout");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(BackendEvent::Translation(TranslationEvent::Finished { ok, .. }))) => {
                assert!(ok, "translation should succeed");
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("backend channel closed"),
            Err(_) => panic!("translation timeout"),
        }
    }
    assert_eq!(mock.request_count(), 2);
    let translation_tools = mock.request_tool_names(1);
    assert!(
        translation_tools.is_empty(),
        "translation must expose zero tools, got {translation_tools:?}"
    );
    for forbidden in [
        "builtin__read_file",
        "builtin__write_file",
        "builtin__edit_file",
        "builtin__shell",
    ] {
        assert!(
            !mock.request_contains_text(1, forbidden),
            "translation request must not mention {forbidden}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_composite_hardware_query_runs_without_approval() {
    let command = "Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores | Format-List; Get-CimInstance Win32_OperatingSystem | Select-Object Caption; Get-CimInstance Win32_DiskDrive | Select-Object Model,Size";
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_hw_query",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("硬件查询完成"),
    ])
    .await;
    let Context {
        _dir,
        paths: _paths,
        backend,
        mut rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());
    assert_eq!(backend.access_mode(), AccessMode::Restricted);
    assert_eq!(backend.snapshot().access_mode, AccessMode::Restricted);

    backend
        .submit_message("查询处理器、显卡与操作系统配置".to_string())
        .expect("submit message");
    let snap = wait_run_succeeded(&backend, "硬件查询完成").await;
    let current = snap.current.as_ref().expect("current session");
    assert!(
        current.pending_approval.is_none(),
        "composite read-only PowerShell query must not ask for approval"
    );
    assert_eq!(current.tool_calls.len(), 1, "{:?}", current.tool_calls);
    assert_eq!(current.tool_calls[0].phase, ToolPhase::Completed);
    assert_eq!(snap.access_mode, AccessMode::Restricted);
    assert_eq!(mock.request_count(), 2);

    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(
                event,
                BackendEvent::App(AppEvent {
                    kind: AppEventKind::ToolApprovalRequired { .. },
                    ..
                })
            ),
            "unexpected approval event in Restricted read-only query: {event:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_access_outside_workspace_command_runs_without_approval() {
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_file = outside.path().join("full-access-probe.txt");
    let command = format!(
        "Set-Content -Path \"{}\" -Value 'full-access-ok'",
        outside_file.display()
    );
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_full_access",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("完全访问执行完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        mut rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());
    backend
        .set_access_mode(AccessMode::FullAccess)
        .expect("switch to full access");
    assert_eq!(backend.access_mode(), AccessMode::FullAccess);
    assert_eq!(backend.snapshot().access_mode, AccessMode::FullAccess);

    backend
        .submit_message("写入工作区外的文件".to_string())
        .expect("submit message");
    let snap = wait_run_succeeded(&backend, "完全访问执行完成").await;
    let current = snap.current.as_ref().expect("current session");
    assert!(current.pending_approval.is_none());
    assert_eq!(current.tool_calls.len(), 1, "{:?}", current.tool_calls);
    assert_eq!(current.tool_calls[0].phase, ToolPhase::Completed);
    assert_eq!(
        std::fs::read_to_string(&outside_file).unwrap().trim(),
        "full-access-ok"
    );
    let config_text = std::fs::read_to_string(paths.config_path()).unwrap();
    assert!(
        config_text.contains("access_mode = \"full_access\""),
        "config.toml must persist full_access: {config_text}"
    );
    assert_eq!(mock.request_count(), 2);
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(
                event,
                BackendEvent::App(AppEvent {
                    kind: AppEventKind::ToolApprovalRequired { .. },
                    ..
                })
            ),
            "unexpected approval event in FullAccess: {event:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_switch_to_full_access_immediately_allows_and_persists() {
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_file = outside.path().join("switch-full-access-probe.txt");
    let command = format!(
        "Set-Content -Path \"{}\" -Value 'switched-ok'",
        outside_file.display()
    );
    let mock = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_switch_full",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("切换完全访问后完成"),
    ])
    .await;
    let Context {
        _dir,
        paths,
        backend,
        rx: _rx,
    } = open_context();
    configure_model(&backend, &mock.base_url());
    assert_eq!(backend.access_mode(), AccessMode::Restricted);

    backend
        .submit_message("等待越界确认".to_string())
        .expect("submit message");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.current.as_ref().is_some_and(|cur| {
            cur.pending_approval.is_some()
                && cur
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.status == RunStatus::WaitingApproval)
        })
    })
    .await;
    let pending = snap
        .current
        .as_ref()
        .and_then(|cur| cur.pending_approval.clone())
        .expect("pending approval");
    assert_eq!(pending.tool_call_id, "call_switch_full");
    assert_eq!(pending.tool_name, "shell");
    assert!(pending.summary.contains(&command));
    assert!(!outside_file.exists());

    // Same call the approval card's 「切到完全访问」 button performs.
    backend
        .set_access_mode(AccessMode::FullAccess)
        .expect("switch to full access from approval card");
    let snap = wait_run_succeeded(&backend, "切换完全访问后完成").await;
    let current = snap.current.as_ref().expect("current session");
    assert!(
        current.pending_approval.is_none(),
        "switching to FullAccess must approve pending calls immediately"
    );
    let record = current
        .tool_calls
        .iter()
        .find(|record| record.tool_call_id == "call_switch_full")
        .expect("tool call record");
    assert_eq!(record.phase, ToolPhase::Completed);
    assert_eq!(
        std::fs::read_to_string(&outside_file).unwrap().trim(),
        "switched-ok"
    );
    assert_eq!(snap.access_mode, AccessMode::FullAccess);
    assert_eq!(backend.access_mode(), AccessMode::FullAccess);
    let config_text = std::fs::read_to_string(paths.config_path()).unwrap();
    assert!(
        config_text.contains("access_mode = \"full_access\""),
        "config.toml must persist full_access: {config_text}"
    );
}
