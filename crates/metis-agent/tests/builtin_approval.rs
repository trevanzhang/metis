//! Built-in native tools + tiered async approval gate integration tests.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{MockModelResponse, MockModelServer, MockToolCall};
use metis_agent::contracts::{AppEvent, AppEventKind, AppPaths, RunStatus, ToolPhase, ToolReceipt};
use metis_agent::{
    AdapterConfig, AgentAdapter, ApprovalHandler, ApprovalRequest, MetisToolPolicy, ProviderConfig,
    RunRequest, builtin_tool_registrations,
};
use serde_json::json;
use tokio::sync::{Mutex, mpsc, oneshot};

struct TestApprovalHandler {
    requests: mpsc::UnboundedSender<ApprovalRequest>,
    decision: Mutex<Option<oneshot::Receiver<bool>>>,
}

impl TestApprovalHandler {
    fn new(
        decision: Option<oneshot::Receiver<bool>>,
    ) -> (Self, mpsc::UnboundedReceiver<ApprovalRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                requests: tx,
                decision: Mutex::new(decision),
            },
            rx,
        )
    }
}

#[async_trait]
impl ApprovalHandler for TestApprovalHandler {
    async fn request_approval(&self, request: ApprovalRequest) -> bool {
        let _ = self.requests.send(request);
        let receiver = self.decision.lock().await.take();
        match receiver {
            Some(receiver) => receiver.await.unwrap_or(false),
            None => false,
        }
    }
}

fn test_paths() -> (tempfile::TempDir, AppPaths) {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = AppPaths::from_home(dir.path());
    paths.ensure_directories().expect("dirs");
    (dir, paths)
}

fn provider(model: &MockModelServer) -> ProviderConfig {
    ProviderConfig::new(model.base_url(), "mock-model", "sk-test-secret-key")
        .expect("provider")
        .with_timeout(Duration::from_secs(5))
        .with_system_prompt("You are a test assistant.")
}

fn adapter(
    model: &MockModelServer,
    paths: &AppPaths,
    handler: Option<Arc<dyn ApprovalHandler>>,
) -> AgentAdapter {
    let policy = Arc::new(MetisToolPolicy::new(paths.clone()));
    let mut config =
        AdapterConfig::new(provider(model), policy).with_run_timeout(Duration::from_secs(10));
    for registration in builtin_tool_registrations(paths) {
        config = config.with_registration(registration);
    }
    if let Some(handler) = handler {
        config = config.with_approval_handler(handler);
    }
    AgentAdapter::new(config)
}

fn find_receipt(receipts: &[ToolReceipt], id: &str) -> ToolReceipt {
    receipts
        .iter()
        .find(|receipt| receipt.tool_call_id == id)
        .cloned()
        .unwrap_or_else(|| panic!("receipt {id} not found in {receipts:?}"))
}

