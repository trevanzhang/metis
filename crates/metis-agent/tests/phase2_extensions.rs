//! Phase 2 additions: durable history restoration and lightweight model
//! connection testing.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_agent::contracts::{ChatMessage, MessageRole};
use metis_agent::{
    AdapterConfig, AgentAdapter, ConnectionErrorKind, ProviderConfig, ReadOnlyToolPolicy,
    RunRequest, test_model_connection, test_model_connection_cancellable,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn provider(model: &MockModelServer) -> ProviderConfig {
    ProviderConfig::new(model.base_url(), "mock-model", "sk-test-secret-key")
        .expect("provider")
        .with_timeout(Duration::from_secs(5))
        .with_system_prompt("You are a test assistant.")
}

fn chat(id: &str, role: MessageRole, content: &str) -> ChatMessage {
    ChatMessage {
        id: id.to_string(),
        session_id: "session-history".to_string(),
        role,
        content: content.to_string(),
        sources: Vec::new(),
        format_version: 1,
        provider_metadata: None,
        created_at: chrono::Utc::now(),
        attachments: Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_up_restores_durable_history_and_empty_history_clears_previous_context() {
    let model = MockModelServer::start(vec![
        MockModelResponse::text("first answer"),
        MockModelResponse::text("second answer"),
    ])
    .await;
    let adapter = AgentAdapter::new(AdapterConfig::new(
        provider(&model),
        Arc::new(ReadOnlyToolPolicy::default()),
    ));
    let history = vec![
        chat("u1", MessageRole::User, "我的项目代号是 ORION-42"),
        chat("a1", MessageRole::Assistant, "好的，我记住了 ORION-42。"),
        ChatMessage {
            role: MessageRole::System,
            id: "s1".into(),
            session_id: "session-history".into(),
            content: "系统提示不应进入历史".into(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at: chrono::Utc::now(),
            attachments: Vec::new(),
        },
    ];
    let (tx, _rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(
            RunRequest::new("session-history", "run-h1", "我的代号是什么？").with_history(history),
            tx,
        )
        .await
        .expect("history run");
    assert!(outcome.status == metis_agent::contracts::RunStatus::Succeeded);
    assert_eq!(model.request_count(), 1);
    let first = model.request_body(0);
    let messages = first["messages"].as_array().expect("messages array");
    let rendered = messages
        .iter()
        .map(|m| m.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("ORION-42"));
    assert!(rendered.contains("我的项目代号是 ORION-42"));
    assert!(rendered.contains("好的，我记住了"));
    assert!(rendered.contains("我的代号是什么？"));
    assert!(!rendered.contains("系统提示不应进入历史"));

    // A second turn with empty history must not inherit the first turn's
    // context when the caller did not pass history.
    let (tx2, _rx2) = mpsc::unbounded_channel();
    adapter
        .run_turn(
            RunRequest::new("session-history", "run-h2", "全新问题"),
            tx2,
        )
        .await
        .expect("second run");
    assert_eq!(model.request_count(), 2);
    let second = model.request_body(1);
    let rendered_second = second["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|m| m.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered_second.contains("全新问题"));
    assert!(!rendered_second.contains("ORION-42"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_test_reports_success_auth_missing_and_timeout() {
    let model = MockModelServer::start(vec![
        MockModelResponse::text("ok"),
        MockModelResponse::text("").with_error(401, "invalid api key"),
        MockModelResponse::text("").with_error(404, "model not found"),
    ])
    .await;

    // A listener that delays the HTTP response headers past the client timeout.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind slow listener");
    let slow_addr = listener.local_addr().expect("slow addr");
    let slow_server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            tokio::time::sleep(Duration::from_millis(600)).await;
            use tokio::io::AsyncWriteExt as _;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });

    let ok = test_model_connection(model.base_url().as_str(), "mock-model", "sk-secret").await;
    assert!(ok.ok, "{ok:?}");
    assert_eq!(ok.http_status, Some(200));
    assert_eq!(model.request_count(), 1);
    let first = model.request_body(0);
    assert_eq!(first["model"], "mock-model");
    assert_eq!(first["max_tokens"], 1);
    assert_eq!(
        model.requests()[0].header("authorization"),
        Some("Bearer sk-secret")
    );

    let unauthorized =
        test_model_connection(model.base_url().as_str(), "mock-model", "sk-bad").await;
    assert!(!unauthorized.ok);
    assert_eq!(unauthorized.kind, Some(ConnectionErrorKind::Auth));
    assert_eq!(unauthorized.http_status, Some(401));
    assert!(!unauthorized.message.contains("sk-bad"));

    let missing = test_model_connection(model.base_url().as_str(), "missing", "sk-secret").await;
    assert!(!missing.ok);
    assert_eq!(missing.kind, Some(ConnectionErrorKind::NotFound));
    assert_eq!(missing.http_status, Some(404));

    let cancel = CancellationToken::new();
    let timed_out = test_model_connection_cancellable(
        &format!("http://{slow_addr}/v1"),
        "mock-model",
        "sk-secret",
        Duration::from_millis(120),
        cancel,
    )
    .await;
    assert!(!timed_out.ok);
    assert_eq!(
        timed_out.kind,
        Some(ConnectionErrorKind::Timeout),
        "{timed_out:?}"
    );
    slow_server.abort();

    // Pre-cancelled calls return Cancelled without another model request.
    let before = model.request_count();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let result = test_model_connection_cancellable(
        model.base_url().as_str(),
        "mock-model",
        "sk-secret",
        Duration::from_secs(2),
        cancelled,
    )
    .await;
    assert_eq!(result.kind, Some(ConnectionErrorKind::Cancelled));
    assert_eq!(model.request_count(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_test_classifies_unreachable_endpoint_as_network() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dropping listener");
    let dropped_addr = listener.local_addr().expect("addr");
    let drop_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let result = test_model_connection_cancellable(
        &format!("http://{dropped_addr}/v1"),
        "mock-model",
        "sk-secret",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await;
    let _ = drop_server.await;
    assert!(!result.ok);
    assert_eq!(
        result.kind,
        Some(ConnectionErrorKind::Network),
        "{result:?}"
    );
    assert!(!result.message.contains("sk-secret"));
}
