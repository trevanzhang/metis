//! Verifies that tracing output never contains credentials, authorization
//! headers, raw search queries or unredacted tool arguments.

mod common;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockMcpServer, MockModelResponse, MockModelServer, MockToolCall};
use neogent_agent::{
    AdapterConfig, AgentAdapter, McpServerConfig, McpService, ProviderConfig, ReadOnlyToolPolicy,
    RunRequest, ToolPolicy,
};
use serde_json::json;
use tokio::sync::mpsc;
use tracing_subscriber::fmt::MakeWriter;

const MODEL_API_KEY: &str = "sk-log-secret-9988";
const QUERY_SENTINEL: &str = "TOP_SECRET_QUERY_SENTINEL_7788";
const ARG_SENTINEL: &str = "SECRET_ARG_VALUE_4455";
const PROMPT_SENTINEL: &str = "USER_PROMPT_SENTINEL_5566";
const MCP_TOKEN: &str = "MCP_BEARER_SECRET_3344";

#[derive(Clone)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for SharedWriter {
    type Writer = SharedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracing_output_redacts_credentials_queries_and_arguments() {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(SharedWriter(Arc::clone(&buffer)))
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);

    let mcp = MockMcpServer::start().await;
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_log_1",
            "magpie__web_search",
            json!({"query": QUERY_SENTINEL, "max_results": 1}),
        )]),
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_log_2",
            "magpie__web_search",
            json!({"query": 123, "secret": ARG_SENTINEL}),
        )]),
        MockModelResponse::text("最终回答完成。"),
    ])
    .await;
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = Arc::new(McpService::new(policy));
    service
        .connect(McpServerConfig::http_with_token(
            "magpie",
            mcp.base_url(),
            MCP_TOKEN,
        ))
        .await
        .expect("connect mock MCP");

    // tempfile-like check is unnecessary: simply assert the token is accepted.
    let provider = ProviderConfig::new(model.base_url(), "mock-model", MODEL_API_KEY)
        .expect("provider config")
        .with_timeout(Duration::from_secs(5))
        .with_system_prompt("You are a test assistant.");
    let adapter = AgentAdapter::new(
        AdapterConfig::new(provider, Arc::new(ReadOnlyToolPolicy::default()))
            .with_mcp_service(service)
            .with_run_timeout(Duration::from_secs(10)),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(
            RunRequest::new("sess-log", "run-log", format!("请回答：{PROMPT_SENTINEL}")),
            tx,
        )
        .await
        .expect("run_turn");
    assert_eq!(
        outcome.status,
        neogent_agent::contracts::RunStatus::Succeeded,
        "outcome: {outcome:?}"
    );
    assert_eq!(mcp.calls_for("web_search").len(), 1);

    let logs = String::from_utf8_lossy(&buffer.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .to_string();
    assert!(!logs.is_empty(), "expected some tracing output");
    // Sanity check that logs were captured.
    assert!(
        logs.contains("session_id") || logs.contains("sess-log"),
        "expected our run logs to be captured"
    );
    for forbidden in [
        MODEL_API_KEY,
        "Bearer sk-",
        MCP_TOKEN,
        "Bearer MCP_BEARER",
        QUERY_SENTINEL,
        ARG_SENTINEL,
        PROMPT_SENTINEL,
        "authorization:",
        "Authorization",
    ] {
        assert!(
            !logs.contains(forbidden),
            "tracing output leaked forbidden value `{forbidden}`:\n{logs}"
        );
    }
}
