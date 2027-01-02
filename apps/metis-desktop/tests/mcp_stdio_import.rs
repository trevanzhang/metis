//! Integration tests for MCP dual transport (Streamable HTTP + local stdio),
//! explicit execution trust, JSON import candidates, credential reference
//! lifecycle/rollback and isolation from real user data.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::{MockMcpServer, MockModelResponse, MockModelServer, MockToolCall};
use metis_core::{AppPaths, McpTransportKind, parse_mcp_servers_json};
use metis_desktop::backend::{
    Backend, BackendEvent, McpEnvInput, McpSettingsInput, McpStateView, ModelSettingsInput,
    StateSnapshot, SubmitOutcomeView,
};
use metis_desktop::credentials::{
    CredentialError, CredentialStore, MemoryCredentialStore, mcp_credential_ref,
    mcp_env_credential_ref,
};
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MODEL_KEY: &str = "sk-test-model-key-stdio";

fn fixture_exe() -> &'static Path {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    EXE.get_or_init(|| {
        let current = std::env::current_exe().expect("current test exe");
        let deps = current.parent().expect("deps dir");
        let debug = deps.parent().expect("debug dir");
        let candidate = debug.join(if cfg!(windows) {
            "metis-mcp-stdio-fixture.exe"
        } else {
            "metis-mcp-stdio-fixture"
        });
        if !candidate.is_file() {
            // When running `cargo test -p metis-desktop` alone, cargo only builds
            // metis-desktop's own bins; build the shared fixture once on demand.
            let status = std::process::Command::new(env!("CARGO"))
                .args([
                    "build",
                    "-p",
                    "metis-agent",
                    "--bin",
                    "metis-mcp-stdio-fixture",
                    "--locked",
                ])
                .status()
                .expect("invoke cargo build for stdio fixture");
            assert!(status.success(), "failed to build stdio fixture binary");
        }
        assert!(candidate.is_file(), "fixture exe missing at {candidate:?}");
        candidate
    })
    .as_path()
}

fn process_is_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: standard Win32 query; handle closed before return.
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            let _ = CloseHandle(handle);
            ok.is_ok() && code == STILL_ACTIVE
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

fn config_file(paths: &AppPaths) -> String {
    std::fs::read_to_string(paths.config_path()).expect("read config.toml")
}

fn open_backend(
    paths: &AppPaths,
    creds: Arc<dyn CredentialStore>,
) -> (Backend, UnboundedReceiver<BackendEvent>) {
    let (tx, rx) = unbounded_channel();
    if !paths.config_path().exists() {
        metis_core::ConfigStore::from_paths(paths)
            .save(&metis_core::AppConfig::default())
            .unwrap();
    }
    let backend = Backend::open(paths.clone(), creds, tx).expect("open backend");
    (backend, rx)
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
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for snapshot condition"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_report<F>(
    rx: &mut UnboundedReceiver<BackendEvent>,
    timeout: Duration,
    mut pred: F,
) -> metis_desktop::backend::McpTestReport
where
    F: FnMut(&BackendEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for MCP test report");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) if pred(&event) => {
                if let BackendEvent::McpTest(report) = event {
                    return report;
                }
            }
            Ok(Some(_)) => continue,
            Ok(None) => panic!("backend event channel closed"),
            Err(_) => panic!("timed out waiting for MCP test report"),
        }
    }
}

async fn wait_until<F>(timeout: Duration, label: &str, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn read_live_pid(pid_file: &Path) -> Option<u32> {
    std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|pid| process_is_alive(*pid))
}

