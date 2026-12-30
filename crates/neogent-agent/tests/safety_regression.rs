//! Countable regression suite for Phase 1B execution-safety requirements.
//!
//! Every scenario runs against local loopback mock servers and asserts exact
//! server-side request/tool call counts.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{MockMcpServer, MockModelResponse, MockModelServer, MockToolCall, ToolBehavior};
use neogent_agent::contracts::{
    AppEvent, AppEventKind, RunStatus, ToolPhase, ToolPolicyDecision, ToolReceipt,
};
use neogent_agent::{
    AdapterConfig, AdapterError, AgentAdapter, McpServerConfig, McpService, McpStatus,
    ProviderConfig, ReadOnlyToolPolicy, RunRequest, TargetScope, ToolInvocation, ToolPolicy,
};
use serde_json::json;
use tokio::sync::mpsc;
use yoagent::{AgentTool, Content, ToolContext, ToolError, ToolResult};

const MODEL_API_KEY: &str = "sk-test-secret-key";

fn test_provider(model: &MockModelServer) -> ProviderConfig {
    ProviderConfig::new(model.base_url(), "mock-model", MODEL_API_KEY)
        .expect("valid provider config")
        .with_timeout(Duration::from_secs(5))
        .with_system_prompt("You are a test assistant.")
}

fn build_adapter(
    model: &MockModelServer,
    policy: Arc<dyn ToolPolicy>,
    services: Vec<Arc<McpService>>,
) -> AgentAdapter {
    let mut config =
        AdapterConfig::new(test_provider(model), policy).with_run_timeout(Duration::from_secs(10));
    for service in services {
        config = config.with_mcp_service(service);
    }
    AgentAdapter::new(config)
}

async fn connect_service(policy: Arc<dyn ToolPolicy>, mcp: &MockMcpServer) -> Arc<McpService> {
    let service = Arc::new(McpService::new(policy));
    let report = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect mock MCP server");
    assert_eq!(report.status, McpStatus::Connected, "report: {report:?}");
    let allowed: BTreeSet<String> = report.allowed_tools.into_iter().collect();
    assert_eq!(
        allowed,
        BTreeSet::from(["web_fetch".to_string(), "web_search".to_string()])
    );
    service
}

async fn run_collect(
    adapter: &AgentAdapter,
    session_id: &str,
    run_id: &str,
    prompt: &str,
) -> (neogent_agent::RunOutcome, Vec<AppEvent>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(RunRequest::new(session_id, run_id, prompt), tx)
        .await
        .expect("run_turn succeeds");
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (outcome, events)
}

fn assert_event_invariants(events: &[AppEvent], session_id: &str, run_id: &str) {
    assert!(!events.is_empty(), "events must not be empty");
    assert!(matches!(
        events.first().unwrap().kind,
        AppEventKind::RunStarted
    ));
    assert!(matches!(
        events.last().unwrap().kind,
        AppEventKind::RunFinished { .. }
    ));
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.session_id, session_id);
        assert_eq!(event.run_id, run_id);
        assert_eq!(event.seq, (index + 1) as u64, "event seq must be monotonic");
    }
}

fn finished_receipts(events: &[AppEvent]) -> Vec<ToolReceipt> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            AppEventKind::ToolFinished { receipt } => Some(receipt.clone()),
            _ => None,
        })
        .collect()
}

