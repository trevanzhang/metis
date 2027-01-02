//! Integration coverage for local stdio MCP runtime: cwd, exact argv (including
//! `.cmd` batch wrappers), secret env injection and host env sanitization, Job
//! Object reclamation of `.cmd` grandchildren, and failure paths without leaks.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use metis_agent::mcp::resolve_stdio_program;
use metis_agent::{McpServerConfig, McpService, McpStatus, ReadOnlyToolPolicy, ToolPolicy};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn policy_with(tools: &[&str]) -> Arc<dyn ToolPolicy> {
    let mut policy = ReadOnlyToolPolicy::empty();
    for tool in tools {
        policy = policy.with_tool("fixture", *tool);
    }
    Arc::new(policy)
}

fn fixture_exe() -> &'static str {
    env!("CARGO_BIN_EXE_metis-mcp-stdio-fixture")
}

fn tool_json_text(value: &Value) -> String {
    value
        .get(0)
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .expect("text content item")
        .to_string()
}

async fn call_tool(service: &McpService, tool: &str) -> Value {
    let result = service
        .call_authorized_tool(
            Some("fixture"),
            tool,
            json!({}),
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .expect("authorized tool call succeeds");
    assert!(
        !result.is_error,
        "tool returned error: {:?}",
        result.content
    );
    let serialized = serde_json::to_value(&result.content).unwrap_or_default();
    serde_json::from_str(&tool_json_text(&serialized)).expect("json tool payload")
}

fn process_is_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: standard Win32 query; handle closed before returning.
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
    {
        let _ = pid;
        false
    }
}

