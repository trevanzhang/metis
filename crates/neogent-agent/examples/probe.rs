//! Phase 1B probe.
//!
//! Usage:
//!   cargo run -p neogent-agent --example probe -- --mode mock
//!   cargo run -p neogent-agent --example probe -- --mode model
//!   cargo run -p neogent-agent --example probe -- --mode mcp
//!   cargo run -p neogent-agent --example probe -- --mode full
//!
//! `mock` runs fully offline against loopback test doubles and prints a
//! per-phase latency breakdown plus server-side count assertions.
//!
//! `model` / `mcp` / `full` read configuration from the environment. Missing
//! credentials print an explicit "未测" message and exit with code 2; they
//! never count as a pass. Credentials are never printed.

#[path = "../tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{MockMcpServer, MockModelResponse, MockModelServer, MockToolCall};
use neogent_agent::contracts::{AppEvent, AppEventKind, RunStatus, SearchQuery, ToolPhase};
use neogent_agent::{
    AdapterConfig, AgentAdapter, McpSearchProvider, McpServerConfig, McpService, McpStatus,
    ProviderConfig, ReadOnlyToolPolicy, RunOutcome, RunRequest, SearchOptions, SearchProvider,
    ToolPolicy, summarize_text,
};
use serde_json::json;
use tokio::sync::mpsc;

const DEFAULT_MOCK_QUERY: &str = "probe mock query";
const DEFAULT_REAL_QUERY: &str = "Rust 2024 edition release notes";
const DEFAULT_FULL_PROMPT: &str =
    "请使用可用的搜索工具检索 Rust 2024 edition 的关键变化，并用中文列出三个要点及来源链接。";
const DEFAULT_MODEL_PROMPT: &str = "请用两句话说明这是一次连通性探测。";