fn requested_ids(events: &[AppEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            AppEventKind::ToolRequested { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect()
}

fn truncated_reasons(events: &[AppEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            AppEventKind::RunTruncated { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

fn sources_count(events: &[AppEvent]) -> usize {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            AppEventKind::SourcesAttached { sources } => Some(sources.len()),
            _ => None,
        })
        .sum()
}

fn find_receipt(receipts: &[ToolReceipt], id: &str) -> ToolReceipt {
    receipts
        .iter()
        .find(|receipt| receipt.tool_call_id == id)
        .cloned()
        .unwrap_or_else(|| panic!("receipt for {id} not found in {receipts:?}"))
}

async fn wait_until(mut condition: impl FnMut() -> bool, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if condition() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {label}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------------------
// Required row 1: normal tool call, complete args, authorized
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_tool_call_executes_once_and_receipt_matches_id() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_ok_1",
            "magpie__web_search",
            json!({"query": "rust", "max_results": 2}),
        )]),
        MockModelResponse::text("最终答案：Rust 由社区维护。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-1", "run-1", "请搜索 Rust 并总结").await;
    assert_event_invariants(&events, "sess-1", "run-1");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(!outcome.truncated);
    assert!(
        outcome
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("最终答案")
    );
    assert_eq!(
        model.request_count(),
        2,
        "one tool turn + one final answer turn"
    );
    assert_eq!(
        mcp.calls_for("web_search").len(),
        1,
        "allowed tool executes exactly once"
    );
    assert_eq!(mcp.total_calls(), 1);
    let call = &mcp.calls_for("web_search")[0];
    assert_eq!(call.arguments["query"], "rust");
    assert_eq!(call.arguments["max_results"], 2);
    assert_eq!(
        call.header("authorization"),
        None,
        "no credential was configured for MCP"
    );

    let receipt = find_receipt(&outcome.receipts, "call_ok_1");
    assert_eq!(receipt.server_name, "magpie");
    assert_eq!(receipt.tool_name, "web_search");
    assert_eq!(receipt.phase, ToolPhase::Completed);
    assert!(receipt.verifiable);
    assert!(!receipt.summary.clone().unwrap_or_default().is_empty());

    let finished = finished_receipts(&events);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].tool_call_id, "call_ok_1");
    assert_eq!(finished[0].phase, ToolPhase::Completed);

    assert_eq!(requested_ids(&events), vec!["call_ok_1".to_string()]);
    let redacted_event = events
        .iter()
        .find_map(|event| match &event.kind {
            AppEventKind::ToolRequested {
                redacted_args,
                tool_call_id,
                server_name,
                tool_name,
            } if tool_call_id == "call_ok_1" => Some((
                redacted_args.clone(),
                server_name.clone(),
                tool_name.clone(),
            )),
            _ => None,
        })
        .expect("ToolRequested event");
    assert_eq!(redacted_event.1, "magpie");
    assert_eq!(redacted_event.2, "web_search");
    assert!(
        redacted_event.0.contains("redacted"),
        "redacted args: {}",
        redacted_event.0
    );
    assert!(
        !redacted_event.0.contains("\"rust\""),
        "query text must be redacted"
    );

    assert_eq!(
        sources_count(&events),
        2,
        "web_search results become SourcesAttached"
    );

    let streamed_text: String = events
        .iter()
        .filter_map(|event| match &event.kind {
            AppEventKind::TextDelta { delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(streamed_text.contains("最终答案"));

    // Model request payload contains only whitelisted tools.
    for index in 0..2 {
        let names: BTreeSet<String> = model.request_tool_names(index).into_iter().collect();
        assert_eq!(
            names,
            BTreeSet::from([
                "magpie__web_fetch".to_string(),
                "magpie__web_search".to_string()
            ])
        );
    }
    let requests = model.requests();
    let auth = requests[0].header("authorization").unwrap_or_default();
    assert_eq!(auth, format!("Bearer {MODEL_API_KEY}"));
}

// ---------------------------------------------------------------------------
// Required row 2: finish_reason=length, even with complete {} arguments
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn length_truncation_with_complete_empty_object_executes_zero_and_stops_loop() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::raw(
            "call_len_empty",
            "magpie__web_search",
            "{}",
        )])
        .with_finish_reason("length"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-len", "run-len", "触发截断").await;
    assert_event_invariants(&events, "sess-len", "run-len");

    assert_eq!(
        mcp.total_calls(),
        0,
        "truncated response must dispatch zero tools"
    );
    assert_eq!(
        model.request_count(),
        1,
        "truncated turn must not issue a follow-up model request"
    );
    assert!(outcome.truncated);
    assert_eq!(outcome.status, RunStatus::Failed);
    let truncation_reason = outcome.truncation_reason.clone().unwrap_or_default();
    assert!(
        truncation_reason.contains("length") || truncation_reason.contains("截断"),
        "reason: {truncation_reason}"
    );
    let reasons = truncated_reasons(&events);
    assert!(!reasons.is_empty(), "RunTruncated event expected");
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("length") || reason.contains("截断")),
        "reasons: {reasons:?}"
    );
    let receipt = find_receipt(&outcome.receipts, "call_len_empty");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert!(receipt.verifiable);
    assert!(
        receipt
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("length")
            || receipt
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("截断")
    );
    let finished = finished_receipts(&events);
    assert!(
        finished
            .iter()
            .any(|receipt| receipt.tool_call_id == "call_len_empty"
                && receipt.phase == ToolPhase::Denied)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn length_truncation_with_valid_complete_arguments_still_denies() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_len_valid",
            "magpie__web_search",
            json!({"query": "rust"}),
        )])
        .with_finish_reason("length"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-len2", "run-len2", "触发截断").await;
    assert_eq!(mcp.total_calls(), 0);
    assert_eq!(model.request_count(), 1);
    assert!(outcome.truncated);
    assert_eq!(outcome.status, RunStatus::Failed);
    let receipt = find_receipt(&outcome.receipts, "call_len_valid");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert!(!truncated_reasons(&events).is_empty());
}