fn drain_events(rx: &mut mpsc::UnboundedReceiver<AppEvent>) -> Vec<AppEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_write_and_read_are_auto_allowed_without_approval() {
    let (_dir, paths) = test_paths();
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_write",
            "builtin__write_file",
            json!({"path": "notes/demo.txt", "content": "hello builtin"}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_read",
            "builtin__read_file",
            json!({"path": "notes/demo.txt"}),
        )]),
        MockModelResponse::text("已完成写入和读取。"),
    ])
    .await;
    let (handler, mut approvals) = TestApprovalHandler::new(None);
    let adapter = adapter(&model, &paths, Some(Arc::new(handler)));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(
            RunRequest::new("sess-auto", "run-auto", "写一个文件并读回来"),
            tx,
        )
        .await
        .expect("run turn");
    let events = drain_events(&mut rx);
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(
        approvals.try_recv().is_err(),
        "auto-allowed builtin calls must not request approval"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, AppEventKind::ToolApprovalRequired { .. })),
        "no approval event expected"
    );
    assert_eq!(
        std::fs::read_to_string(paths.workspace_dir.join("notes/demo.txt")).unwrap(),
        "hello builtin"
    );
    assert_eq!(
        find_receipt(&outcome.receipts, "call_write").phase,
        ToolPhase::Completed
    );
    assert_eq!(
        find_receipt(&outcome.receipts, "call_read").phase,
        ToolPhase::Completed
    );

    let tool_names = model.request_tool_names(0);
    for expected in [
        "builtin__read_file",
        "builtin__write_file",
        "builtin__edit_file",
        "builtin__shell",
    ] {
        assert!(
            tool_names.contains(&expected.to_string()),
            "missing {expected} in {tool_names:?}"
        );
    }
    let third_request = model.request_body(2);
    assert!(
        third_request.to_string().contains("hello builtin"),
        "read result should be sent back to model"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_approve_executes_shell_exactly_once() {
    let (_dir, paths) = test_paths();
    let command = "Add-Content -Path approval-log.txt -Value approved-once";
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_approve",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("命令已执行。"),
    ])
    .await;
    let (decision_tx, decision_rx) = oneshot::channel();
    let (handler, mut approvals) = TestApprovalHandler::new(Some(decision_rx));
    let adapter = Arc::new(adapter(&model, &paths, Some(Arc::new(handler))));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = {
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            adapter
                .run_turn(
                    RunRequest::new("sess-approve", "run-approve", "写入日志"),
                    tx,
                )
                .await
        })
    };

    let request = tokio::time::timeout(Duration::from_secs(5), approvals.recv())
        .await
        .expect("approval request timeout")
        .expect("approval request");
    assert_eq!(request.session_id, "sess-approve");
    assert_eq!(request.run_id, "run-approve");
    assert_eq!(request.tool_call_id, "call_shell_approve");
    assert_eq!(request.server_name, "builtin");
    assert_eq!(request.tool_name, "shell");
    assert!(request.summary.contains(command));
    assert!(
        !paths.workspace_dir.join("approval-log.txt").exists(),
        "shell must not execute before approval"
    );
    let pending_events = drain_events(&mut rx);
    assert!(
        pending_events.iter().any(|event| matches!(
            &event.kind,
            AppEventKind::ToolApprovalRequired {
                tool_call_id,
                server_name,
                tool_name,
                summary,
            } if tool_call_id == "call_shell_approve"
                && server_name == "builtin"
                && tool_name == "shell"
                && summary.contains(command)
        )),
        "missing ToolApprovalRequired event in {pending_events:?}"
    );

    decision_tx.send(true).expect("send approval");
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run timeout")
        .expect("join")
        .expect("run_turn");
    let events = drain_events(&mut rx);
    assert_eq!(outcome.status, RunStatus::Succeeded, "{outcome:?}");
    assert_eq!(model.request_count(), 2);
    let log = std::fs::read_to_string(paths.workspace_dir.join("approval-log.txt")).unwrap();
    assert_eq!(
        log.lines().count(),
        1,
        "tool must execute exactly once: {log}"
    );
    assert_eq!(log.trim(), "approved-once");
    assert_eq!(
        find_receipt(&outcome.receipts, "call_shell_approve").phase,
        ToolPhase::Completed
    );
    let approval_count = pending_events
        .iter()
        .chain(events.iter())
        .filter(|event| matches!(event.kind, AppEventKind::ToolApprovalRequired { .. }))
        .count();
    assert_eq!(approval_count, 1, "approval event must be emitted once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_reject_does_not_execute_shell() {
    let (_dir, paths) = test_paths();
    let command = "Set-Content -Path rejected.txt -Value should-not-exist";
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_reject",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("已取消执行。"),
    ])
    .await;
    let (decision_tx, decision_rx) = oneshot::channel();
    let (handler, mut approvals) = TestApprovalHandler::new(Some(decision_rx));
    let adapter = Arc::new(adapter(&model, &paths, Some(Arc::new(handler))));
    let (tx, _rx) = mpsc::unbounded_channel();
    let task = {
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            adapter
                .run_turn(RunRequest::new("sess-reject", "run-reject", "不要写入"), tx)
                .await
        })
    };

    let request = tokio::time::timeout(Duration::from_secs(5), approvals.recv())
        .await
        .expect("approval request timeout")
        .expect("approval request");
    assert_eq!(request.tool_call_id, "call_shell_reject");
    decision_tx.send(false).expect("send rejection");
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run timeout")
        .expect("join")
        .expect("run_turn");
    assert_eq!(outcome.status, RunStatus::Succeeded, "{outcome:?}");
    assert!(!paths.workspace_dir.join("rejected.txt").exists());
    let receipt = find_receipt(&outcome.receipts, "call_shell_reject");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert_eq!(model.request_count(), 2);
    let second_request = model.request_body(1).to_string();
    assert!(
        second_request.contains("拒绝") || second_request.contains("denied"),
        "model should receive denial result: {second_request}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_approval_exits_cleanly_without_execution() {
    let (_dir, paths) = test_paths();
    let command = "Set-Content -Path cancelled.txt -Value should-not-exist";
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_cancel",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("不应到达这里。"),
    ])
    .await;
    // Decision receiver is withheld (kept alive) so the handler stays pending.
    let (decision_tx, decision_rx) = oneshot::channel();
    let (handler, mut approvals) = TestApprovalHandler::new(Some(decision_rx));
    let adapter = Arc::new(adapter(&model, &paths, Some(Arc::new(handler))));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = {
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            adapter
                .run_turn(RunRequest::new("sess-cancel", "run-cancel", "取消等待"), tx)
                .await
        })
    };

    let request = tokio::time::timeout(Duration::from_secs(5), approvals.recv())
        .await
        .expect("approval request timeout")
        .expect("approval request");
    assert_eq!(request.tool_call_id, "call_shell_cancel");
    assert!(adapter.cancel(), "cancel should target active run");
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("run should finish promptly after cancel")
        .expect("join")
        .expect("run_turn");
    drop(decision_tx);
    let events = drain_events(&mut rx);
    assert_eq!(outcome.status, RunStatus::Cancelled, "{outcome:?}");
    assert!(!paths.workspace_dir.join("cancelled.txt").exists());
    let receipt = find_receipt(&outcome.receipts, "call_shell_cancel");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert!(events.iter().any(|event| matches!(
        event.kind,
        AppEventKind::RunFinished {
            status: RunStatus::Cancelled,
            ..
        }
    )));
    for event in &events {
        if let AppEventKind::ToolFinished { receipt } = &event.kind {
            assert_eq!(receipt.tool_call_id, "call_shell_cancel");
            assert_eq!(receipt.phase, ToolPhase::Denied);
        }
    }
    assert_eq!(model.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finish_reason_length_skips_approval_and_execution() {
    let (_dir, paths) = test_paths();
    let command = "Set-Content -Path truncated.txt -Value should-not-exist";
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_length",
            "builtin__shell",
            json!({"command": command}),
        )])
        .with_finish_reason("length"),
        MockModelResponse::text("不应到达这里。"),
    ])
    .await;
    let (handler, mut approvals) = TestApprovalHandler::new(None);
    let adapter = adapter(&model, &paths, Some(Arc::new(handler)));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(RunRequest::new("sess-length", "run-length", "截断测试"), tx)
        .await
        .expect("run_turn");
    let events = drain_events(&mut rx);
    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.truncated);
    assert_eq!(model.request_count(), 1);
    assert!(
        approvals.try_recv().is_err(),
        "approval must not be requested"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, AppEventKind::ToolApprovalRequired { .. })),
        "no approval event on truncation"
    );
    assert!(!paths.workspace_dir.join("truncated.txt").exists());
    assert_eq!(
        find_receipt(&outcome.receipts, "call_shell_length").phase,
        ToolPhase::Denied
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_handler_require_approval_denies_without_execution() {
    let (_dir, paths) = test_paths();
    let command = "Set-Content -Path no-handler.txt -Value should-not-exist";
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_shell_no_handler",
            "builtin__shell",
            json!({"command": command}),
        )]),
        MockModelResponse::text("未执行。"),
    ])
    .await;
    let adapter = adapter(&model, &paths, None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(
            RunRequest::new("sess-no-handler", "run-no-handler", "直接拒绝"),
            tx,
        )
        .await
        .expect("run_turn");
    let events = drain_events(&mut rx);
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(!paths.workspace_dir.join("no-handler.txt").exists());
    assert_eq!(
        find_receipt(&outcome.receipts, "call_shell_no_handler").phase,
        ToolPhase::Denied
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, AppEventKind::ToolApprovalRequired { .. }))
    );
}