struct ObservedRun {
    outcome: RunOutcome,
    first_token: Option<Duration>,
    first_tool_requested: Option<Duration>,
    first_tool_finished: Option<Duration>,
    total: Duration,
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn usage() {
    println!(
        "用法: probe [--mode <mock|model|mcp|full>]\n\
         mock  离线模拟模式（默认），输出分阶段耗时并断言服务端计数\n\
         model 仅真实模型；读取 NEOGENT_PROBE_BASE_URL / NEOGENT_PROBE_MODEL / NEOGENT_PROBE_API_KEY\n\
         mcp   仅真实 MCP；读取 NEOGENT_PROBE_MCP_URL（可选 NEOGENT_PROBE_MCP_TOKEN / NEOGENT_PROBE_MCP_SERVER / NEOGENT_PROBE_MCP_TOOL）\n\
         full  真实模型 + 真实 MCP；同时需要上述两组变量\n\
         可选: NEOGENT_PROBE_TIMEOUT_MS、NEOGENT_PROBE_QUERY、NEOGENT_PROBE_PROMPT"
    );
}

fn parse_mode() -> Result<String, String> {
    let mut mode: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                usage();
                std::process::exit(0);
            }
            "--mode" => {
                let value = args.next().ok_or("--mode 缺少参数")?;
                mode = Some(value);
            }
            other if other.starts_with("--mode=") => {
                mode = Some(other["--mode=".len()..].to_string());
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(mode.unwrap_or_else(|| "mock".to_string()))
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_duration_ms(name: &str, default_ms: u64) -> Duration {
    let ms = env_non_empty(name)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default_ms);
    Duration::from_millis(ms)
}

fn report_missing(mode: &str, missing: &[&str]) -> ! {
    println!(
        "[未测] mode={mode} 缺少环境变量：{}；未执行真实请求，不记为通过。",
        missing.join(", ")
    );
    std::process::exit(2);
}

struct RealModelEnv {
    base_url: String,
    model: String,
    api_key: String,
}

fn require_model_env(mode: &str) -> RealModelEnv {
    let mut missing = Vec::new();
    let base_url = env_non_empty("NEOGENT_PROBE_BASE_URL");
    let model = env_non_empty("NEOGENT_PROBE_MODEL");
    let api_key = env_non_empty("NEOGENT_PROBE_API_KEY");
    if base_url.is_none() {
        missing.push("NEOGENT_PROBE_BASE_URL");
    }
    if model.is_none() {
        missing.push("NEOGENT_PROBE_MODEL");
    }
    if api_key.is_none() {
        missing.push("NEOGENT_PROBE_API_KEY");
    }
    if !missing.is_empty() {
        report_missing(mode, &missing);
    }
    RealModelEnv {
        base_url: base_url.unwrap_or_default(),
        model: model.unwrap_or_default(),
        api_key: api_key.unwrap_or_default(),
    }
}

struct RealMcpEnv {
    url: String,
    token: Option<String>,
    server_name: String,
    tool_name: String,
}

fn require_mcp_env(mode: &str) -> RealMcpEnv {
    let Some(url) = env_non_empty("NEOGENT_PROBE_MCP_URL") else {
        report_missing(mode, &["NEOGENT_PROBE_MCP_URL"]);
    };
    RealMcpEnv {
        url,
        token: env_non_empty("NEOGENT_PROBE_MCP_TOKEN"),
        server_name: env_non_empty("NEOGENT_PROBE_MCP_SERVER")
            .unwrap_or_else(|| "magpie".to_string()),
        tool_name: env_non_empty("NEOGENT_PROBE_MCP_TOOL")
            .unwrap_or_else(|| "web_search".to_string()),
    }
}

fn require_full_env(mode: &str) -> (RealModelEnv, RealMcpEnv) {
    let mut missing = Vec::new();
    if env_non_empty("NEOGENT_PROBE_BASE_URL").is_none() {
        missing.push("NEOGENT_PROBE_BASE_URL");
    }
    if env_non_empty("NEOGENT_PROBE_MODEL").is_none() {
        missing.push("NEOGENT_PROBE_MODEL");
    }
    if env_non_empty("NEOGENT_PROBE_API_KEY").is_none() {
        missing.push("NEOGENT_PROBE_API_KEY");
    }
    if env_non_empty("NEOGENT_PROBE_MCP_URL").is_none() {
        missing.push("NEOGENT_PROBE_MCP_URL");
    }
    if !missing.is_empty() {
        report_missing(mode, &missing);
    }
    (require_model_env(mode), require_mcp_env(mode))
}

fn provider_from_env(env: &RealModelEnv, timeout: Duration) -> Result<ProviderConfig, String> {
    ProviderConfig::new(&env.base_url, &env.model, &env.api_key)
        .map(|config| {
            config
                .with_timeout(timeout)
                .with_system_prompt("你在执行连通性探测。回答应简洁、准确。")
        })
        .map_err(|error| summarize_text(&error.to_string(), 200))
}

fn build_mcp_config(env: &RealMcpEnv, timeout: Duration) -> McpServerConfig {
    let base = McpServerConfig::http(&env.server_name, &env.url).with_call_timeout(timeout);
    match &env.token {
        Some(token) => base.with_bearer_token(token),
        None => base,
    }
}

async fn run_observed(adapter: AgentAdapter, request: RunRequest) -> Result<ObservedRun, String> {
    let (tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();
    let run_start = Instant::now();
    let task = tokio::spawn(async move { adapter.run_turn(request, tx).await });
    let mut first_token = None;
    let mut first_tool_requested = None;
    let mut first_tool_finished = None;
    while let Some(event) = rx.recv().await {
        match &event.kind {
            AppEventKind::TextDelta { .. } if first_token.is_none() => {
                first_token = Some(run_start.elapsed());
            }
            AppEventKind::ToolRequested { .. } if first_tool_requested.is_none() => {
                first_tool_requested = Some(run_start.elapsed());
            }
            AppEventKind::ToolFinished { .. } if first_tool_finished.is_none() => {
                first_tool_finished = Some(run_start.elapsed());
            }
            _ => {}
        }
    }
    let outcome = task
        .await
        .map_err(|error| format!("probe 任务异常: {error}"))?
        .map_err(|error| format!("run_turn 失败: {error}"))?;
    let total = run_start.elapsed();
    Ok(ObservedRun {
        outcome,
        first_token,
        first_tool_requested,
        first_tool_finished,
        total,
    })
}

fn print_timings(phases: &[(&str, Option<Duration>)]) {
    println!("阶段耗时:");
    for (label, duration) in phases {
        match duration {
            Some(duration) => println!("  {label}: {:.2} ms", ms(*duration)),
            None => println!("  {label}: 未观察到"),
        }
    }
}

fn tool_execution_time(observed: &ObservedRun) -> Option<Duration> {
    match (observed.first_tool_requested, observed.first_tool_finished) {
        (Some(start), Some(end)) if end >= start => Some(end - start),
        _ => None,
    }
}

fn exit_code(condition: bool) -> i32 {
    if condition { 0 } else { 1 }
}

async fn mock_mode(proc_start: Instant) -> i32 {
    // Loopback mock servers; no external network is used.
    let mcp = MockMcpServer::start().await;
    let mut first_model = MockModelResponse::tool_calls(vec![MockToolCall::new(
        "probe-call-1",
        "magpie__web_search",
        json!({"query": DEFAULT_MOCK_QUERY, "max_results": 2}),
    )])
    .with_split_chunks(true);
    first_model.text = Some("开始检索。".to_string());
    let second_model = MockModelResponse::text("这是模拟模式返回的最终答案。");
    let model = MockModelServer::start(vec![first_model, second_model]).await;

    let construction_start = Instant::now();
    let provider = ProviderConfig::new(model.base_url(), "mock-model", "sk-mock-probe-key")
        .expect("mock provider config")
        .with_timeout(Duration::from_secs(5))
        .with_system_prompt("You are a probe test assistant.");
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = Arc::new(McpService::new(Arc::clone(&policy)));
    let adapter = AgentAdapter::new(
        AdapterConfig::new(provider, policy)
            .with_mcp_service(Arc::clone(&service))
            .with_run_timeout(Duration::from_secs(15)),
    );
    let client_construction = construction_start.elapsed();
    let process_and_client = proc_start.elapsed();

    let connect_start = Instant::now();
    let connect_report = match service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
    {
        Ok(report) => report,
        Err(error) => {
            println!(
                "mock 模式连接模拟 MCP 失败: {}",
                summarize_text(&error.to_string(), 160)
            );
            return 1;
        }
    };
    let first_connect = connect_start.elapsed();

    let discovery_start = Instant::now();
    let refresh = match service.refresh().await {
        Ok(report) => report,
        Err(error) => {
            println!(
                "mock 模式工具发现失败: {}",
                summarize_text(&error.to_string(), 160)
            );
            return 1;
        }
    };
    let tool_discovery = discovery_start.elapsed();

    let observed = match run_observed(
        adapter,
        RunRequest::new("probe-mock-session", "probe-mock-run", "请执行模拟探测"),
    )
    .await
    {
        Ok(observed) => observed,
        Err(error) => {
            println!("mock 模式运行失败: {error}");
            return 1;
        }
    };

    let tool_calls = mcp.calls_for("web_search").len();
    let model_requests = model.request_count();
    let receipt = observed
        .outcome
        .receipts
        .iter()
        .find(|receipt| receipt.tool_call_id == "probe-call-1");
    let receipt_completed = receipt.is_some_and(|receipt| {
        receipt.phase == ToolPhase::Completed
            && receipt.verifiable
            && receipt.tool_call_id == "probe-call-1"
    });
    let allowed_tools = refresh.allowed_tools.join(",");
    let ok = connect_report.status == McpStatus::Connected
        && refresh.status == McpStatus::Connected
        && observed.outcome.status == RunStatus::Succeeded
        && !observed.outcome.truncated
        && model_requests == 2
        && tool_calls == 1
        && receipt_completed;

    println!("probe mode: mock (offline loopback mock servers)");
    println!(
        "阶段耗时(进程启动/客户端构造): {:.2} ms (客户端构造 {:.2} ms)",
        ms(process_and_client),
        ms(client_construction)
    );
    print_timings(&[
        ("首连 (MCP initialize + 首次目录)", Some(first_connect)),
        ("工具发现 (tools/list 刷新)", Some(tool_discovery)),
        ("首字 (首个流式增量)", observed.first_token),
        (
            "工具执行 (ToolRequested -> ToolFinished)",
            tool_execution_time(&observed),
        ),
        ("整轮 (run_turn)", Some(observed.total)),
    ]);
    println!(
        "断言: model_requests={model_requests} (期望 2), tool_calls={tool_calls} (期望 1), \
         receipt={}, status={:?}, allowed_tools=[{allowed_tools}]",
        if receipt_completed {
            "Completed/verifiable"
        } else {
            "unexpected"
        },
        observed.outcome.status
    );
    println!("结果: {}", if ok { "PASS" } else { "FAIL" });
    exit_code(ok)
}

async fn model_mode(proc_start: Instant) -> i32 {
    let env = require_model_env("model");
    let timeout = env_duration_ms("NEOGENT_PROBE_TIMEOUT_MS", 30_000);
    let provider = match provider_from_env(&env, timeout) {
        Ok(provider) => provider,
        Err(error) => {
            println!("model 模式配置错误: {error}");
            return 1;
        }
    };
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let adapter = AgentAdapter::new(
        AdapterConfig::new(provider, policy).with_run_timeout(Duration::from_secs(120)),
    );
    let ready = proc_start.elapsed();
    let prompt =
        env_non_empty("NEOGENT_PROBE_PROMPT").unwrap_or_else(|| DEFAULT_MODEL_PROMPT.to_string());
    let observed = match run_observed(
        adapter,
        RunRequest::new("probe-model-session", "probe-model-run", prompt),
    )
    .await
    {
        Ok(observed) => observed,
        Err(error) => {
            println!("model 模式运行失败: {}", summarize_text(&error, 200));
            return 1;
        }
    };
    let ok = observed.outcome.status == RunStatus::Succeeded && !observed.outcome.truncated;
    println!("probe mode: model (真实模型)");
    print_timings(&[
        ("进程启动/客户端构造", Some(ready)),
        ("首字 (首个流式增量)", observed.first_token),
        ("整轮 (run_turn)", Some(observed.total)),
    ]);
    println!(
        "结果: {} status={:?} truncated={}",
        if ok { "PASS" } else { "FAIL" },
        observed.outcome.status,
        observed.outcome.truncated
    );
    exit_code(ok)
}

async fn mcp_mode(proc_start: Instant) -> i32 {
    let env = require_mcp_env("mcp");
    let timeout = env_duration_ms("NEOGENT_PROBE_TIMEOUT_MS", 30_000);
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = Arc::new(McpService::new(Arc::clone(&policy)));
    let config = build_mcp_config(&env, timeout);
    let ready = proc_start.elapsed();

    let connect_start = Instant::now();
    let report = match service.connect(config).await {
        Ok(report) => report,
        Err(error) => {
            println!(
                "mcp 模式连接失败: {}",
                summarize_text(&error.to_string(), 200)
            );
            return 1;
        }
    };
    let first_connect = connect_start.elapsed();

    let discovery_start = Instant::now();
    let refreshed = match service.refresh().await {
        Ok(report) => report,
        Err(error) => {
            println!(
                "mcp 模式工具发现失败: {}",
                summarize_text(&error.to_string(), 200)
            );
            return 1;
        }
    };
    let tool_discovery = discovery_start.elapsed();

    let query =
        env_non_empty("NEOGENT_PROBE_QUERY").unwrap_or_else(|| DEFAULT_REAL_QUERY.to_string());
    let provider = McpSearchProvider::new(Arc::clone(&service))
        .with_server(env.server_name)
        .with_tool_name(env.tool_name);
    let tool_start = Instant::now();
    let search_result = provider
        .search(
            SearchQuery {
                query,
                max_results: 3,
            },
            SearchOptions {
                timeout,
                cancel: tokio_util::sync::CancellationToken::new(),
            },
        )
        .await;
    let tool_execution = tool_start.elapsed();

    let (results, error_text) = match search_result {
        Ok(results) => (Some(results), None),
        Err(error) => (None, Some(error.user_message())),
    };
    let ok = report.status == McpStatus::Connected
        && refreshed.status == McpStatus::Connected
        && results.as_ref().is_some_and(|results| !results.is_empty());
    println!("probe mode: mcp (真实 MCP)");
    print_timings(&[
        ("进程启动/客户端构造", Some(ready)),
        ("首连 (MCP initialize + 首次目录)", Some(first_connect)),
        ("工具发现 (tools/list 刷新)", Some(tool_discovery)),
        ("工具执行 (搜索调用)", Some(tool_execution)),
    ]);
    println!(
        "目录: advertised={} allowed={} missing={} status={:?}",
        refreshed.advertised_count,
        refreshed.allowed_tools.len(),
        refreshed.missing_whitelist.len(),
        refreshed.status
    );
    if let Some(results) = &results {
        println!("搜索结果数: {}", results.len());
    }
    if let Some(error) = &error_text {
        println!("错误: {}", summarize_text(error, 200));
    }
    println!("结果: {}", if ok { "PASS" } else { "FAIL" });
    exit_code(ok)
}

async fn full_mode(proc_start: Instant) -> i32 {
    let (model_env, mcp_env) = require_full_env("full");
    let timeout = env_duration_ms("NEOGENT_PROBE_TIMEOUT_MS", 30_000);
    let provider = match provider_from_env(&model_env, timeout) {
        Ok(provider) => provider,
        Err(error) => {
            println!("full 模式模型配置错误: {error}");
            return 1;
        }
    };
    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::default());
    let service = Arc::new(McpService::new(Arc::clone(&policy)));
    let mcp_config = build_mcp_config(&mcp_env, timeout);
    let adapter = AgentAdapter::new(
        AdapterConfig::new(provider, policy)
            .with_mcp_service(Arc::clone(&service))
            .with_run_timeout(Duration::from_secs(180)),
    );
    let ready = proc_start.elapsed();

    let connect_start = Instant::now();
    let report = match service.connect(mcp_config).await {
        Ok(report) => report,
        Err(error) => {
            println!(
                "full 模式连接 MCP 失败: {}",
                summarize_text(&error.to_string(), 200)
            );
            return 1;
        }
    };
    let first_connect = connect_start.elapsed();

    let discovery_start = Instant::now();
    let refreshed = match service.refresh().await {
        Ok(report) => report,
        Err(error) => {
            println!(
                "full 模式工具发现失败: {}",
                summarize_text(&error.to_string(), 200)
            );
            return 1;
        }
    };
    let tool_discovery = discovery_start.elapsed();

    let prompt =
        env_non_empty("NEOGENT_PROBE_PROMPT").unwrap_or_else(|| DEFAULT_FULL_PROMPT.to_string());
    let observed = match run_observed(
        adapter,
        RunRequest::new("probe-full-session", "probe-full-run", prompt),
    )
    .await
    {
        Ok(observed) => observed,
        Err(error) => {
            println!("full 模式运行失败: {}", summarize_text(&error, 200));
            return 1;
        }
    };
    let finished_receipts = observed
        .outcome
        .receipts
        .iter()
        .filter(|receipt| receipt.phase == ToolPhase::Completed)
        .count();
    let ok = report.status == McpStatus::Connected
        && refreshed.status == McpStatus::Connected
        && observed.outcome.status == RunStatus::Succeeded
        && !observed.outcome.truncated
        && finished_receipts > 0;
    println!("probe mode: full (真实模型 + 真实 MCP)");
    print_timings(&[
        ("进程启动/客户端构造", Some(ready)),
        ("首连 (MCP initialize + 首次目录)", Some(first_connect)),
        ("工具发现 (tools/list 刷新)", Some(tool_discovery)),
        ("首字 (首个流式增量)", observed.first_token),
        (
            "工具执行 (ToolRequested -> ToolFinished)",
            tool_execution_time(&observed),
        ),
        ("整轮 (run_turn)", Some(observed.total)),
    ]);
    println!(
        "目录: advertised={} allowed={} missing={} status={:?}",
        refreshed.advertised_count,
        refreshed.allowed_tools.len(),
        refreshed.missing_whitelist.len(),
        refreshed.status
    );
    println!(
        "结果: {} status={:?} truncated={} completed_tools={} receipts={}",
        if ok { "PASS" } else { "FAIL" },
        observed.outcome.status,
        observed.outcome.truncated,
        finished_receipts,
        observed.outcome.receipts.len()
    );
    if finished_receipts == 0 {
        println!("说明: 模型未调用已授权工具，联合链路未被实际验证。");
    }
    exit_code(ok)
}

#[tokio::main]
async fn main() {
    let proc_start = Instant::now();
    let mode = match parse_mode() {
        Ok(mode) => mode,
        Err(error) => {
            println!("参数错误: {error}");
            usage();
            std::process::exit(2);
        }
    };
    let code = match mode.as_str() {
        "mock" => mock_mode(proc_start).await,
        "model" => model_mode(proc_start).await,
        "mcp" => mcp_mode(proc_start).await,
        "full" => full_mode(proc_start).await,
        other => {
            println!("未知模式: {other}");
            usage();
            2
        }
    };
    std::process::exit(code);
}