// ---------------------------------------------------------------------------
// Required row 3: invalid args, unknown/non-ToolUse stop reason, user denial,
// cancel before dispatch
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_arguments_schema_violation_executes_zero_with_specific_reason() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_bad_args",
            "magpie__web_search",
            json!({"max_results": 2}),
        )]),
        MockModelResponse::text("参数有误，未执行搜索。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-3a", "run-3a", "无效参数").await;
    assert_eq!(mcp.total_calls(), 0);
    assert_eq!(model.request_count(), 2);
    assert_eq!(outcome.status, RunStatus::Succeeded);
    let receipt = find_receipt(&outcome.receipts, "call_bad_args");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert!(receipt.verifiable);
    let error = receipt.error.unwrap_or_default();
    assert!(error.contains("invalid arguments"), "error: {error}");
    assert!(
        error.contains("query"),
        "error should name the missing field: {error}"
    );
    assert!(
        finished_receipts(&events)
            .iter()
            .any(|r| r.tool_call_id == "call_bad_args" && r.phase == ToolPhase::Denied)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_json_arguments_execute_zero_and_report_failure() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::raw(
            "call_bad_json",
            "magpie__web_search",
            "{\"query\":",
        )]),
        MockModelResponse::text("工具参数无法解析，未执行搜索。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-3b", "run-3b", "残缺参数").await;
    assert_eq!(mcp.total_calls(), 0);
    assert_eq!(model.request_count(), 2);
    let receipt = find_receipt(&outcome.receipts, "call_bad_json");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    let error = receipt.error.unwrap_or_default();
    assert!(!error.is_empty(), "specific reason expected");
    assert!(
        error.contains("parse") || error.contains("arguments") || error.contains("JSON"),
        "error: {error}"
    );
    assert!(
        finished_receipts(&events)
            .iter()
            .any(|r| r.tool_call_id == "call_bad_json" && r.phase == ToolPhase::Denied)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_tool_use_stop_reason_denies_tool_and_stops_followup_request() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_refused",
            "magpie__web_search",
            json!({"query": "rust"}),
        )])
        .with_finish_reason("content_filter"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-3c", "run-3c", "非法停止原因").await;
    assert_eq!(mcp.total_calls(), 0);
    assert_eq!(
        model.request_count(),
        1,
        "no follow-up request after non-ToolUse response"
    );
    assert!(outcome.truncated);
    assert_eq!(outcome.status, RunStatus::Failed);
    let reasons = truncated_reasons(&events);
    assert!(
        reasons.iter().any(|reason| reason.contains("refusal")),
        "reasons: {reasons:?}"
    );
    let receipt = find_receipt(&outcome.receipts, "call_refused");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    let error = receipt.error.unwrap_or_default();
    assert!(error.contains("refusal"), "error: {error}");
}

