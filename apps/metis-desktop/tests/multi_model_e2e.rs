//! End-to-end integration tests for multi-provider / multi-model configuration,
//! credential isolation, remote `/models` discovery, and model switching.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_core::{AppPaths, ConfigStore, ModelConfig, RunStatus};
use metis_desktop::backend::{
    Backend, BackendEvent, FetchModelsInput, ModelProviderInput, StateSnapshot,
};
use metis_desktop::credentials::{
    CredentialStore, MODEL_CREDENTIAL_REF, MemoryCredentialStore, model_provider_credential_ref,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

struct TestCtx {
    _dir: tempfile::TempDir,
    paths: AppPaths,
    creds: Arc<MemoryCredentialStore>,
    backend: Backend,
    rx: UnboundedReceiver<BackendEvent>,
}

fn open_ctx() -> TestCtx {
    let dir = tempfile::tempdir().expect("create temp dir");
    let paths = AppPaths::from_home(dir.path());
    metis_core::ConfigStore::from_paths(&paths)
        .save(&metis_core::AppConfig::default())
        .unwrap();
    let creds = Arc::new(MemoryCredentialStore::new());
    let (tx, rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend");
    TestCtx {
        _dir: dir,
        paths,
        creds,
        backend,
        rx,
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
            panic!("timed out waiting for snapshot; last: {snap:?}");
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn spawn_models_list_server(status: u16, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    format!("http://{addr}/v1")
}

#[tokio::test]
async fn legacy_single_model_config_migrates_seamlessly_and_keeps_credential() {
    let dir = tempfile::tempdir().expect("temp dir");
    let paths = AppPaths::from_home(dir.path());
    let store = ConfigStore::from_paths(&paths);
    let legacy = metis_core::AppConfig {
        model: ModelConfig {
            endpoint: "https://legacy.example.invalid/v1".into(),
            model_name: "legacy-model-1".into(),
            credential_ref: Some(MODEL_CREDENTIAL_REF.into()),
            image_input: None,
        },
        ..Default::default()
    };
    store.save(&legacy).expect("save legacy config");

    let creds = Arc::new(MemoryCredentialStore::new());
    creds
        .seed(MODEL_CREDENTIAL_REF, "sk-legacy-key-001")
        .expect("seed legacy key");
    let (tx, _rx) = unbounded_channel();
    let backend = Backend::open(paths.clone(), creds.clone() as Arc<dyn CredentialStore>, tx)
        .expect("open backend");

    let snap = backend.snapshot();
    assert!(snap.model.configured);
    assert!(snap.model.has_api_key);
    assert_eq!(snap.model.model_name, "legacy-model-1");
    assert_eq!(snap.model.providers.len(), 1);
    assert_eq!(snap.model.providers[0].id, "default");
    assert_eq!(snap.model.selectable.len(), 1);
    assert!(snap.model.selectable[0].active);

    // Adding a second model to the legacy provider preserves the original key.
    backend
        .save_model_provider(ModelProviderInput {
            id: Some("default".into()),
            name: "旧订阅".into(),
            endpoint: "https://legacy.example.invalid/v1".into(),
            api_key: String::new(),
            clear_api_key: false,
            models: vec!["legacy-model-1".into(), "legacy-model-2".into()],
            activate_model: Some("legacy-model-2".into()),
        })
        .expect("upgrade provider");

    let snap = backend.snapshot();
    assert_eq!(snap.model.model_name, "legacy-model-2");
    assert!(snap.model.has_api_key);
    assert_eq!(snap.model.selectable.len(), 2);
    assert_eq!(
        creds.get(MODEL_CREDENTIAL_REF).unwrap().as_deref(),
        Some("sk-legacy-key-001")
    );
}

#[tokio::test]
async fn multi_provider_switch_routes_chat_to_selected_endpoint_model_and_key() {
    let mut ctx = open_ctx();
    let server_a = MockModelServer::start(vec![MockModelResponse::text("reply from A")]).await;
    let server_b = MockModelServer::start(vec![MockModelResponse::text("reply from B")]).await;

    let provider_a_id = ctx
        .backend
        .save_model_provider(ModelProviderInput {
            id: None,
            name: "本地代理".into(),
            endpoint: server_a.base_url(),
            api_key: "sk-provider-a-secret".into(),
            clear_api_key: false,
            models: vec!["model-a-fast".into(), "model-a-smart".into()],
            activate_model: Some("model-a-fast".into()),
        })
        .expect("save provider A");

    let provider_b_id = ctx
        .backend
        .save_model_provider(ModelProviderInput {
            id: None,
            name: "OpenAI".into(),
            endpoint: server_b.base_url(),
            api_key: "sk-provider-b-secret".into(),
            clear_api_key: false,
            models: vec!["gpt-4.1".into()],
            activate_model: None,
        })
        .expect("save provider B");

    // Plaintext keys must never appear in config.toml.
    let raw_toml = std::fs::read_to_string(ctx.paths.config_path()).expect("read config.toml");
    assert!(!raw_toml.contains("sk-provider-a-secret"));
    assert!(!raw_toml.contains("sk-provider-b-secret"));
    assert_eq!(
        ctx.creds
            .get(&model_provider_credential_ref(&provider_b_id))
            .unwrap()
            .as_deref(),
        Some("sk-provider-b-secret")
    );

    // Send first turn -> hits provider A with model-a-fast.
    ctx.backend
        .submit_message("hello A".into())
        .expect("submit A");
    wait_snapshot(&ctx.backend, Duration::from_secs(5), |s| {
        s.current
            .as_ref()
            .and_then(|c| c.latest_run.as_ref())
            .is_some_and(|r| r.status == RunStatus::Succeeded)
    })
    .await;
    let reqs_a = server_a.requests();
    assert_eq!(reqs_a.len(), 1);
    assert_eq!(reqs_a[0].body["model"], "model-a-fast");
    assert_eq!(
        reqs_a[0].header("authorization"),
        Some("Bearer sk-provider-a-secret")
    );

    // Switch active model to provider B's gpt-4.1 -> next turn hits server B.
    ctx.backend
        .select_active_model(&provider_b_id, "gpt-4.1")
        .expect("select provider B");
    let snap = ctx.backend.snapshot();
    assert_eq!(snap.model.model_name, "gpt-4.1");
    assert_eq!(
        snap.model.active_provider_id.as_deref(),
        Some(provider_b_id.as_str())
    );
    assert_eq!(snap.model.selectable.len(), 3);
    assert!(
        snap.model
            .selectable
            .iter()
            .any(|m| m.provider_id == provider_b_id && m.model_name == "gpt-4.1" && m.active)
    );

    ctx.backend
        .submit_message("hello B".into())
        .expect("submit B");
    wait_snapshot(&ctx.backend, Duration::from_secs(5), |s| {
        s.current
            .as_ref()
            .is_some_and(|c| c.messages.len() >= 4 && c.active_run.is_none())
    })
    .await;
    let reqs_b = server_b.requests();
    assert_eq!(reqs_b.len(), 1);
    assert_eq!(reqs_b[0].body["model"], "gpt-4.1");
    assert_eq!(
        reqs_b[0].header("authorization"),
        Some("Bearer sk-provider-b-secret")
    );

    // Delete provider B -> removes its key and falls back to provider A.
    ctx.backend
        .delete_model_provider(&provider_b_id)
        .expect("delete provider B");
    assert_eq!(
        ctx.creds
            .get(&model_provider_credential_ref(&provider_b_id))
            .unwrap(),
        None
    );
    let snap = ctx.backend.snapshot();
    assert_eq!(snap.model.providers.len(), 1);
    assert_eq!(
        snap.model.active_provider_id.as_deref(),
        Some(provider_a_id.as_str())
    );
    assert!(snap.model.has_api_key);
    let _ = ctx.rx.try_recv();
}

#[tokio::test]
async fn fetch_provider_models_returns_sorted_models_and_handles_404_gracefully() {
    let mut ctx = open_ctx();
    let ok_url = spawn_models_list_server(
        200,
        r#"{"object":"list","data":[{"id":"deepseek-v4.1-flash"},{"id":"claude-sonnet-4"}]}"#,
    )
    .await;
    ctx.backend.fetch_provider_models(FetchModelsInput {
        provider_id: None,
        endpoint: ok_url,
        api_key: "sk-fetch-secret".into(),
        clear_api_key: false,
    });
    let fetched = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(BackendEvent::ModelsFetched { result, .. }) = ctx.rx.recv().await {
                return result;
            }
        }
    })
    .await
    .expect("receive ModelsFetched");
    assert!(fetched.ok);
    assert_eq!(
        fetched.models,
        vec![
            "claude-sonnet-4".to_string(),
            "deepseek-v4.1-flash".to_string()
        ]
    );

    let not_found_url = spawn_models_list_server(404, r#"{"error":{"message":"not found"}}"#).await;
    ctx.backend.fetch_provider_models(FetchModelsInput {
        provider_id: None,
        endpoint: not_found_url,
        api_key: "sk-fetch-secret-never-leak".into(),
        clear_api_key: false,
    });
    let failed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(BackendEvent::ModelsFetched { result, .. }) = ctx.rx.recv().await {
                return result;
            }
        }
    })
    .await
    .expect("receive 404 ModelsFetched");
    assert!(!failed.ok);
    assert_eq!(failed.http_status, Some(404));
    assert!(!failed.message.contains("sk-fetch-secret-never-leak"));
}