async fn wait_until_not_alive(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_is_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "process {pid} still alive after close"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn resolve_program_handles_exe_bare_cmd_and_errors_without_secret() {
    let exe = resolve_stdio_program(fixture_exe(), None).expect("fixture path resolves");
    assert!(exe.is_file());

    let cmd = resolve_stdio_program("cmd", None).expect("cmd resolves from PATH");
    assert!(
        cmd.extension()
            .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("exe")),
        "cmd must resolve to cmd.exe, got {cmd:?}"
    );

    let err = resolve_stdio_program("metis_missing_program_927451", None)
        .expect_err("nonexistent bare name must fail");
    assert!(err.contains("在 PATH 中找不到"), "{err}");
    assert!(!err.contains("SENTINEL_SECRET"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolve_common_windows_commands_on_host_path() {
    // Bare npx must resolve to an executable PATHEXT extension (never the
    // extensionless POSIX sh shim). python/uvx are optional on developer hosts.
    if let Ok(npx) = resolve_stdio_program("npx", None) {
        assert!(npx.is_file());
        assert!(
            npx.extension().is_some(),
            "npx should resolve to .cmd/.exe: {npx:?}"
        );
    }
    if let Ok(python) = resolve_stdio_program("python", None) {
        assert!(python.is_file());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_exe_preserves_cwd_argv_env_sanitizes_host_and_reclaims_on_disconnect_drop() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd_dir = temp.path().join("工作 目录 cwd");
    std::fs::create_dir_all(&cwd_dir).expect("create cwd");

    let host_sentinel = "sk-host-model-key-must-not-leak-77123";
    // SAFETY: only this unique sentinel variable is set; no other test in this
    // binary reads or depends on OPENAI_API_KEY inheritance.
    unsafe {
        std::env::set_var("OPENAI_API_KEY", host_sentinel);
    }

    let args = vec![
        "--flag".to_string(),
        "hello world".to_string(),
        "".to_string(),
        "\"quoted\"".to_string(),
        "中文参数".to_string(),
        "trailing\\".to_string(),
    ];
    let config = McpServerConfig::stdio("fixture", fixture_exe(), args.clone())
        .with_cwd(&cwd_dir)
        .with_env("EXPLICIT_MCP_ENV_TOKEN", "explicit-env-secret-value")
        .with_call_timeout(Duration::from_secs(8));

    let service = McpService::new(policy_with(&["exec_probe", "env_probe"]));
    let report = service.connect(config).await.expect("stdio connect");
    assert_eq!(report.status, McpStatus::Connected);
    assert_eq!(report.allowed_tools, vec!["env_probe", "exec_probe"]);

    let probe = call_tool(&service, "exec_probe").await;
    let actual_cwd = PathBuf::from(probe["cwd"].as_str().unwrap());
    let expected_cwd = cwd_dir.canonicalize().unwrap();
    let actual_canon = actual_cwd.canonicalize().unwrap();
    assert_eq!(
        actual_canon, expected_cwd,
        "cwd must be applied to child process"
    );
    let argv: Vec<String> = probe["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(&argv[1..], args.as_slice(), "exact argv roundtrip");
    let pid = probe["pid"].as_u64().unwrap() as u32;
    assert!(process_is_alive(pid));

    let env = call_tool(&service, "env_probe").await;
    assert_eq!(env["EXPLICIT_MCP_ENV_TOKEN"], "explicit-env-secret-value");
    assert!(
        env.get("OPENAI_API_KEY").is_none(),
        "host model API key must not be inherited by MCP child"
    );

    // Denied tool remains uncallable even on a connected stdio server.
    let denied = service
        .call_authorized_tool(
            Some("fixture"),
            "hidden_admin",
            json!({}),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await;
    assert!(denied.is_err());

    service.disconnect().await;
    wait_until_not_alive(pid).await;

    // Second instance dropped without explicit disconnect: Job Object / drop
    // cleanup must still terminate it.
    let drop_service = McpService::new(policy_with(&["exec_probe"]));
    drop_service
        .connect(
            McpServerConfig::stdio("fixture", fixture_exe(), Vec::new())
                .with_cwd(&cwd_dir)
                .with_call_timeout(Duration::from_secs(8)),
        )
        .await
        .expect("second stdio connect");
    let probe2 = call_tool(&drop_service, "exec_probe").await;
    let pid2 = probe2["pid"].as_u64().unwrap() as u32;
    assert!(process_is_alive(pid2));
    drop(drop_service);
    wait_until_not_alive(pid2).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cmd_wrapper_preserves_hostile_argv_without_injection_and_kills_grandchild() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd_dir = temp.path().join("batch cwd");
    std::fs::create_dir_all(&cwd_dir).unwrap();
    let wrapper = temp.path().join("wrap server.cmd");
    // Wrapper forwards argv to the real fixture binary.
    std::fs::write(
        &wrapper,
        format!("@echo off\r\n\"{}\" %*\r\n", fixture_exe()),
    )
    .unwrap();

    let marker = cwd_dir.join("PWNED_INJECTED.txt");
    let args = vec![
        format!("a&echo PWNED>{}", marker.display()),
        "a&echo PWNED>PWNED_INJECTED.txt".to_string(),
        "%COMSPEC%".to_string(),
        "\"quoted\"".to_string(),
        "end\\".to_string(),
        "".to_string(),
        "中文 & 空格".to_string(),
    ];
    let config = McpServerConfig::stdio("fixture", wrapper.to_string_lossy(), args.clone())
        .with_cwd(&cwd_dir)
        .with_call_timeout(Duration::from_secs(8));
    let service = McpService::new(policy_with(&["exec_probe"]));
    let report = service.connect(config).await.expect(".cmd stdio connect");
    assert_eq!(report.status, McpStatus::Connected);

    let probe = call_tool(&service, "exec_probe").await;
    let argv: Vec<String> = probe["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        &argv[1..],
        args.as_slice(),
        ".cmd argv must arrive verbatim without shell injection"
    );
    assert!(
        !marker.exists(),
        "command injection marker file must not exist"
    );
    assert!(
        !cwd_dir.join("PWNED_INJECTED.txt").exists(),
        "relative PWNED marker must not exist"
    );
    assert!(!Path::new("PWNED_INJECTED.txt").exists());

    // PID reported by the fixture exe is a grandchild of cmd.exe: disconnect
    // must kill it through Job Object / transport drop as well.
    let grandchild_pid = probe["pid"].as_u64().unwrap() as u32;
    assert!(process_is_alive(grandchild_pid));
    service.disconnect().await;
    wait_until_not_alive(grandchild_pid).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_spawn_failures_are_clean_and_never_echo_env_secrets() {
    let policy = policy_with(&["env_probe"]);
    let missing_cmd = McpServerConfig::stdio(
        "fixture",
        "metis_nonexistent_stdio_binary_556677",
        Vec::new(),
    )
    .with_call_timeout(Duration::from_secs(3));
    let service = McpService::new(policy.clone());
    let err = service.connect(missing_cmd).await.expect_err("must fail");
    assert!(!err.to_string().is_empty());

    let cwd = PathBuf::from("relative_cwd_dir");
    let bad_cwd = McpServerConfig::stdio("fixture", fixture_exe(), Vec::new()).with_cwd(cwd);
    let err = service
        .connect(bad_cwd)
        .await
        .expect_err("relative cwd must be rejected");
    assert!(err.to_string().contains("工作目录"), "{err}");

    let bad_env = McpServerConfig::stdio("fixture", fixture_exe(), Vec::new())
        .with_env("BAD=KEY", "TOP_SECRET_VALUE_SHOULD_NOT_ECHO_9182");
    let err = service
        .connect(bad_env)
        .await
        .expect_err("invalid env key must fail");
    let shown = format!("{err} / {err:?}");
    assert!(
        !shown.contains("TOP_SECRET_VALUE_SHOULD_NOT_ECHO_9182"),
        "{shown}"
    );

    #[cfg(windows)]
    {
        // Batch files reject embedded newlines via Rust std safe batch escaping;
        // error must not leak adjacent secret-looking content.
        let newline_args = vec!["ok\nNEWLINE_SECRET_VALUE_7744".to_string()];
        let wrapper_dir = tempfile::tempdir().unwrap();
        let wrapper = wrapper_dir.path().join("nl.cmd");
        std::fs::write(&wrapper, "@echo off\r\n").unwrap();
        let config = McpServerConfig::stdio("fixture", wrapper.to_string_lossy(), newline_args);
        let err = service
            .connect(config)
            .await
            .expect_err("newline argv fails");
        let shown = format!("{err} / {err:?}");
        assert!(!shown.contains("NEWLINE_SECRET_VALUE_7744"), "{shown}");
    }
}

#[test]
fn bare_command_never_hijacked_by_cwd_decoy_while_explicit_relative_uses_cwd() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().to_path_buf();
    let sub = cwd.join("sub dir");
    std::fs::create_dir_all(&sub).unwrap();

    // Decoy same-name executables planted in the child working directory.
    let decoy_cmd = cwd.join("cmd.exe");
    std::fs::write(&decoy_cmd, b"MZ DECOY CMD SHOULD NEVER BE PICKED").unwrap();
    let decoy_npx = cwd.join("npx.cmd");
    std::fs::write(
        &decoy_npx,
        b"@echo DECOY

",
    )
    .unwrap();
    std::fs::write(sub.join("mytool.exe"), b"MZ REAL EXPLICIT TOOL").unwrap();
    std::fs::write(sub.join("plain"), b"PLAIN EXE").unwrap();

    // Bare `cmd` resolves from trusted host PATH, never cwd decoy.
    let resolved_cmd = resolve_stdio_program("cmd", Some(&cwd)).expect("cmd from host PATH");
    assert_ne!(canonical(&resolved_cmd), canonical(&decoy_cmd));
    assert_eq!(
        resolved_cmd
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase(),
        "cmd.exe"
    );

    // Bare `npx` (when installed on host PATH) never resolves to cwd npx.cmd.
    if let Ok(resolved_npx) = resolve_stdio_program("npx", Some(&cwd)) {
        assert_ne!(canonical(&resolved_npx), canonical(&decoy_npx));
        assert_ne!(resolved_npx.parent(), Some(cwd.as_path()));
    }

    // Explicit relative paths (with separator) resolve against cwd and support PATHEXT.
    let rel_tool = resolve_stdio_program(".\\sub dir\\mytool", Some(&cwd))
        .or_else(|_| resolve_stdio_program("./sub dir/mytool", Some(&cwd)))
        .expect("explicit relative ./sub dir/mytool.exe resolves against cwd");
    assert_eq!(canonical(&rel_tool), canonical(&sub.join("mytool.exe")));

    let rel_backslash = format!("sub dir{}mytool", std::path::MAIN_SEPARATOR);
    let rel_tool2 = resolve_stdio_program(&rel_backslash, Some(&cwd))
        .expect("subdir\tool resolves against cwd");
    assert_eq!(canonical(&rel_tool2), canonical(&sub.join("mytool.exe")));

    // Absolute paths work directly.
    let abs =
        resolve_stdio_program(&sub.join("mytool.exe").to_string_lossy(), None).expect("abs path");
    assert_eq!(canonical(&abs), canonical(&sub.join("mytool.exe")));

    // Missing explicit relative file fails clearly rather than falling back to PATH.
    let missing_rel = resolve_stdio_program("./definitely_missing_rel_tool_xyz.exe", Some(&cwd));
    assert!(missing_rel.is_err());
}

fn canonical(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