struct RequireApprovalPolicy {
    inner: ReadOnlyToolPolicy,
}

impl ToolPolicy for RequireApprovalPolicy {
    fn decide(&self, invocation: &ToolInvocation) -> ToolPolicyDecision {
        if invocation.tool_name == "web_search" {
            ToolPolicyDecision::RequireApproval {
                summary: "web_search requires explicit user approval".to_string(),
            }
        } else {
            self.inner.decide(invocation)
        }
    }

    fn is_allowed_for_model(&self, server_name: &str, tool_name: &str) -> bool {
        self.inner.is_allowed_for_model(server_name, tool_name)
    }

    fn whitelist_for(&self, server_name: &str) -> Vec<String> {
        self.inner.whitelist_for(server_name)
    }

    fn name(&self) -> &str {
        "require-approval-test"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_not_granted_denies_tool_with_zero_calls() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_approval",
            "magpie__web_search",
            json!({"query": "rust"}),
        )]),
        MockModelResponse::text("需要批准，未执行搜索。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(RequireApprovalPolicy {
        inner: ReadOnlyToolPolicy::default(),
    });
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-3d", "run-3d", "需要批准").await;
    assert_eq!(mcp.total_calls(), 0);
    let receipt = find_receipt(&outcome.receipts, "call_approval");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert!(receipt.verifiable);
    let error = receipt.error.unwrap_or_default();
    assert!(
        error.contains("批准") || error.contains("approval"),
        "error: {error}"
    );
    assert!(
        finished_receipts(&events)
            .iter()
            .any(|r| r.tool_call_id == "call_approval" && r.phase == ToolPhase::Denied)
    );
}

struct SlowAllowPolicy {
    inner: ReadOnlyToolPolicy,
    entered: Arc<AtomicBool>,
    delay: Duration,
}

impl ToolPolicy for SlowAllowPolicy {
    fn decide(&self, invocation: &ToolInvocation) -> ToolPolicyDecision {
        self.entered.store(true, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.inner.decide(invocation)
    }

    fn is_allowed_for_model(&self, server_name: &str, tool_name: &str) -> bool {
        self.inner.is_allowed_for_model(server_name, tool_name)
    }

    fn whitelist_for(&self, server_name: &str) -> Vec<String> {
        self.inner.whitelist_for(server_name)
    }

    fn name(&self) -> &str {
        "slow-allow-test"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_before_dispatch_denies_tool_with_zero_calls() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![MockModelResponse::tool_calls(vec![
        MockToolCall::new(
            "call_pre_cancel",
            "magpie__web_search",
            json!({"query": "rust"}),
        ),
    ])])
    .await;
    let entered = Arc::new(AtomicBool::new(false));
    let policy: Arc<dyn ToolPolicy> = Arc::new(SlowAllowPolicy {
        inner: ReadOnlyToolPolicy::default(),
        entered: Arc::clone(&entered),
        delay: Duration::from_millis(250),
    });
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = Arc::new(build_adapter(&model, policy, vec![service]));

    let (tx, mut rx) = mpsc::unbounded_channel();
    let runner = Arc::clone(&adapter);
    let task = tokio::spawn(async move {
        runner
            .run_turn(RunRequest::new("sess-3e", "run-3e", "派发前取消"), tx)
            .await
    });
    wait_until(|| entered.load(Ordering::SeqCst), "policy decide to start").await;
    assert!(adapter.cancel(), "active run should accept cancel");
    let outcome = task.await.expect("run task joins").expect("run_turn ok");
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }

