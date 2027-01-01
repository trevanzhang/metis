//! MCP isolation, whitelist enforcement, credential scoping, stdio environment
//! sandboxing and search adapter tests.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{MockMcpServer, ToolBehavior};
use metis_agent::contracts::SearchQuery;
use metis_agent::{
    DisconnectedSearchProvider, McpSearchProvider, McpServerConfig, McpService, McpServiceError,
    McpStatus, ReadOnlyToolPolicy, SearchError, SearchOptions, SearchProvider, ToolPolicy,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn default_policy() -> Arc<dyn ToolPolicy> {
    Arc::new(ReadOnlyToolPolicy::default())
}

async fn wait_file_contents(path: &std::path::Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(content) = std::fs::read_to_string(path)
            && !content.trim().is_empty()
        {
            return content;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pid file {path:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_until_not_alive(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_is_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "process {pid} still alive after close/drop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: standard Win32 process query; the handle is closed before return.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn process_is_alive(_pid: u32) -> bool {
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_filters_unlisted_tools_and_blocking_direct_calls() {
    let mcp = MockMcpServer::start().await;
    let service = McpService::new(default_policy());
    let report = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect");
    assert_eq!(report.server_name, "magpie");
    assert_eq!(report.status, McpStatus::Connected);
    assert_eq!(report.advertised_count, MockMcpServer::DEFAULT_TOOLS.len());
    let allowed: BTreeSet<String> = report.allowed_tools.iter().cloned().collect();
    assert_eq!(
        allowed,
        BTreeSet::from(["web_fetch".to_string(), "web_search".to_string()])
    );
    assert!(report.missing_whitelist.is_empty());
    assert!(report.generation > 0);

    let snapshot = service.snapshot().await;
    assert_eq!(snapshot.status, McpStatus::Connected);
    assert_eq!(snapshot.server_name.as_deref(), Some("magpie"));
    assert_eq!(snapshot.generation, report.generation);
    let allowed_snapshot: BTreeSet<String> = snapshot.allowed_tools.into_iter().collect();
    assert_eq!(allowed_snapshot, allowed);

    assert!(service.is_tool_authorized("magpie", "web_search").await);
    assert!(service.is_tool_authorized("magpie", "web_fetch").await);
    for denied in ["hidden_admin", "bash", "list_files", "echo"] {
        assert!(
            !service.is_tool_authorized("magpie", denied).await,
            "{denied} must not be authorized"
        );
    }
    assert!(!service.is_tool_authorized("other", "web_search").await);

    let cancel = CancellationToken::new();
    for denied in ["hidden_admin", "bash", "list_files", "echo"] {
        let err = service
            .call_authorized_tool(
                Some("magpie"),
                denied,
                json!({}),
                Duration::from_secs(1),
                cancel.clone(),
            )
            .await
            .expect_err("unlisted tool must be rejected before network");
        assert_eq!(
            err,
            McpServiceError::NotAuthorized {
                tool: denied.to_string()
            }
        );
    }
    assert_eq!(
        mcp.total_calls(),
        0,
        "no rejected tool may reach MCP tools/call"
    );
    assert_eq!(mcp.method_count("tools/call"), 0);

    // Only initialize + notifications/initialized + tools/list were sent.
    assert!(mcp.method_count("tools/list") >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovered_tools_lists_full_catalog_for_settings_without_authorizing() {
    let mcp = MockMcpServer::start().await;
    let service = McpService::new(default_policy());
    assert!(service.discovered_tools().await.is_empty());

    service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect");
    let discovered = service.discovered_tools().await;
    assert_eq!(discovered.len(), MockMcpServer::DEFAULT_TOOLS.len());
    for (name, description) in &discovered {
        assert_eq!(description, &format!("Mock MCP tool {name}"));
    }
    let discovered_names: BTreeSet<&str> =
        discovered.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        discovered_names,
        MockMcpServer::DEFAULT_TOOLS.iter().copied().collect()
    );

    // Discovery is settings-only: the unlisted tools it exposes stay absent
    // from the model snapshot and can never be dispatched.
    let snapshot = service.snapshot().await;
    let allowed: Vec<String> = snapshot.allowed_tools.clone();
    assert!(allowed.contains(&"web_search".to_string()));
    assert!(allowed.contains(&"web_fetch".to_string()));
    assert!(!allowed.contains(&"hidden_admin".to_string()));
    assert!(!allowed.contains(&"bash".to_string()));
    assert!(!service.is_tool_authorized("magpie", "hidden_admin").await);
    let denied = service
        .call_authorized_tool(
            Some("magpie"),
            "hidden_admin",
            json!({}),
            Duration::from_secs(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("unlisted discovered tool must stay unauthorized");
    assert_eq!(
        denied,
        McpServiceError::NotAuthorized {
            tool: "hidden_admin".to_string()
        }
    );
    assert_eq!(mcp.total_calls(), 0);

    // Refresh replaces the directory, including new names and descriptions.
    mcp.set_catalog(&["notion__search", "web_search"]);
    let refreshed = service.refresh().await.expect("refresh");
    assert_eq!(refreshed.allowed_tools, vec!["web_search".to_string()]);
    assert_eq!(
        service.discovered_tools().await,
        vec![
            (
                "notion__search".to_string(),
                "Mock MCP tool notion__search".to_string()
            ),
            (
                "web_search".to_string(),
                "Mock MCP tool web_search".to_string()
            ),
        ]
    );
    assert!(!service.is_tool_authorized("magpie", "notion__search").await);

    // A failed refresh withdraws both authorization and the settings directory.
    mcp.set_status_override(Some(503));
    assert!(service.refresh().await.is_err());
    assert!(service.discovered_tools().await.is_empty());
    assert!(service.snapshot().await.allowed_tools.is_empty());
    assert!(!service.is_tool_authorized("magpie", "web_search").await);

    // Recovering the connection restores the directory; disconnect clears it.
    mcp.set_status_override(None);
    service.refresh().await.expect("refresh restores");
    assert!(!service.discovered_tools().await.is_empty());
    service.disconnect().await;
    assert!(service.discovered_tools().await.is_empty());

    // Switching to a server that fails auth also leaves no stale directory.
    service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("reconnect");
    let other = MockMcpServer::start().await;
    other.set_required_bearer(Some("token-required"));
    let err = service
        .connect(McpServerConfig::http("magpie", other.base_url()))
        .await
        .expect_err("auth failure");
    assert_eq!(err, McpServiceError::AuthFailed);
    assert!(service.discovered_tools().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_detects_renamed_or_removed_whitelist_tool_and_revokes_it() {
    let mcp = MockMcpServer::start().await;
    let service = McpService::new(default_policy());
    let report = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect");
    assert_eq!(report.status, McpStatus::Connected);
    let old_generation = report.generation;

    // Remote server renames web_fetch to web_fetch_v2 and drops it from list.
    mcp.set_catalog(&["web_search", "web_fetch_v2", "hidden_admin"]);
    let refreshed = service.refresh().await.expect("refresh succeeds");
    assert_eq!(refreshed.advertised_count, 3);
    assert_eq!(refreshed.allowed_tools, vec!["web_search".to_string()]);
    assert_eq!(refreshed.missing_whitelist, vec!["web_fetch".to_string()]);
    assert!(refreshed.generation > old_generation);
    let reason = refreshed
        .status
        .reason()
        .expect("degraded status with reason")
        .to_string();
    assert!(reason.contains("web_fetch"), "reason: {reason}");
    assert!(
        reason.contains("改名") || reason.contains("下线"),
        "reason should explain rename/removal: {reason}"
    );
    assert!(refreshed.status.is_degraded());

    assert!(!service.is_tool_authorized("magpie", "web_fetch").await);
    assert!(service.is_tool_authorized("magpie", "web_search").await);
    let err = service
        .call_authorized_tool(
            None,
            "web_fetch",
            json!({"url": "https://example.com"}),
            Duration::from_secs(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("removed tool must no longer dispatch");
    assert_eq!(
        err,
        McpServiceError::NotAuthorized {
            tool: "web_fetch".to_string()
        }
    );
    assert_eq!(mcp.total_calls(), 0);

    let snapshot = service.snapshot().await;
    assert!(snapshot.status.is_degraded());
    assert_eq!(snapshot.allowed_tools, vec!["web_search".to_string()]);
    assert_eq!(snapshot.missing_whitelist, vec!["web_fetch".to_string()]);

    // Restoring the catalog restores authorization.
    mcp.set_catalog(MockMcpServer::DEFAULT_TOOLS);
    let restored = service.refresh().await.expect("refresh restores");
    assert_eq!(restored.status, McpStatus::Connected);
    assert!(restored.missing_whitelist.is_empty());
    assert!(service.is_tool_authorized("magpie", "web_fetch").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_or_case_conflicting_discovery_is_withheld_without_widening_whitelist() {
    let mcp = MockMcpServer::start().await;
    mcp.set_catalog(&["Web_Search", "web_fetch"]);
    let policy: Arc<dyn ToolPolicy> = Arc::new(
        ReadOnlyToolPolicy::empty()
            .with_tool("magpie", "Web_Search")
            .with_tool("magpie", "web_fetch"),
    );
    let service = McpService::new(policy);

    // Unambiguous mixed-case discovery matches the lowercase policy key and
    // must not report the whitelist as missing.
    let report = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect");
    assert_eq!(report.status, McpStatus::Connected);
    assert_eq!(
        report.allowed_tools,
        vec!["Web_Search".to_string(), "web_fetch".to_string()]
    );
    assert!(report.missing_whitelist.is_empty());
    assert!(service.is_tool_authorized("magpie", "Web_Search").await);
    assert!(service.is_tool_authorized("magpie", "web_fetch").await);

    // A case variant or exact duplicate makes the whole collided group
    // non-exposable, even though both names would match the policy lookup.
    mcp.set_catalog(&["Web_Search", "web_search", "web_fetch", "web_fetch"]);
    let refreshed = service.refresh().await.expect("refresh succeeds");
    assert_eq!(refreshed.advertised_count, 4);
    assert!(refreshed.allowed_tools.is_empty());
    assert_eq!(
        refreshed.missing_whitelist,
        vec!["web_fetch".to_string(), "web_search".to_string()]
    );
    assert!(refreshed.status.is_degraded());
    for name in ["Web_Search", "web_search", "web_fetch"] {
        assert!(!service.is_tool_authorized("magpie", name).await);
    }
    let err = service
        .call_authorized_tool(
            None,
            "web_search",
            json!({"query": "test"}),
            Duration::from_secs(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("conflicting advertised name must not dispatch");
    assert_eq!(
        err,
        McpServiceError::NotAuthorized {
            tool: "web_search".to_string()
        }
    );
    assert_eq!(mcp.total_calls(), 0);

    // Restoring a single spelling per key recovers without false missing.
    mcp.set_catalog(&["Web_Search", "web_fetch"]);
    let restored = service.refresh().await.expect("refresh restores");
    assert_eq!(restored.status, McpStatus::Connected);
    assert!(restored.missing_whitelist.is_empty());
    assert_eq!(
        restored.allowed_tools,
        vec!["Web_Search".to_string(), "web_fetch".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_servers_clears_cache_and_scopes_credentials() {
    let server_a = MockMcpServer::start().await;
    let server_b = MockMcpServer::start().await;
    server_a.set_required_bearer(Some("token-alpha"));
    server_b.set_required_bearer(Some("token-beta"));

    let service = McpService::new(default_policy());
    let report_a = service
        .connect(McpServerConfig::http_with_token(
            "magpie",
            server_a.base_url(),
            "token-alpha",
        ))
        .await
        .expect("connect A");
    assert_eq!(report_a.status, McpStatus::Connected);
    let generation_a = report_a.generation;

    let call = service
        .call_authorized_tool(
            Some("magpie"),
            "web_search",
            json!({"query": "alpha"}),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("call on A");
    assert!(!call.is_error);
    let a_requests_after_call = server_a.request_count();
    assert!(
        server_a
            .requests()
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer token-alpha"))
    );
    assert!(
        server_a.requests().iter().any(|request| request
            .body
            .get("method")
            .and_then(|m| m.as_str())
            == Some("tools/call"))
    );

    // Switch to B: old client is closed, cache and credential binding replaced.
    let report_b = service
        .connect(McpServerConfig::http_with_token(
            "magpie",
            server_b.base_url(),
            "token-beta",
        ))
        .await
        .expect("connect B");
    assert_eq!(report_b.status, McpStatus::Connected);
    assert!(report_b.generation > generation_a);
    let a_requests_after_switch = server_a.requests();
    let extra_a = &a_requests_after_switch[a_requests_after_call..];
    assert!(
        extra_a.len() <= 1 && extra_a.iter().all(|request| request.method == "DELETE"),
        "switching may only close the old HTTP session, not call/list it: {extra_a:?}"
    );
    assert!(
        extra_a
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer token-alpha"))
    );

    let call_b = service
        .call_authorized_tool(
            Some("magpie"),
            "web_search",
            json!({"query": "beta"}),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("call on B");
    assert!(!call_b.is_error);
    assert_eq!(server_b.calls_for("web_search").len(), 1);
    assert!(
        server_b
            .requests()
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer token-beta")),
        "server B must only ever see its own token"
    );
    assert!(
        server_a
            .requests()
            .iter()
            .all(|request| request.header("authorization") != Some("Bearer token-beta"))
    );
    assert_eq!(
        server_a.request_count(),
        a_requests_after_switch.len(),
        "old server receives nothing after switch beyond session close"
    );

    // Switching to a server without the right credential fails and withdraws
    // the previously authorized catalog.
    let server_c = MockMcpServer::start().await;
    server_c.set_required_bearer(Some("token-gamma"));
    let err = service
        .connect(McpServerConfig::http("magpie", server_c.base_url()))
        .await
        .expect_err("missing token must fail auth");
    assert_eq!(err, McpServiceError::AuthFailed);
    assert!(
        server_c
            .requests()
            .iter()
            .all(|request| request.header("authorization").is_none())
    );
    assert!(service.snapshot().await.status.is_degraded());
    assert!(!service.is_tool_authorized("magpie", "web_search").await);
    let err = service
        .call_authorized_tool(
            None,
            "web_search",
            json!({"query": "must-not-run"}),
            Duration::from_secs(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("catalog must be empty after failed switch");
    assert_eq!(err, McpServiceError::NotConnected);
    assert_eq!(server_b.calls_for("web_search").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_origin_redirect_never_forwards_credentials() {
    let server_a = MockMcpServer::start().await;
    let server_b = MockMcpServer::start().await;
    server_a.set_redirect_all(Some((302, server_b.base_url())));
    let service = McpService::new(default_policy());
    let result = service
        .connect(
            McpServerConfig::http_with_token(
                "magpie",
                server_a.base_url(),
                "secret-redirect-token",
            )
            .with_call_timeout(Duration::from_secs(2)),
        )
        .await;
    assert!(
        result.is_err(),
        "cross-origin redirect must not be silently followed"
    );
    assert_eq!(
        server_b.request_count(),
        0,
        "redirect target must receive zero requests (and no credential)"
    );
    assert!(
        server_a
            .requests()
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer secret-redirect-token"))
    );
    assert!(service.snapshot().await.status.is_degraded());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_mcp_supports_sse_responses_and_session_header() {
    let mcp = MockMcpServer::start().await;
    mcp.set_sse_responses(true);
    let service = McpService::new(default_policy());
    let report = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect with SSE responses");
    assert_eq!(report.status, McpStatus::Connected);
    assert_eq!(
        report
            .allowed_tools
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["web_fetch".to_string(), "web_search".to_string()])
    );
    assert_eq!(
        mcp.requests()[0].header("accept"),
        Some("application/json, text/event-stream")
    );
    let result = service
        .call_authorized_tool(
            Some("magpie"),
            "web_search",
            json!({"query": "sse", "max_results": 1}),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("SSE tool call");
    assert!(!result.is_error);
    assert_eq!(mcp.calls_for("web_search").len(), 1);
    let serialized = serde_json::to_string(&result.content).unwrap_or_default();
    assert!(serialized.contains("Mock result"), "content: {serialized}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_timeout_and_failure_window_layout_are_reported_as_degraded() {
    let mcp = MockMcpServer::start().await;
    mcp.set_global_delay(Duration::from_millis(900));
    let service = McpService::new(default_policy());
    let started = Instant::now();
    let err = service
        .connect(
            McpServerConfig::http("magpie", mcp.base_url())
                .with_call_timeout(Duration::from_millis(120)),
        )
        .await
        .expect_err("connect must time out");
    assert!(
        started.elapsed() < Duration::from_millis(600),
        "timeout should be prompt"
    );
    let text = err.to_string();
    assert!(text.contains("超时"), "error: {text}");
    let snapshot = service.snapshot().await;
    assert!(snapshot.status.is_degraded());
    assert!(snapshot.allowed_tools.is_empty());
    assert_eq!(
        snapshot.missing_whitelist,
        vec!["web_fetch".to_string(), "web_search".to_string()]
    );
    let err = service
        .call_authorized_tool(
            None,
            "web_search",
            json!({"query": "x"}),
            Duration::from_secs(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("degraded service has no callable tools");
    assert_eq!(err, McpServiceError::NotConnected);

    // Non-auth HTTP error is degraded too.
    mcp.set_global_delay(Duration::ZERO);
    mcp.set_status_override(Some(503));
    let err = service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect_err("503 must fail connect");
    assert!(
        matches!(err, McpServiceError::Failed { .. }),
        "err: {err:?}"
    );
    assert!(service.snapshot().await.status.is_degraded());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_provider_reports_disconnected_and_connected_behaviour() {
    let disconnected = DisconnectedSearchProvider::new();
    let query = SearchQuery {
        query: "rust search sentinel".to_string(),
        max_results: 3,
    };
    let err = disconnected
        .search(query.clone(), SearchOptions::default())
        .await
        .expect_err("disconnected search must fail explicitly");
    match &err {
        SearchError::Unavailable { message } => {
            assert!(message.contains("未连接"), "message: {message}");
            assert!(
                !message.contains("rust search sentinel"),
                "query must not leak: {message}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(err.user_message().contains("未连接"));

    let mcp = MockMcpServer::start().await;
    let service = Arc::new(McpService::new(default_policy()));
    // Before connect the MCP-backed adapter also degrades explicitly.
    let provider = McpSearchProvider::new(Arc::clone(&service)).with_server("magpie");
    let err = provider
        .search(query.clone(), SearchOptions::default())
        .await
        .expect_err("service not connected");
    assert!(matches!(err, SearchError::Unavailable { .. }));
    assert_eq!(mcp.total_calls(), 0);

    service
        .connect(McpServerConfig::http("magpie", mcp.base_url()))
        .await
        .expect("connect");
    let options = SearchOptions {
        timeout: Duration::from_secs(2),
        cancel: CancellationToken::new(),
    };
    let results = provider
        .search(
            SearchQuery {
                query: "rust".to_string(),
                max_results: 2,
            },
            options,
        )
        .await
        .expect("connected search");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].url, "https://mock.example/1/rust");
    assert_eq!(results[0].source, "mock-mcp");
    assert!(results[0].snippet.contains("Snippet 1"));
    assert_eq!(mcp.calls_for("web_search").len(), 1);
    assert_eq!(mcp.calls_for("web_search")[0].arguments["query"], "rust");

    // Pre-cancelled call never reaches the server.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let err = provider
        .search(
            query.clone(),
            SearchOptions {
                timeout: Duration::from_secs(2),
                cancel: cancelled,
            },
        )
        .await
        .expect_err("cancelled");
    assert_eq!(err, SearchError::Cancelled);
    assert_eq!(mcp.calls_for("web_search").len(), 1);

    // Dispatched timeout maps to SearchError::Timeout without replay.
    mcp.set_behavior(
        "web_search",
        ToolBehavior::DelayNormal(Duration::from_millis(400)),
    );
    let err = provider
        .search(
            query.clone(),
            SearchOptions {
                timeout: Duration::from_millis(80),
                cancel: CancellationToken::new(),
            },
        )
        .await
        .expect_err("timeout");
    assert_eq!(err, SearchError::Timeout);
    assert_eq!(mcp.calls_for("web_search").len(), 2);

    // Losing auth mid-session maps to AuthFailed.
    mcp.clear_behaviors();
    mcp.set_required_bearer(Some("rotated-token"));
    let err = provider
        .search(query.clone(), SearchOptions::default())
        .await
        .expect_err("auth failure");
    assert_eq!(err, SearchError::AuthFailed);
    mcp.set_required_bearer(None);

    // Disconnecting turns subsequent searches back into explicit Unavailable.
    service.disconnect().await;
    let err = provider
        .search(query, SearchOptions::default())
        .await
        .expect_err("disconnected after use");
    assert!(matches!(err, SearchError::Unavailable { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_fixture_sanitizes_env_filters_catalog_and_dies_on_disconnect_or_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pid_file = temp.path().join("fixture.pid");
    let api_key_sentinel = "sk-stdio-model-api-key-sentinel-4901";
    let secret_sentinel = "stdio-secret-token-sentinel-4902";
    // SAFETY: this integration-test binary does not mutate these variables
    // concurrently; other tests pass explicit config values.
    unsafe {
        std::env::set_var("OPENAI_API_KEY", api_key_sentinel);
        std::env::set_var("METIS_TEST_SECRET_TOKEN", secret_sentinel);
        std::env::set_var("METIS_TEST_ALLOWLISTED", "allowed-inherited-value");
        std::env::set_var("METIS_TEST_DROPPED", "dropped-value");
    }

    let policy: Arc<dyn ToolPolicy> = Arc::new(
        ReadOnlyToolPolicy::empty()
            .with_tool("fixture", "env_probe")
            .with_tool("fixture", "web_search")
            .with_tool("fixture", "web_fetch"),
    );
    let config = McpServerConfig::stdio(
        "fixture",
        env!("CARGO_BIN_EXE_metis-mcp-stdio-fixture"),
        Vec::new(),
    )
    .with_env(
        "FIXTURE_TOOLS",
        "web_search,web_fetch,env_probe,hidden_admin",
    )
    .with_env("FIXTURE_PID_FILE", pid_file.to_string_lossy().to_string())
    .with_env("EXPLICIT_FIXTURE_SETTING", "explicit-value")
    .with_inherit_env(&["METIS_TEST_ALLOWLISTED"]);

    let service = McpService::new(policy);
    let report = service
        .connect(config.clone())
        .await
        .expect("stdio connect");
    assert_eq!(report.server_name, "fixture");
    assert_eq!(report.status, McpStatus::Connected);
    assert_eq!(report.advertised_count, 4);
    let allowed: BTreeSet<String> = report.allowed_tools.iter().cloned().collect();
    assert_eq!(
        allowed,
        BTreeSet::from([
            "env_probe".to_string(),
            "web_fetch".to_string(),
            "web_search".to_string()
        ])
    );
    assert!(service.is_tool_authorized("fixture", "env_probe").await);
    assert!(!service.is_tool_authorized("fixture", "hidden_admin").await);

    let cancel = CancellationToken::new();
    let denied = service
        .call_authorized_tool(
            Some("fixture"),
            "hidden_admin",
            json!({}),
            Duration::from_secs(2),
            cancel.clone(),
        )
        .await
        .expect_err("hidden_admin must not be callable");
    assert_eq!(
        denied,
        McpServiceError::NotAuthorized {
            tool: "hidden_admin".to_string()
        }
    );

    let probe = service
        .call_authorized_tool(
            Some("fixture"),
            "env_probe",
            json!({}),
            Duration::from_secs(5),
            cancel.clone(),
        )
        .await
        .expect("env_probe call");
    assert!(!probe.is_error);
    let serialized = serde_json::to_value(&probe.content).unwrap_or_default();
    let text = serialized
        .get(0)
        .and_then(|item| item.get("text"))
        .and_then(|text| text.as_str())
        .expect("text content from env_probe");
    let env: serde_json::Value = serde_json::from_str(text).expect("env JSON");
    assert_eq!(env["EXPLICIT_FIXTURE_SETTING"], "explicit-value");
    assert_eq!(env["METIS_TEST_ALLOWLISTED"], "allowed-inherited-value");
    assert!(
        env.get("OPENAI_API_KEY").is_none(),
        "model API key leaked: {env}"
    );
    assert!(env.get("METIS_TEST_SECRET_TOKEN").is_none());
    assert!(env.get("METIS_TEST_DROPPED").is_none());
    assert!(!text.contains(api_key_sentinel));
    assert!(!text.contains(secret_sentinel));
    assert!(env.get("PATH").is_some(), "PATH should still be inherited");

    // End-to-end fixture search result parses into search items.
    let provider = McpSearchProvider::new(Arc::new(service)).with_server("fixture");
    let results = provider
        .search(
            SearchQuery {
                query: "fixture query".to_string(),
                max_results: 2,
            },
            SearchOptions {
                timeout: Duration::from_secs(5),
                cancel: cancel.clone(),
            },
        )
        .await
        .expect("fixture search");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].source, "fixture");
    assert!(results[0].title.contains("Fixture result 1"));
    let _ = provider;

    // The search provider holds the only remaining Arc<McpService>, so rebuild
    // a second connection to inspect process lifetime explicitly.
    let pid_text = wait_file_contents(&pid_file).await;
    let pid: u32 = pid_text.trim().parse().expect("pid");
    #[cfg(windows)]
    assert!(process_is_alive(pid), "fixture process should be running");

    // Fresh service: disconnect must terminate the child through the job object.
    drop(provider);
    let pid_file2 = temp.path().join("fixture2.pid");
    let service2 = McpService::new(Arc::new(
        ReadOnlyToolPolicy::empty()
            .with_tool("fixture", "env_probe")
            .with_tool("fixture", "web_search")
            .with_tool("fixture", "web_fetch"),
    ));
    let report2 = service2
        .connect(
            config
                .clone()
                .with_env("FIXTURE_PID_FILE", pid_file2.to_string_lossy().to_string()),
        )
        .await
        .expect("second stdio connect");
    assert_eq!(report2.status, McpStatus::Connected);
    let pid2: u32 = wait_file_contents(&pid_file2)
        .await
        .trim()
        .parse()
        .expect("pid2");
    #[cfg(windows)]
    assert!(process_is_alive(pid2));
    service2.disconnect().await;
    #[cfg(windows)]
    wait_until_not_alive(pid2).await;
    assert!(!service2.is_tool_authorized("fixture", "env_probe").await);

    // Closing the second connection via Drop (job handle release) must also kill.
    let pid_file3 = temp.path().join("fixture3.pid");
    let service3 = McpService::new(Arc::new(
        ReadOnlyToolPolicy::empty()
            .with_tool("fixture", "env_probe")
            .with_tool("fixture", "web_search")
            .with_tool("fixture", "web_fetch"),
    ));
    let report3 = service3
        .connect(
            config
                .clone()
                .with_env("FIXTURE_PID_FILE", pid_file3.to_string_lossy().to_string()),
        )
        .await
        .expect("third stdio connect");
    assert_eq!(report3.status, McpStatus::Connected);
    let pid3: u32 = wait_file_contents(&pid_file3)
        .await
        .trim()
        .parse()
        .expect("pid3");
    #[cfg(windows)]
    assert!(process_is_alive(pid3));
    drop(service3);
    #[cfg(windows)]
    wait_until_not_alive(pid3).await;

    // First process was already killed when its service was dropped with the
    // search provider above.
    #[cfg(windows)]
    wait_until_not_alive(pid).await;
}