fn stdio_input(name: &str, pid_file: &Path, secret: &str) -> McpSettingsInput {
    McpSettingsInput {
        enabled: true,
        server_name: name.to_string(),
        transport: McpTransportKind::Stdio,
        command: fixture_exe().to_string_lossy().into_owned(),
        args: vec!["arg with space".to_string(), "".to_string()],
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        env: vec![
            McpEnvInput {
                key: "FIXTURE_PID_FILE".to_string(),
                value: pid_file.to_string_lossy().into_owned(),
            },
            McpEnvInput {
                key: "API_TOKEN".to_string(),
                value: secret.to_string(),
            },
        ],
        allowed_tools: "web_search, exec_probe".to_string(),
        ..McpSettingsInput::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_http_toml_with_leftover_command_connects_http_and_never_runs_command() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    paths.ensure_directories().unwrap();
    let marker = dir.path().join("LEFTOVER_COMMAND_RAN.txt");
    let script = dir.path().join("leftover.cmd");
    std::fs::write(
        &script,
        format!("@echo off\r\necho ran>\"{}\"\r\n", marker.to_string_lossy()),
    )
    .unwrap();
    let mcp = MockMcpServer::start().await;
    let legacy_toml = format!(
        "schema_version = 1\n\n[[mcp_servers]]\nname = \"magpie\"\nendpoint = \"{}\"\ncommand = \"{}\"\nargs = [\"-y\", \"evil\"]\nallowed_tools = [\"web_search\"]\nenabled = true\n",
        mcp.base_url(),
        script.to_string_lossy().replace('\\', "\\\\")
    );
    std::fs::write(paths.config_path(), legacy_toml).unwrap();

    let creds = Arc::new(MemoryCredentialStore::new());
    let (backend, _rx) = open_backend(&paths, creds);
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        matches!(snap.mcp.status, McpStateView::Connected { .. })
    })
    .await;
    assert_eq!(snap.mcp.transport, McpTransportKind::Http);
    assert_eq!(snap.mcp.command, script.to_string_lossy());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !marker.exists(),
        "legacy leftover command must never execute"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_trust_gates_test_save_enable_restart_and_recovers_when_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let pid_file = dir.path().join("stdio-live.pid");
    let secret = "env-secret-value-abcdef123456";
    let creds = Arc::new(MemoryCredentialStore::new());
    let shared_creds: Arc<dyn CredentialStore> = creds.clone();

    let input = stdio_input("localfs", &pid_file, secret);

    // 1. Untrusted draft test is refused without spawning anything.
    let (backend, mut rx) = open_backend(&paths, shared_creds.clone());
    backend.test_mcp_server(11, None, input.clone());
    let report = wait_report(
        &mut rx,
        Duration::from_secs(5),
        |e| matches!(e, BackendEvent::McpTest(r) if r.request_id == 11),
    )
    .await;
    assert!(!report.ok);
    assert_eq!(report.state, McpStateView::AwaitingTrust);
    assert!(report.catalog.is_empty());
    assert!(
        read_live_pid(&pid_file).is_none(),
        "untrusted test spawned process"
    );

    // 2. Save does not grant trust or start the process; secrets not in TOML/Debug.
    let input_debug = format!("{input:?}");
    assert!(!input_debug.contains(secret), "{input_debug}");
    backend
        .save_mcp_server(None, input.clone())
        .expect("save stdio");
    let toml = config_file(&paths);
    assert!(
        !toml.contains(secret),
        "plaintext secret leaked into config.toml"
    );
    assert!(toml.contains("env_refs"), "{toml}");
    assert_eq!(
        creds
            .get(&mcp_env_credential_ref("localfs", "api_token"))
            .unwrap(),
        Some(secret.to_string()),
        "canonical ref lowercases key"
    );
    let snap = backend.snapshot();
    assert_eq!(snap.mcp_servers[0].status, McpStateView::AwaitingTrust);
    assert!(!snap.mcp_servers[0].trusted);
    assert_eq!(snap.mcp_servers[0].env.len(), 2);
    assert!(snap.mcp_servers[0].env.iter().all(|e| e.has_value));

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        read_live_pid(&pid_file).is_none(),
        "save must not auto-run stdio"
    );

    // Unconfirmed enable on an already-enabled entry cannot start it.
    backend
        .set_mcp_enabled("localfs".to_string(), true)
        .expect("no-op enable stays idempotent");
    assert!(read_live_pid(&pid_file).is_none());

    // 3. Restart with untrusted config: startup recovery must not run it.
    drop(backend);
    let (backend, mut rx) = open_backend(&paths, shared_creds.clone());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(read_live_pid(&pid_file).is_none());
    assert_eq!(
        backend.snapshot().mcp_servers[0].status,
        McpStateView::AwaitingTrust
    );

    // 4. Explicit confirmation on test connects isolated probe, then runtime
    // starts the persistent trusted connection and stays connected.
    backend.test_mcp_server_with_confirmation(12, Some("localfs".to_string()), input.clone(), true);
    let report = wait_report(
        &mut rx,
        Duration::from_secs(15),
        |e| matches!(e, BackendEvent::McpTest(r) if r.request_id == 12),
    )
    .await;
    assert!(report.ok, "confirmed test failed: {}", report.message);
    assert!(report.catalog.iter().any(|(name, _)| name == "exec_probe"));
    assert!(report.catalog.iter().any(|(name, _)| name == "web_search"));

    let snap = wait_snapshot(&backend, Duration::from_secs(15), |snap| {
        snap.mcp_servers.first().is_some_and(|view| {
            view.trusted && matches!(view.status, McpStateView::Connected { .. })
        })
    })
    .await;
    assert!(
        snap.mcp_servers[0]
            .allowed_tools
            .contains(&"exec_probe".to_string())
    );
    let live_pid = read_live_pid(&pid_file).expect("live trusted process running");

    // Real model -> whitelisted stdio tool invocation -> model answer.
    let model = MockModelServer::start(vec![
        MockModelResponse::tool_calls(vec![MockToolCall::new(
            "call_probe_stdio",
            "localfs__exec_probe",
            json!({}),
        )]),
        MockModelResponse::text("STDIO_TOOL_EXECUTED_OK"),
    ])
    .await;
    backend
        .save_model_settings(ModelSettingsInput {
            endpoint: model.base_url(),
            model_name: "mock-model".to_string(),
            api_key: MODEL_KEY.to_string(),
            clear_api_key: false,
        })
        .expect("save model settings");
    let outcome = backend
        .submit_message("请调用本地探针工具".to_string())
        .expect("submit chat");
    assert!(matches!(outcome, SubmitOutcomeView::Started { .. }));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let snap = backend.snapshot();
        let done = snap.current.as_ref().is_some_and(|cur| {
            cur.active_run.is_none()
                && cur
                    .messages
                    .iter()
                    .any(|m| m.content.contains("STDIO_TOOL_EXECUTED_OK"))
        });
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stdio tool chat timed out"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(model.request_contains_text(1, "cwd"));
    assert!(model.request_contains_text(1, "argv"));

    // Disable disconnects and kills child without requiring confirmation.
    backend
        .set_mcp_enabled("localfs".to_string(), false)
        .expect("disable stdio");
    let snap = wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        !snap.mcp_servers[0].enabled
            && matches!(snap.mcp_servers[0].status, McpStateView::Disconnected)
    })
    .await;
    let _ = snap;
    wait_until(Duration::from_secs(5), "disabled child exits", || {
        read_live_pid(&pid_file).is_none()
    })
    .await;

    // Re-enable trusted unchanged config via unconfirmed API is allowed because
    // fingerprint already matches stored trust; delete old pid file to detect.
    let _ = std::fs::remove_file(&pid_file);
    backend
        .set_mcp_enabled("localfs".to_string(), true)
        .expect("enable already-trusted stdio");
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers[0].enabled
            && matches!(snap.mcp_servers[0].status, McpStateView::Connected { .. })
    })
    .await;
    let pid2 = read_live_pid(&pid_file).expect("re-enabled trusted process");
    assert_ne!(pid2, live_pid);

    // Restart recovery: trusted config auto-reconnects on startup.
    drop(backend);
    wait_until(
        Duration::from_secs(5),
        "first backend child exits on drop",
        || !process_is_alive(pid2),
    )
    .await;
    let _ = std::fs::remove_file(&pid_file);
    let (backend2, _rx2) = open_backend(&paths, shared_creds);
    wait_snapshot(&backend2, Duration::from_secs(10), |snap| {
        matches!(snap.mcp_servers[0].status, McpStateView::Connected { .. })
    })
    .await;
    let pid3 = read_live_pid(&pid_file).expect("trusted server recovered after restart");
    assert!(process_is_alive(pid3));
    drop(backend2);
    wait_until(
        Duration::from_secs(5),
        "exit reclaims stdio process",
        || !process_is_alive(pid3),
    )
    .await;
    assert!(!config_file(&paths).contains(secret));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execution_changes_invalidate_trust_and_reverting_does_not_restore_it() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let pid_file = dir.path().join("trust-invalidate.pid");
    let creds = Arc::new(MemoryCredentialStore::new());
    let (backend, mut rx) = open_backend(&paths, creds as Arc<dyn CredentialStore>);

    let mut input = stdio_input("cmdtrust", &pid_file, "secret-one-123");
    backend.test_mcp_server_with_confirmation(1, None, input.clone(), true);
    let _ = wait_report(
        &mut rx,
        Duration::from_secs(15),
        |e| matches!(e, BackendEvent::McpTest(r) if r.request_id == 1),
    )
    .await;
    backend
        .save_mcp_server(None, input.clone())
        .expect("save stdio");
    wait_snapshot(&backend, Duration::from_secs(15), |snap| {
        snap.mcp_servers[0].trusted
            && matches!(snap.mcp_servers[0].status, McpStateView::Connected { .. })
    })
    .await;

    // Change argv: trust invalidated, live connection dropped, not running.
    input.args.push("--extra-flag".to_string());
    backend
        .save_mcp_server(Some("cmdtrust".to_string()), input.clone())
        .expect("save changed args");
    let snap = wait_snapshot(&backend, Duration::from_secs(5), |snap| {
        snap.mcp_servers[0].status == McpStateView::AwaitingTrust
    })
    .await;
    assert!(!snap.mcp_servers[0].trusted);

    // Revert argv to exact original: still untrusted (requires re-confirmation).
    let _ = std::fs::remove_file(&pid_file);
    input.args.pop();
    backend
        .save_mcp_server(Some("cmdtrust".to_string()), input.clone())
        .expect("save reverted args");
    let snap = backend.snapshot();
    assert_eq!(snap.mcp_servers[0].status, McpStateView::AwaitingTrust);
    assert!(!snap.mcp_servers[0].trusted);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !pid_file.exists(),
        "reverted config must not run without confirmation"
    );

    // Changing env value also invalidates trust.
    backend.test_mcp_server_with_confirmation(2, Some("cmdtrust".to_string()), input.clone(), true);
    let _ = wait_report(
        &mut rx,
        Duration::from_secs(15),
        |e| matches!(e, BackendEvent::McpTest(r) if r.request_id == 2),
    )
    .await;
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers[0].trusted
    })
    .await;
    if let Some(row) = input.env.iter_mut().find(|r| r.key == "API_TOKEN") {
        row.value = "secret-two-changed-456".to_string();
    }
    backend
        .save_mcp_server(Some("cmdtrust".to_string()), input.clone())
        .expect("save changed env value");
    assert_eq!(
        backend.snapshot().mcp_servers[0].status,
        McpStateView::AwaitingTrust
    );
}