    assert_eq!(
        mcp.total_calls(),
        0,
        "cancelled call must not be dispatched"
    );
    assert_eq!(model.request_count(), 1);
    assert_eq!(outcome.status, RunStatus::Cancelled);
    let receipt = find_receipt(&outcome.receipts, "call_pre_cancel");
    assert_eq!(receipt.phase, ToolPhase::Denied);
    assert!(receipt.verifiable);
    let error = receipt.error.unwrap_or_default();
    assert!(error.contains("取消"), "error: {error}");
    assert!(
        finished_receipts(&events)
            .iter()
            .any(|r| r.tool_call_id == "call_pre_cancel" && r.phase == ToolPhase::Denied)
    );
}

// ---------------------------------------------------------------------------
// Required row 4: two independent read-only calls, one allowed, one denied
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_round_two_calls_one_allowed_one_denied_keep_independent_receipts() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![
            MockToolCall::new(
                "call_allowed",
                "magpie__web_search",
                json!({"query": "rust", "max_results": 1}),
            ),
            MockToolCall::new("call_denied", "magpie__web_fetch", json!({})),
        ]),
        MockModelResponse::text("已使用获准的搜索回答。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, policy, vec![service]);

    let (outcome, events) = run_collect(&adapter, "sess-4", "run-4", "同轮双工具").await;
    assert_eq!(
        mcp.calls_count("web_search"),
        1,
        "allowed call executes once"
    );
    assert_eq!(
        mcp.calls_count("web_fetch"),
        0,
        "denied call must not execute"
    );
    assert_eq!(mcp.total_calls(), 1);
    assert_eq!(model.request_count(), 2);
    assert_eq!(outcome.status, RunStatus::Succeeded);

    let allowed = find_receipt(&outcome.receipts, "call_allowed");
    assert_eq!(allowed.phase, ToolPhase::Completed);
    assert!(allowed.verifiable);
    let denied = find_receipt(&outcome.receipts, "call_denied");
    assert_eq!(denied.phase, ToolPhase::Denied);
    assert!(denied.verifiable);
    let error = denied.error.unwrap_or_default();
    assert!(error.contains("invalid arguments"), "error: {error}");
    assert!(error.contains("url"), "error: {error}");

    let requested = requested_ids(&events);
    assert!(requested.contains(&"call_allowed".to_string()));
    assert!(requested.contains(&"call_denied".to_string()));
    let finished = finished_receipts(&events);
    assert!(
        finished
            .iter()
            .any(|r| r.tool_call_id == "call_allowed" && r.phase == ToolPhase::Completed)
    );
    assert!(
        finished
            .iter()
            .any(|r| r.tool_call_id == "call_denied" && r.phase == ToolPhase::Denied)
    );
}

// ---------------------------------------------------------------------------
// Required row 5: executed then receipt lost / cancelled, no replay on reconnect
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_response_marks_unknown_and_reconnect_never_replays_same_id() {
    let mcp = MockMcpServer::start().await;
    mcp.set_behavior("web_search", ToolBehavior::DropConnection);
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_drop",
            "magpie__web_search",
            json!({"query": "lost"}),
        )]),
        MockModelResponse::text("搜索连接中断，结果待核实。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = build_adapter(&model, Arc::clone(&policy), vec![Arc::clone(&service)]);

    let (outcome, events) = run_collect(&adapter, "sess-5", "run-5a", "丢回执").await;
    assert_eq!(mcp.calls_for("web_search").len(), 1, "server executed once");
    assert_eq!(model.request_count(), 2);
    assert_eq!(outcome.status, RunStatus::Succeeded);
    let receipt = find_receipt(&outcome.receipts, "call_drop");
    assert_eq!(receipt.phase, ToolPhase::Unknown);
    assert!(!receipt.verifiable, "unknown result is never verifiable");
    let error = receipt.error.clone().unwrap_or_default();
    assert!(
        error.contains("result unknown") || error.contains("connection lost"),
        "error: {error}"
    );
    assert!(
        finished_receipts(&events)
            .iter()
            .any(|r| r.tool_call_id == "call_drop"
                && r.phase == ToolPhase::Unknown
                && !r.verifiable)
    );

    // Reconnect: tear down and reconnect, catalog/auth refreshed, old receipts retained.
    service.disconnect().await;
    mcp.clear_behaviors();
    let report = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("reconnect");
    assert_eq!(report.status, McpStatus::Connected);

    // A second turn where the model tries to replay the same tool_call_id.
    model.append_script(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_drop",
            "magpie__web_search",
            json!({"query": "must-not-run"}),
        )]),
        MockModelResponse::text("已拒绝重放，未再次执行。"),
    ]);
    let (outcome2, events2) = run_collect(&adapter, "sess-5", "run-5b", "重放同 id").await;
    assert_eq!(
        mcp.calls_for("web_search").len(),
        1,
        "replay after reconnect must not reach the tool server"
    );
    let all = mcp.calls();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].arguments["query"], "lost");
    assert_eq!(model.request_count(), 4);
    let receipt_after = find_receipt(&adapter.receipts(), "call_drop");
    assert_eq!(receipt_after.phase, ToolPhase::Unknown);
    assert!(!receipt_after.verifiable);
    assert_eq!(receipt_after.error, receipt.error);
    assert!(
        finished_receipts(&events2)
            .iter()
            .any(|r| r.tool_call_id == "call_drop" && r.phase == ToolPhase::Unknown)
    );
    let _ = outcome2;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_after_dispatch_marks_unknown_once_without_replay() {
    let mcp = MockMcpServer::start().await;
    mcp.set_behavior(
        "web_search",
        ToolBehavior::DelayNormal(Duration::from_millis(600)),
    );
    let model = MockModelServer::start(vec![MockModelResponse::tool_calls(vec![
        MockToolCall::new(
            "call_inflight",
            "magpie__web_search",
            json!({"query": "inflight"}),
        ),
    ])])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = Arc::new(build_adapter(&model, policy, vec![service]));

    let (tx, mut rx) = mpsc::unbounded_channel();
    let runner = Arc::clone(&adapter);
    let task = tokio::spawn(async move {
        runner
            .run_turn(RunRequest::new("sess-5c", "run-5c", "取消在途工具"), tx)
            .await
    });
    wait_until(
        || mcp.calls_count("web_search") == 1,
        "tool call to reach server",
    )
    .await;
    let cancel_started = Instant::now();
    assert!(adapter.cancel());
    let outcome = task.await.expect("run task joins").expect("run_turn ok");
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(
        cancel_started.elapsed() < Duration::from_secs(2),
        "cancel should not wait for the slow tool"
    );

    assert_eq!(
        mcp.calls_count("web_search"),
        1,
        "in-flight call reached server exactly once"
    );
    assert_eq!(
        model.request_count(),
        1,
        "no follow-up model request after cancel"
    );
    assert_eq!(outcome.status, RunStatus::Cancelled);
    let receipt = find_receipt(&outcome.receipts, "call_inflight");
    assert_eq!(receipt.phase, ToolPhase::Unknown);
    assert!(!receipt.verifiable);
    assert_eq!(receipt.tool_call_id, "call_inflight");
    let error = receipt.error.unwrap_or_default();
    assert!(
        error.contains("cancelled after dispatch") || error.contains("result unknown"),
        "error: {error}"
    );
    assert!(
        finished_receipts(&events)
            .iter()
            .any(|r| r.tool_call_id == "call_inflight"
                && r.phase == ToolPhase::Unknown
                && !r.verifiable)
    );
}

// ---------------------------------------------------------------------------
// Extra regressions
// ---------------------------------------------------------------------------