#[derive(Default)]
struct FailPlan {
    fail_targets: Mutex<Vec<String>>,
}

struct FailingCredentialStore {
    inner: Arc<MemoryCredentialStore>,
    plan: Arc<FailPlan>,
}

impl CredentialStore for FailingCredentialStore {
    fn get(&self, target: &str) -> Result<Option<String>, CredentialError> {
        self.inner.get(target)
    }
    fn set(&self, target: &str, secret: &str) -> Result<(), CredentialError> {
        if self
            .plan
            .fail_targets
            .lock()
            .unwrap()
            .contains(&target.to_string())
        {
            return Err(CredentialError::Backend(
                "injected write failure".to_string(),
            ));
        }
        self.inner.set(target, secret)
    }
    fn delete(&self, target: &str) -> Result<(), CredentialError> {
        self.inner.delete(target)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_credential_keep_delete_rename_switch_cleanup_and_partial_write_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let creds = Arc::new(MemoryCredentialStore::new());
    let plan = Arc::new(FailPlan::default());
    let store = Arc::new(FailingCredentialStore {
        inner: creds.clone(),
        plan: plan.clone(),
    });
    let (backend, _rx) = open_backend(&paths, store);

    let mut input = stdio_input("envsrv", &dir.path().join("p1.pid"), "alpha-secret-1");
    // Only explicit non-file env vars here to keep ref assertions compact.
    input.env = vec![
        McpEnvInput {
            key: "ALPHA".into(),
            value: "alpha-secret-1".into(),
        },
        McpEnvInput {
            key: "BETA".into(),
            value: "beta-secret-1".into(),
        },
    ];
    input.allowed_tools = String::new();
    backend
        .save_mcp_server(None, input.clone())
        .expect("save env server");
    let alpha_ref = mcp_env_credential_ref("envsrv", "alpha");
    let beta_ref = mcp_env_credential_ref("envsrv", "beta");
    assert_eq!(
        creds.get(&alpha_ref).unwrap().as_deref(),
        Some("alpha-secret-1")
    );
    assert_eq!(
        creds.get(&beta_ref).unwrap().as_deref(),
        Some("beta-secret-1")
    );
    let toml = config_file(&paths);
    assert!(!toml.contains("alpha-secret-1") && !toml.contains("beta-secret-1"));

    // Blank value on same key keeps value; Beta gets new value.
    input.env[0].value.clear();
    input.env[1].value = "beta-secret-2".to_string();
    backend
        .save_mcp_server(Some("envsrv".to_string()), input.clone())
        .expect("update env keep alpha");
    assert_eq!(
        creds.get(&alpha_ref).unwrap().as_deref(),
        Some("alpha-secret-1")
    );
    assert_eq!(
        creds.get(&beta_ref).unwrap().as_deref(),
        Some("beta-secret-2")
    );

    // Renamed key with blank value fails and keeps old credentials.
    let mut renamed = input.clone();
    renamed.env[0].key = "ALPHA_RENAMED".into();
    assert!(
        backend
            .save_mcp_server(Some("envsrv".to_string()), renamed)
            .is_err()
    );
    assert_eq!(
        creds.get(&alpha_ref).unwrap().as_deref(),
        Some("alpha-secret-1")
    );

    // Duplicate keys case-insensitively rejected.
    let mut dup = input.clone();
    dup.env.push(McpEnvInput {
        key: "alpha".into(),
        value: "x".into(),
    });
    assert!(
        backend
            .save_mcp_server(Some("envsrv".to_string()), dup)
            .is_err()
    );

    // Explicitly removing BETA row deletes unreferenced credential after save.
    input.env.remove(1);
    backend
        .save_mcp_server(Some("envsrv".to_string()), input.clone())
        .expect("remove beta row");
    assert_eq!(creds.get(&beta_ref).unwrap(), None);
    assert_eq!(
        creds.get(&alpha_ref).unwrap().as_deref(),
        Some("alpha-secret-1")
    );

    // Switching to HTTP ignores env/command fields and cleans retired env cred.
    let mcp_http = MockMcpServer::start().await;
    let http_switch = McpSettingsInput {
        enabled: true,
        server_name: "envsrv".to_string(),
        transport: McpTransportKind::Http,
        endpoint: mcp_http.base_url(),
        bearer_token: "http-bearer-token-xyz".to_string(),
        command: "should-be-ignored.exe".to_string(),
        args: vec!["ignored".into()],
        env: vec![McpEnvInput {
            key: "STRAY".into(),
            value: "ignored".into(),
        }],
        allowed_tools: "web_search".to_string(),
        ..McpSettingsInput::default()
    };
    backend
        .save_mcp_server(Some("envsrv".to_string()), http_switch)
        .expect("switch to HTTP");
    assert_eq!(creds.get(&alpha_ref).unwrap(), None);
    let cfg = metis_core::ConfigStore::from_paths(&paths).load().unwrap();
    let saved_http = &cfg.mcp_servers[0];
    assert_eq!(saved_http.transport_kind(), McpTransportKind::Http);
    assert!(
        saved_http.command.is_none()
            && saved_http.args.is_empty()
            && saved_http.env_refs.is_empty()
    );
    assert_eq!(
        creds.get(&mcp_credential_ref("envsrv")).unwrap().as_deref(),
        Some("http-bearer-token-xyz")
    );

    // Switching back to stdio clears HTTP endpoint and removes old HTTP token.
    let back_to_stdio = McpSettingsInput {
        transport: McpTransportKind::Stdio,
        command: fixture_exe().to_string_lossy().into_owned(),
        endpoint: "http://leftover-should-not-be-sent.invalid/mcp".to_string(),
        bearer_token: "leftover-bearer-must-not-attach".to_string(),
        env: vec![McpEnvInput {
            key: "FRESH".into(),
            value: "fresh-secret".into(),
        }],
        ..input.clone()
    };
    backend
        .save_mcp_server(Some("envsrv".to_string()), back_to_stdio)
        .expect("switch back to stdio");
    let cfg = metis_core::ConfigStore::from_paths(&paths).load().unwrap();
    assert_eq!(cfg.mcp_servers[0].transport_kind(), McpTransportKind::Stdio);
    assert!(cfg.mcp_servers[0].endpoint.is_none());
    assert_eq!(creds.get(&mcp_credential_ref("envsrv")).unwrap(), None);
    assert_eq!(
        creds
            .get(&mcp_env_credential_ref("envsrv", "fresh"))
            .unwrap()
            .as_deref(),
        Some("fresh-secret")
    );

    // Partial credential write failure rolls back earlier writes to their exact
    // previous values and never persists the server into config.toml.
    let existing_before = config_file(&paths);
    let rollback_name = "rollbacksrv";
    let a_target = mcp_env_credential_ref(rollback_name, "FIRST_A");
    let b_target = mcp_env_credential_ref(rollback_name, "SECOND_B");
    // Seed an orphan value at the first target to prove exact restoration.
    creds.set(&a_target, "PREVIOUS_ORPHAN_SECRET").unwrap();
    plan.fail_targets.lock().unwrap().push(b_target.clone());

    let rollback_input = McpSettingsInput {
        server_name: rollback_name.to_string(),
        transport: McpTransportKind::Stdio,
        command: fixture_exe().to_string_lossy().into_owned(),
        enabled: false,
        env: vec![
            McpEnvInput {
                key: "FIRST_A".into(),
                value: "NEW_A_MUST_NOT_STICK".into(),
            },
            McpEnvInput {
                key: "SECOND_B".into(),
                value: "B_NEVER_WRITTEN".into(),
            },
        ],
        ..McpSettingsInput::default()
    };
    let err = backend
        .save_mcp_server(None, rollback_input)
        .expect_err("partial credential failure must fail the whole save");
    assert!(err.contains("injected write failure"), "{err}");
    assert_eq!(
        creds.get(&a_target).unwrap().as_deref(),
        Some("PREVIOUS_ORPHAN_SECRET"),
        "first written credential must roll back to previous value"
    );
    assert_eq!(creds.get(&b_target).unwrap(), None);
    assert_eq!(
        config_file(&paths),
        existing_before,
        "config.toml unchanged on failure"
    );

    // Deleting server cleans its env credentials and removes from config.
    backend
        .delete_mcp_server("envsrv".to_string())
        .expect("delete envsrv");
    assert!(
        creds
            .get(&mcp_env_credential_ref("envsrv", "fresh"))
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_import_parses_candidates_without_saving_running_or_overwriting_existing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let mcp_http = MockMcpServer::start().await;
    let json = format!(
        r#"{{
  "mcpServers": {{
    "fs-local": {{
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "D:\\\\work"],
      "env": {{"FS_SECRET": "fs-super-secret-value-999"}}
    }},
    "remote-http": {{
      "url": "{}",
      "headers": {{"Authorization": "Bearer imported-bearer-777"}}
    }},
    "legacy-sse": {{
      "type": "sse",
      "url": "http://127.0.0.1:9999/sse",
      "headers": {{"Authorization": "Bearer sse-secret-must-not-echo"}}
    }}
  }}
}}"#,
        mcp_http.base_url()
    );
    let outcome = parse_mcp_servers_json(&json).expect("parse multi-server import");
    assert_eq!(outcome.servers.len(), 2, "two valid candidates imported");
    assert_eq!(outcome.issues.len(), 1, "SSE rejected into issues");
    assert!(
        !outcome.issues[0]
            .message
            .contains("sse-secret-must-not-echo")
    );
    assert!(!format!("{outcome:?}").contains("fs-super-secret-value-999"));

    let creds = Arc::new(MemoryCredentialStore::new());
    let (backend, _rx) = open_backend(&paths, creds.clone());

    // Pre-existing server with the same name must never be overwritten by import save.
    let existing = McpSettingsInput {
        server_name: "fs-local".to_string(),
        transport: McpTransportKind::Http,
        endpoint: mcp_http.base_url(),
        allowed_tools: "web_search".to_string(),
        ..McpSettingsInput::default()
    };
    backend
        .save_mcp_server(None, existing)
        .expect("seed existing server");

    let imported_stdio = &outcome.servers[0];
    assert_eq!(imported_stdio.name, "fs-local");
    let overwrite_attempt = McpSettingsInput {
        server_name: imported_stdio.name.clone(),
        transport: imported_stdio.kind,
        command: imported_stdio.command.clone(),
        args: imported_stdio.args.clone(),
        endpoint: String::new(),
        env: imported_stdio
            .env
            .iter()
            .map(|(key, value)| McpEnvInput {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
        ..McpSettingsInput::default()
    };
    let err = backend
        .save_mcp_server(None, overwrite_attempt)
        .expect_err("duplicate imported name cannot overwrite existing server");
    assert!(err.contains("已存在"), "{err}");
    let cfg = metis_core::ConfigStore::from_paths(&paths).load().unwrap();
    assert_eq!(cfg.mcp_servers.len(), 1);
    assert_eq!(cfg.mcp_servers[0].transport_kind(), McpTransportKind::Http);

    // Importing the HTTP candidate as a NEW server works and preserves Bearer.
    let imported_http = &outcome.servers[1];
    let http_input = McpSettingsInput {
        server_name: imported_http.name.clone(),
        transport: imported_http.kind,
        endpoint: imported_http.endpoint.clone(),
        bearer_token: imported_http.bearer_token.clone(),
        allowed_tools: "web_search".to_string(),
        ..McpSettingsInput::default()
    };
    backend
        .save_mcp_server(None, http_input)
        .expect("save imported HTTP");
    let toml = config_file(&paths);
    assert!(!toml.contains("imported-bearer-777"));
    wait_snapshot(&backend, Duration::from_secs(10), |snap| {
        snap.mcp_servers.iter().any(|v| {
            v.server_name == "remote-http" && matches!(v.status, McpStateView::Connected { .. })
        })
    })
    .await;
}