struct CountingStaticTool {
    name: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTool for CountingStaticTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "test-only static tool"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult {
            content: vec![Content::Text {
                text: "static tool result".to_string(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlisted_tools_never_appear_in_model_request_payload() {
    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![MockModelResponse::text("快速回答")]).await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let static_calls = Arc::new(AtomicUsize::new(0));
    let config = AdapterConfig::new(test_provider(&model), Arc::clone(&policy))
        .with_mcp_service(service)
        .with_tool(
            "local",
            Arc::new(CountingStaticTool {
                name: "local_secret".to_string(),
                calls: Arc::clone(&static_calls),
            }),
            TargetScope::ReadOnly,
        )
        .with_tool(
            "local",
            Arc::new(CountingStaticTool {
                name: "bash".to_string(),
                calls: Arc::clone(&static_calls),
            }),
            TargetScope::ReadOnly,
        );
    let adapter = AgentAdapter::new(config);
    let (outcome, _events) = run_collect(&adapter, "sess-x1", "run-x1", "你好").await;
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(model.request_count(), 1);
    let names = model.request_tool_names(0);
    let set: BTreeSet<String> = names.iter().cloned().collect();
    assert_eq!(
        set,
        BTreeSet::from([
            "magpie__web_fetch".to_string(),
            "magpie__web_search".to_string()
        ])
    );
    for forbidden in [
        "bash",
        "local_secret",
        "magpie__hidden_admin",
        "hidden_admin",
        "list_files",
        "find",
        "grep",
    ] {
        assert!(
            !names.iter().any(|name| name == forbidden),
            "forbidden tool {forbidden} advertised"
        );
    }
    assert_eq!(static_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_mid_run_is_injected_into_next_model_request() {
    let mcp = MockMcpServer::start().await;
    mcp.set_behavior(
        "web_search",
        ToolBehavior::DelayNormal(Duration::from_millis(400)),
    );
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_steer",
            "magpie__web_search",
            json!({"query": "steer-original"}),
        )]),
        MockModelResponse::text("已按调整要求简洁回答。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = connect_service(Arc::clone(&policy), &mcp).await;
    let adapter = Arc::new(build_adapter(&model, policy, vec![service]));

    let (tx, mut rx) = mpsc::unbounded_channel();
    let runner = Arc::clone(&adapter);
    let task = tokio::spawn(async move {
        runner
            .run_turn(RunRequest::new("sess-x2", "run-x2", "先搜索再回答"), tx)
            .await
    });
    wait_until(|| mcp.calls_count("web_search") == 1, "tool to start").await;
    adapter
        .steer("请改为更简洁的回答")
        .await
        .expect("steer active run");
    let outcome = task.await.expect("run task joins").expect("run_turn ok");
    while rx.try_recv().is_ok() {}

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(model.request_count(), 2);
    assert!(
        model.request_contains_text(1, "请改为更简洁的回答"),
        "steer text should be injected into the next model request"
    );
    assert_eq!(adapter.steer("late").await, Err(AdapterError::NoActiveRun));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quick_prompt_does_not_wait_for_mcp_initialization() {
    let mcp = MockMcpServer::start().await;
    // A hanging MCP initialize would block any caller that waits on connect.
    mcp.set_global_delay(Duration::from_secs(5));
    let model =
        MockModelServer::start(vec![MockModelResponse::text("Hello 的翻译是：你好。")]).await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = Arc::new(McpService::new(Arc::clone(&policy)));
    let adapter = build_adapter(&model, policy, vec![Arc::clone(&service)]);

    // Start a background connection attempt whose initialize/list hangs at the
    // mock server (3s client timeout). The quick prompt must not wait on it.
    let connecting = Arc::clone(&service);
    let mcp_url = mcp.base_url();
    let connect_task = tokio::spawn(async move {
        connecting
            .connect(
                McpServerConfig::http("magpie", mcp_url).with_call_timeout(Duration::from_secs(3)),
            )
            .await
    });
    wait_until(
        || mcp.request_count() >= 1,
        "MCP initialize attempt to start",
    )
    .await;

    let started = Instant::now();
    let (outcome, _events) = tokio::time::timeout(
        Duration::from_millis(1500),
        run_collect(&adapter, "sess-x3", "run-x3", "把 Hello 翻译成中文"),
    )
    .await
    .expect("quick prompt must not block behind MCP initialization");
    connect_task.abort();

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(model.request_count(), 1);
    assert!(
        model.request_tool_names(0).is_empty(),
        "no MCP tools should be advertised while the catalog is empty"
    );
    assert_eq!(
        mcp.method_count("tools/call"),
        0,
        "quick prompt must not invoke MCP tools"
    );
}
