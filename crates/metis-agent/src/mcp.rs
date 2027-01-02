//! MCP transport, discovery, whitelist filtering and lifecycle management.
//!
//! - HTTP: yoagent's `HttpTransport` (POST JSON-RPC, same-origin redirects
//!   only, credentials only attached to the configured server).
//! - stdio: a small transport built on tokio + Windows Job Objects
//!   (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so the child (and its children)
//!   die when the connection is closed or the host process goes away.
//!   Environment inheritance is replaced by a small allowlist; model API
//!   keys never reach an MCP subprocess.
//! - Tools are always discovered with `tools/list` first and filtered by
//!   `ToolPolicy`; the convenience `McpToolAdapter::from_client` /
//!   `McpToolSource` paths are never used.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_util::sync::CancellationToken;
use yoagent::mcp::types::{
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, McpContent, McpError, McpToolCallResult,
    McpToolInfo, ServerInfo,
};
use yoagent::mcp::{HttpTransport, McpClient, McpTransport};

use crate::policy::ToolPolicy;
use crate::provider::api_key_variables;
use crate::redact::summarize_text;
use crate::secret::SecretString;

/// Environment variables inherited by stdio MCP servers by default. Everything
/// else (including all model credentials) is dropped before spawn.
pub const STDIO_INHERITED_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "TEMP",
    "TMP",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMDATA",
    "OS",
    "SYSTEMDRIVE",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

const SENSITIVE_ENV_PARTS: &[&str] = &[
    "API_KEY",
    "APIKEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "AUTHORIZATION",
    "CREDENTIAL",
    "PRIVATE_KEY",
];

pub(crate) fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SENSITIVE_ENV_PARTS.iter().any(|part| upper.contains(part))
}

/// Configure a child process environment: clear everything, inherit only the
/// allowlist (plus optional extra names), never inherit credential-looking
/// variables, then apply explicit per-server variables.
pub fn apply_sanitized_env(
    cmd: &mut Command,
    explicit_env: &HashMap<String, String>,
    extra_inherit: &[String],
) {
    cmd.env_clear();
    let mut names: Vec<String> = STDIO_INHERITED_ENV_ALLOWLIST
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    for extra in extra_inherit {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(extra)) {
            names.push(extra.clone());
        }
    }
    let blocked_keys: HashSet<String> = api_key_variables()
        .into_iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();
    for name in names {
        if is_sensitive_env_name(&name) || blocked_keys.contains(&name.to_ascii_uppercase()) {
            continue;
        }
        if let Ok(value) = std::env::var(&name) {
            cmd.env(&name, value);
        }
    }
    for (name, value) in explicit_env {
        cmd.env(name, value);
    }
}

#[derive(Clone)]
pub enum McpTransportConfig {
    Http {
        url: String,
        bearer_token: Option<SecretString>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        /// Secret-bearing environment values (stored in Windows Credential
        /// Manager on desktop and injected only at spawn). Redacted in Debug.
        env: HashMap<String, String>,
        inherit_env: Vec<String>,
        /// Optional absolute working directory for the child process.
        cwd: Option<PathBuf>,
    },
}

impl std::fmt::Debug for McpTransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { url, bearer_token } => f
                .debug_struct("Http")
                .field("url", url)
                .field("bearer_token", bearer_token)
                .finish(),
            Self::Stdio {
                command,
                args,
                env,
                inherit_env,
                cwd,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .field("inherit_env", inherit_env)
                .field("cwd", cwd)
                .finish(),
        }
    }
}

#[derive(Clone)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpTransportConfig,
    pub call_timeout: Duration,
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("call_timeout", &self.call_timeout)
            .finish()
    }
}

impl McpServerConfig {
    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: McpTransportConfig::Http {
                url: url.into(),
                bearer_token: None,
            },
            call_timeout: Duration::from_secs(30),
        }
    }

    pub fn http_with_token(
        name: impl Into<String>,
        url: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            transport: McpTransportConfig::Http {
                url: url.into(),
                bearer_token: Some(SecretString::new(token)),
            },
            call_timeout: Duration::from_secs(30),
        }
    }

    pub fn stdio(name: impl Into<String>, command: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            name: name.into(),
            transport: McpTransportConfig::Stdio {
                command: command.into(),
                args,
                env: HashMap::new(),
                inherit_env: Vec::new(),
                cwd: None,
            },
            call_timeout: Duration::from_secs(30),
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        if let McpTransportConfig::Http { bearer_token, .. } = &mut self.transport {
            *bearer_token = Some(SecretString::new(token));
        }
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        if let McpTransportConfig::Stdio { env, .. } = &mut self.transport {
            env.insert(key.into(), value.into());
        }
        self
    }

    pub fn with_inherit_env(mut self, names: &[&str]) -> Self {
        if let McpTransportConfig::Stdio { inherit_env, .. } = &mut self.transport {
            inherit_env.extend(names.iter().map(|name| (*name).to_string()));
        }
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        if let McpTransportConfig::Stdio { cwd: slot, .. } = &mut self.transport {
            *slot = Some(cwd.into());
        }
        self
    }

    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpStatus {
    Disconnected,
    Connected,
    Degraded { reason: String },
}

impl McpStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, McpStatus::Connected)
    }

    pub fn is_degraded(&self) -> bool {
        matches!(self, McpStatus::Degraded { .. })
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            McpStatus::Degraded { reason } => Some(reason),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionReport {
    pub server_name: String,
    pub status: McpStatus,
    pub advertised_count: usize,
    pub allowed_tools: Vec<String>,
    pub missing_whitelist: Vec<String>,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSnapshot {
    pub status: McpStatus,
    pub server_name: Option<String>,
    pub allowed_tools: Vec<String>,
    pub missing_whitelist: Vec<String>,
    pub generation: u64,
}

#[derive(Debug, Clone)]
pub struct CatalogTool {
    pub server_name: String,
    pub tool: McpToolInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpServiceError {
    #[error("MCP service is not connected")]
    NotConnected,
    #[error("MCP tool '{tool}' is not authorized or not in the current catalog")]
    NotAuthorized { tool: String },
    #[error("MCP authentication failed")]
    AuthFailed,
    #[error("MCP request cancelled before dispatch")]
    CancelledBeforeDispatch,
    #[error("MCP request cancelled after dispatch; result unknown")]
    CancelledAfterDispatch,
    #[error("MCP request timed out after dispatch; result unknown")]
    TimeoutAfterDispatch,
    #[error("MCP connection lost: {message}")]
    ConnectionLost { message: String },
    #[error("MCP call failed: {message}")]
    Failed { message: String },
}

struct ServiceState {
    config: Option<McpServerConfig>,
    client: Option<Arc<AsyncMutex<McpClient>>>,
    server_info: Option<ServerInfo>,
    catalog: Vec<CatalogTool>,
    /// Full `tools/list` directory (raw name + description) exposed only to
    /// settings for browsing/selection. It is never consulted for model
    /// advertisement, authorization or dispatch, and is cleared whenever the
    /// connection is torn down or its catalog refresh fails.
    discovered_tools: Vec<(String, String)>,
    missing_whitelist: Vec<String>,
    status: McpStatus,
}

impl ServiceState {
    fn new() -> Self {
        Self {
            config: None,
            client: None,
            server_info: None,
            catalog: Vec::new(),
            discovered_tools: Vec::new(),
            missing_whitelist: Vec::new(),
            status: McpStatus::Disconnected,
        }
    }
}

/// Project the raw discovery result into the settings-only directory. Names
/// and descriptions are preserved verbatim (missing descriptions become empty
/// strings); nothing here feeds authorization.
fn discovered_entries(discovered: &[McpToolInfo]) -> Vec<(String, String)> {
    discovered
        .iter()
        .map(|tool| {
            (
                tool.name.clone(),
                tool.description.clone().unwrap_or_default(),
            )
        })
        .collect()
}

/// Manages one active MCP server connection, its discovered/filtered catalog
/// and its authorization state. Switching servers tears down the old client,
/// cache and credential binding before the new server is contacted.
pub struct McpService {
    policy: Arc<dyn ToolPolicy>,
    call_timeout: Duration,
    state: AsyncMutex<ServiceState>,
    generation: AtomicU64,
}

impl McpService {
    pub fn new(policy: Arc<dyn ToolPolicy>) -> Self {
        Self {
            policy,
            call_timeout: Duration::from_secs(30),
            state: AsyncMutex::new(ServiceState::new()),
            generation: AtomicU64::new(0),
        }
    }

    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    pub fn call_timeout(&self) -> Duration {
        self.call_timeout
    }

    pub fn policy(&self) -> Arc<dyn ToolPolicy> {
        Arc::clone(&self.policy)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub async fn status(&self) -> McpStatus {
        self.state.lock().await.status.clone()
    }

    pub async fn snapshot(&self) -> McpSnapshot {
        let state = self.state.lock().await;
        McpSnapshot {
            status: state.status.clone(),
            server_name: state.config.as_ref().map(|config| config.name.clone()),
            allowed_tools: state
                .catalog
                .iter()
                .map(|entry| entry.tool.name.clone())
                .collect(),
            missing_whitelist: state.missing_whitelist.clone(),
            generation: self.generation(),
        }
    }

    /// Full set of tools advertised by the connected server (raw name and
    /// description, including unlisted tools), as discovered by the last
    /// successful `tools/list` (`yoagent` follows `nextCursor` through every
    /// page). Exposed strictly for settings browsing; using it never grants
    /// model authorization. Empty while disconnected or degraded after a
    /// failed refresh.
    pub async fn discovered_tools(&self) -> Vec<(String, String)> {
        self.state.lock().await.discovered_tools.clone()
    }

    pub async fn connect(
        &self,
        config: McpServerConfig,
    ) -> Result<ConnectionReport, McpServiceError> {
        let server_name = config.name.clone();
        let connect_timeout = config.call_timeout;

        // Switching or reconnecting always discards the previous connection,
        // its credential binding, tool cache and any authorization derived
        // from them. The network handshake below runs without holding the
        // state lock so quick model-only prompts never wait on MCP init.
        let old_client = {
            let mut state = self.state.lock().await;
            let old = state.client.take();
            state.config = None;
            state.server_info = None;
            state.catalog.clear();
            state.discovered_tools.clear();
            state.missing_whitelist.clear();
            state.status = McpStatus::Disconnected;
            old
        };
        let attempt = self.bump_generation();
        if let Some(old) = old_client {
            let guard = old.lock().await;
            let _ = guard.close().await;
        }

        let connected = tokio::time::timeout(connect_timeout, async {
            let (client, info) = build_client(&config).await?;
            let client = Arc::new(AsyncMutex::new(client));
            let discovered = {
                let guard = client.lock().await;
                match guard.list_tools().await {
                    Ok(tools) => tools,
                    Err(err) => {
                        let _ = guard.close().await;
                        return Err(map_connect_error(err));
                    }
                }
            };
            Ok::<_, McpServiceError>((client, info, discovered))
        })
        .await;
        let connected = match connected {
            Ok(result) => result,
            Err(_) => Err(McpServiceError::Failed {
                message: format!(
                    "连接 MCP 服务 '{server_name}' 超时（{} ms）",
                    connect_timeout.as_millis()
                ),
            }),
        };

        let mut state = self.state.lock().await;
        if self.generation() != attempt {
            if let Ok((client, _, _)) = connected {
                let guard = client.lock().await;
                let _ = guard.close().await;
            }
            return Err(McpServiceError::Failed {
                message: format!("连接 MCP 服务 '{server_name}' 的尝试已被更新的操作取代"),
            });
        }
        match connected {
            Ok((client, info, discovered)) => {
                let advertised_count = discovered.len();
                let discovered_tools = discovered_entries(&discovered);
                let (catalog, missing, status) =
                    filter_catalog(self.policy.as_ref(), &server_name, discovered);
                let allowed_tools = catalog
                    .iter()
                    .map(|entry| entry.tool.name.clone())
                    .collect::<Vec<_>>();
                let report = ConnectionReport {
                    server_name: server_name.clone(),
                    status: status.clone(),
                    advertised_count,
                    allowed_tools,
                    missing_whitelist: missing.clone(),
                    generation: self.bump_generation(),
                };
                state.config = Some(config);
                state.client = Some(client);
                state.server_info = info;
                state.catalog = catalog;
                state.discovered_tools = discovered_tools;
                state.missing_whitelist = missing;
                state.status = status;
                Ok(report)
            }
            Err(err) => {
                state.status = McpStatus::Degraded {
                    reason: format!("连接 MCP 服务 '{server_name}' 失败：{err}"),
                };
                state.missing_whitelist = self.policy.whitelist_for(&server_name);
                self.bump_generation();
                Err(err)
            }
        }
    }

    /// Re-run `tools/list` and replace the cache. Tools that vanished are
    /// withdrawn immediately (no stale tools stay authorized); a whitelisted
    /// tool that disappeared yields `McpStatus::Degraded` with its name.
    /// The network call happens without the state lock so model-only prompts
    /// never block behind a directory refresh.
    pub async fn refresh(&self) -> Result<ConnectionReport, McpServiceError> {
        let (client, server_name, attempt) = {
            let state = self.state.lock().await;
            let Some(client) = state.client.clone() else {
                return Err(McpServiceError::NotConnected);
            };
            let Some(server_name) = state.config.as_ref().map(|config| config.name.clone()) else {
                return Err(McpServiceError::NotConnected);
            };
            (client, server_name, self.generation())
        };
        let timeout = self.call_timeout;
        let listed = match tokio::time::timeout(timeout, async {
            let guard = client.lock().await;
            guard.list_tools().await
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(McpError::Transport(format!(
                "tools/list timed out after {} ms",
                timeout.as_millis()
            ))),
        };

        let mut state = self.state.lock().await;
        if self.generation() != attempt {
            return Err(McpServiceError::Failed {
                message: "工具目录刷新已被更新的操作取代".to_string(),
            });
        }
        match listed {
            Ok(discovered) => {
                let advertised_count = discovered.len();
                let discovered_tools = discovered_entries(&discovered);
                let (catalog, missing, status) =
                    filter_catalog(self.policy.as_ref(), &server_name, discovered);
                let allowed_tools = catalog
                    .iter()
                    .map(|entry| entry.tool.name.clone())
                    .collect::<Vec<_>>();
                let report = ConnectionReport {
                    server_name,
                    status: status.clone(),
                    advertised_count,
                    allowed_tools,
                    missing_whitelist: missing.clone(),
                    generation: self.bump_generation(),
                };
                state.catalog = catalog;
                state.discovered_tools = discovered_tools;
                state.missing_whitelist = missing;
                state.status = status;
                Ok(report)
            }
            Err(err) => {
                let mapped = map_connect_error(err);
                state.catalog.clear();
                state.discovered_tools.clear();
                state.missing_whitelist = self.policy.whitelist_for(&server_name);
                state.status = McpStatus::Degraded {
                    reason: format!("工具目录刷新失败：{mapped}"),
                };
                self.bump_generation();
                Err(mapped)
            }
        }
    }

    pub async fn disconnect(&self) {
        let mut state = self.state.lock().await;
        if let Some(client) = state.client.take() {
            let guard = client.lock().await;
            let _ = guard.close().await;
        }
        state.config = None;
        state.server_info = None;
        state.catalog.clear();
        state.discovered_tools.clear();
        state.missing_whitelist.clear();
        state.status = McpStatus::Disconnected;
        self.bump_generation();
    }

    pub(crate) async fn authorized_catalog(&self) -> Vec<CatalogTool> {
        self.state.lock().await.catalog.clone()
    }

    pub async fn is_tool_authorized(&self, server_name: &str, tool_name: &str) -> bool {
        let state = self.state.lock().await;
        let Some(config) = state.config.as_ref() else {
            return false;
        };
        if config.name != server_name || state.client.is_none() {
            return false;
        }
        state
            .catalog
            .iter()
            .any(|entry| entry.server_name == server_name && entry.tool.name == tool_name)
    }

    /// Call a tool only after checking the active server and the filtered
    /// catalog. Returns structured errors so callers can distinguish
    /// "before dispatch" from "after dispatch, result unknown".
    pub async fn call_authorized_tool(
        &self,
        server: Option<&str>,
        tool: &str,
        args: Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<McpToolCallResult, McpServiceError> {
        if cancel.is_cancelled() {
            return Err(McpServiceError::CancelledBeforeDispatch);
        }
        let client = {
            let state = self.state.lock().await;
            let Some(config) = state.config.as_ref() else {
                return Err(McpServiceError::NotConnected);
            };
            if let Some(requested) = server
                && requested != config.name
            {
                return Err(McpServiceError::NotConnected);
            }
            let allowed = state
                .catalog
                .iter()
                .any(|entry| entry.server_name == config.name && entry.tool.name == tool);
            if !allowed {
                return Err(McpServiceError::NotAuthorized {
                    tool: tool.to_string(),
                });
            }
            let Some(client) = state.client.clone() else {
                return Err(McpServiceError::NotConnected);
            };
            client
        };

        if cancel.is_cancelled() {
            return Err(McpServiceError::CancelledBeforeDispatch);
        }
        let guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(McpServiceError::CancelledBeforeDispatch),
            guard = client.lock() => guard,
        };
        if cancel.is_cancelled() {
            return Err(McpServiceError::CancelledBeforeDispatch);
        }

        let call = guard.call_tool(tool, args);
        tokio::pin!(call);
        let cancel_wait = cancel.cancelled();
        tokio::pin!(cancel_wait);
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            response = &mut call => match response {
                Ok(result) => Ok(result),
                Err(err) => Err(map_call_error(err)),
            },
            _ = &mut cancel_wait => Err(McpServiceError::CancelledAfterDispatch),
            _ = &mut deadline => Err(McpServiceError::TimeoutAfterDispatch),
        }
    }
}

fn filter_catalog(
    policy: &dyn ToolPolicy,
    server_name: &str,
    discovered: Vec<McpToolInfo>,
) -> (Vec<CatalogTool>, Vec<String>, McpStatus) {
    let advertised_count = discovered.len();
    // Policy matching lowercases tool names, so a batch with exact duplicates
    // or ASCII case variants is ambiguous: reject every spelling in that
    // group instead of exposing one and accidentally widening an existing
    // whitelist. Count the raw advertised list before filtering.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for tool in &discovered {
        *name_counts
            .entry(tool.name.to_ascii_lowercase())
            .or_default() += 1;
    }
    let mut allowed_keys: HashSet<String> = HashSet::new();
    let catalog: Vec<CatalogTool> = discovered
        .into_iter()
        .filter_map(|tool| {
            let key = tool.name.to_ascii_lowercase();
            if name_counts.get(&key) != Some(&1) {
                return None;
            }
            if !policy.is_allowed_for_model(server_name, &tool.name) {
                return None;
            }
            allowed_keys.insert(key);
            Some(CatalogTool {
                server_name: server_name.to_string(),
                tool,
            })
        })
        .collect();
    let expected = policy.whitelist_for(server_name);
    let mut missing: Vec<String> = expected
        .iter()
        .filter(|name| !allowed_keys.contains(&name.to_ascii_lowercase()))
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    let status = if expected.is_empty() {
        McpStatus::Degraded {
            reason: format!("服务 '{server_name}' 没有已授权的工具：只读白名单为空"),
        }
    } else if !missing.is_empty() {
        McpStatus::Degraded {
            reason: format!(
                "白名单失效：服务 '{server_name}' 上缺少工具 {}（可能已改名或下线，请重新核对授权）；已跳过 {} 个未授权或名称冲突工具",
                missing.join(", "),
                advertised_count.saturating_sub(allowed_keys.len())
            ),
        }
    } else {
        McpStatus::Connected
    };
    (catalog, missing, status)
}

async fn build_client(
    config: &McpServerConfig,
) -> Result<(McpClient, Option<ServerInfo>), McpServiceError> {
    match &config.transport {
        McpTransportConfig::Http { url, bearer_token } => {
            let mut transport = HttpTransport::new(url).map_err(map_connect_error)?;
            if let Some(token) = bearer_token {
                let value = format!("Bearer {}", token.expose());
                transport = transport
                    .with_header("authorization", value)
                    .map_err(map_connect_error)?;
            }
            let client = McpClient::connect_http_with(transport)
                .await
                .map_err(map_connect_error)?;
            let info = client.server_info().cloned();
            Ok((client, info))
        }
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            inherit_env,
            cwd,
        } => {
            let transport =
                JobStdioTransport::spawn_with_cwd(command, args, env, inherit_env, cwd.as_deref())
                    .await
                    .map_err(map_connect_error)?;
            let mut client = McpClient::from_transport(Box::new(transport));
            let info = client.initialize().await.map_err(map_connect_error)?;
            Ok((client, Some(info)))
        }
    }
}

fn map_connect_error(err: McpError) -> McpServiceError {
    match &err {
        McpError::Http { status, .. } if *status == 401 || *status == 403 => {
            McpServiceError::AuthFailed
        }
        _ => McpServiceError::Failed {
            message: summarize_text(&err.to_string(), 180),
        },
    }
}

fn map_call_error(err: McpError) -> McpServiceError {
    match &err {
        McpError::Http { status, .. } if *status == 401 || *status == 403 => {
            McpServiceError::AuthFailed
        }
        McpError::Transport(_) | McpError::ConnectionClosed | McpError::Io(_) => {
            McpServiceError::ConnectionLost {
                message: summarize_text(&err.to_string(), 140),
            }
        }
        _ => McpServiceError::Failed {
            message: summarize_text(&err.to_string(), 180),
        },
    }
}

pub fn mcp_content_to_text(content: &[McpContent]) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            McpContent::Text { text } => Some(text.as_str()),
            McpContent::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Stdio transport with Windows Job Object lifecycle
// ---------------------------------------------------------------------------

struct SharedStdio {
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<tokio::process::Child>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Validate one explicit environment variable name (value is never read or
/// echoed in error messages).
fn validate_explicit_env_key(name: &str) -> Result<(), String> {
    if name.is_empty() || name.trim() != name || name.chars().any(|ch| ch == '=' || ch.is_control())
    {
        return Err(format!(
            "环境变量名无效（不能为空、含首尾空白、= 或控制字符）：{name}"
        ));
    }
    Ok(())
}

fn path_extensions() -> Vec<String> {
    #[cfg(windows)]
    {
        let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        let mut exts: Vec<String> = raw
            .split(';')
            .map(|part| part.trim().to_string())
            .filter(|part| part.starts_with('.') && !part.contains(['/', '\\', '\0']))
            .collect();
        for required in [".exe", ".cmd", ".bat", ".com"] {
            if !exts.iter().any(|e| e.eq_ignore_ascii_case(required)) {
                exts.push(required.to_string());
            }
        }
        exts
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Resolve a user-supplied stdio program (bare name like `npx`/`uvx`/`python`
/// or an explicit `.exe`/`.cmd` path) to an executable file path.
///
/// On Windows Rust's `Command::new("npx")` does not search `PATHEXT` for
/// `.cmd` shims, so we resolve PATH + PATHEXT ourselves and then pass the
/// concrete file to `Command` (which safely escapes `.cmd` arguments without a
/// user-built shell string).
/// Bare command names never search `cwd` (prevents same-name binary planting
/// in the working directory); only explicit relative paths (containing a path
/// separator) resolve against `cwd`.
fn resolve_program_in_dirs(
    trimmed: &str,
    raw: &Path,
    dirs: &[PathBuf],
    exts: &[String],
) -> Option<PathBuf> {
    let has_extension = raw.extension().is_some();
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if has_extension {
            let candidate = dir.join(raw);
            if candidate.is_file() {
                return Some(candidate);
            }
        } else {
            // PATHEXT first: prefer `npx.cmd` / `python.exe` over extensionless
            // POSIX shell shims installed alongside them.
            for ext in exts {
                let candidate = dir.join(format!("{trimmed}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            let bare = dir.join(raw);
            if bare.is_file() {
                return Some(bare);
            }
        }
    }
    None
}

/// Extract only absolute, non-empty directories from a PATH value so relative
/// entries (e.g. `.` or `./bin`) can never bind a bare command to an arbitrary
/// child working directory.
fn trusted_path_dirs_from(path_env: &std::ffi::OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path_env)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .collect()
}

pub fn resolve_stdio_program(command: &str, cwd: Option<&Path>) -> Result<PathBuf, String> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err("stdio 程序路径不能为空，且不能包含 NUL 或控制字符".to_string());
    }
    let raw = Path::new(trimmed);
    let has_separator = trimmed.contains('/') || trimmed.contains('\\');
    if has_separator
        || raw.is_absolute()
        || matches!(
            raw.components().next(),
            Some(std::path::Component::Prefix(_))
        )
    {
        let base = if raw.is_absolute() {
            raw.to_path_buf()
        } else if let Some(dir) = cwd {
            dir.join(raw)
        } else {
            std::env::current_dir()
                .map(|dir| dir.join(raw))
                .unwrap_or_else(|_| raw.to_path_buf())
        };
        if base.is_file() {
            return Ok(base);
        }
        if base.extension().is_none() {
            for ext in path_extensions() {
                let mut candidate = base.clone().into_os_string();
                candidate.push(&ext);
                let candidate = PathBuf::from(candidate);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        return Err(format!("指定的 stdio 程序文件不存在：{}", base.display()));
    }

    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let dirs = trusted_path_dirs_from(&path_env);
    if let Some(found) = resolve_program_in_dirs(trimmed, raw, &dirs, &path_extensions()) {
        return Ok(found);
    }
    Err(format!(
        "在 PATH 中找不到 stdio 程序 '{trimmed}'，请确认已安装并加入 PATH，或填写完整路径"
    ))
}

/// Newline-delimited JSON-RPC over a child process's stdin/stdout.
///
/// On Windows the child is assigned to a Job Object created with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; closing the transport (or dropping
/// it, which closes the job handle) terminates the child and any descendants.
pub struct JobStdioTransport {
    shared: Arc<SharedStdio>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>>,
    closed: Arc<AtomicBool>,
    command: String,
    child_pid: Option<u32>,
    #[cfg(windows)]
    job: Mutex<Option<win_job::WindowsJob>>,
}

impl JobStdioTransport {
    pub async fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        inherit_env: &[String],
    ) -> Result<Self, McpError> {
        Self::spawn_with_cwd(command, args, env, inherit_env, None).await
    }

    pub async fn spawn_with_cwd(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
        inherit_env: &[String],
        cwd: Option<&Path>,
    ) -> Result<Self, McpError> {
        let program = resolve_stdio_program(command, cwd).map_err(McpError::Transport)?;
        for key in env.keys() {
            if let Err(error) = validate_explicit_env_key(key) {
                return Err(McpError::Transport(error));
            }
        }
        let working_dir = match cwd {
            Some(dir) => {
                let trimmed = dir.to_string_lossy();
                if trimmed.trim().is_empty() || !dir.is_absolute() || !dir.is_dir() {
                    return Err(McpError::Transport(format!(
                        "stdio 工作目录不存在、不是文件夹或不是绝对路径：{}",
                        dir.display()
                    )));
                }
                Some(dir.to_path_buf())
            }
            None => None,
        };
        let is_batch = program
            .extension()
            .map(|ext| {
                let ext = ext.to_string_lossy().to_ascii_lowercase();
                ext == "cmd" || ext == "bat"
            })
            .unwrap_or(false);

        // Pass the resolved program path and each argv element directly to
        // `tokio::process::Command` (no shell string concatenation). On Windows
        // std handles `.cmd`/`.bat` wrappers with batch-safe escaping and
        // rejects control characters that cannot be escaped safely.
        let mut cmd = Command::new(&program);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &working_dir {
            cmd.current_dir(dir);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        apply_sanitized_env(&mut cmd, env, inherit_env);
        let mut child = cmd.spawn().map_err(|e| {
            let display_name = program
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "stdio-server".to_string());
            if is_batch && e.kind() == std::io::ErrorKind::InvalidInput {
                McpError::Transport(format!(
                    "批处理包装脚本 '{display_name}' 的参数包含无法安全传递的字符（如换行）：{e}"
                ))
            } else {
                McpError::Transport(format!("启动 stdio MCP 程序 '{display_name}' 失败：{e}"))
            }
        })?;
        let child_pid = child.id();

        #[cfg(windows)]
        let job = {
            let job = win_job::WindowsJob::create_kill_on_close().map_err(|e| {
                let _ = child.start_kill();
                McpError::Transport(e)
            })?;
            if let Some(pid) = child_pid {
                job.assign_pid(pid).map_err(|e| {
                    let _ = child.start_kill();
                    McpError::Transport(e)
                })?;
            }
            Mutex::new(Some(job))
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport("failed to capture stdio MCP stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("failed to capture stdio MCP stdout".into()))?;
        let stderr = child.stderr.take();

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<JsonRpcResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<JsonRpcResponse>(line) {
                            Ok(response) => {
                                if let Some(id) = response.id
                                    && let Some(tx) = reader_pending
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&id)
                                {
                                    let _ = tx.send(response);
                                }
                            }
                            Err(error) => {
                                tracing::debug!(
                                    error = %error,
                                    "ignoring non-JSON-RPC line from stdio MCP server"
                                );
                            }
                        }
                    }
                    Err(error) => {
                        tracing::debug!(error = %error, "stdio MCP stdout read ended");
                        break;
                    }
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
            reader_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        });

        let stderr_task = stderr.map(|stderr| {
            tokio::spawn(async move {
                // Drain stderr without logging it: child diagnostics may echo
                // environment or credentials. Kept separate so a verbose child
                // cannot block on a full pipe.
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
        });

        Ok(Self {
            shared: Arc::new(SharedStdio {
                stdin: AsyncMutex::new(Some(stdin)),
                child: AsyncMutex::new(child),
                reader_task: Mutex::new(Some(reader_task)),
                stderr_task: Mutex::new(stderr_task),
            }),
            pending,
            closed,
            command: program.display().to_string(),
            child_pid,
            #[cfg(windows)]
            job,
        })
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid
    }

    async fn write_json<T: serde::Serialize>(&self, value: &T) -> Result<(), McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed);
        }
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        let mut guard = self.shared.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::ConnectionClosed);
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| McpError::Transport(format!("stdio write failed: {e}")))?;
        stdin
            .flush()
            .await
            .map_err(|e| McpError::Transport(format!("stdio flush failed: {e}")))?;
        Ok(())
    }

    fn stop_background(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Some(task) = self
            .shared
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
        if let Some(task) = self
            .shared
            .stderr_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

#[async_trait]
impl McpTransport for JobStdioTransport {
    async fn send(&self, request: JsonRpcRequest) -> Result<JsonRpcResponse, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::ConnectionClosed);
        }
        let id = request.id;
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        if let Err(error) = self.write_json(&request).await {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(error);
        }
        match rx.await {
            Ok(response) => Ok(response),
            Err(_) => {
                if self.closed.load(Ordering::SeqCst) {
                    Err(McpError::ConnectionClosed)
                } else {
                    Err(McpError::Transport(format!(
                        "stdio MCP server '{}' closed its output",
                        self.command
                    )))
                }
            }
        }
    }

    async fn notify(&self, notification: JsonRpcNotification) -> Result<(), McpError> {
        self.write_json(&notification).await
    }

    async fn close(&self) -> Result<(), McpError> {
        self.stop_background();
        {
            let mut stdin = self.shared.stdin.lock().await;
            stdin.take();
        }
        #[cfg(windows)]
        if let Some(job) = self.job.lock().unwrap_or_else(|e| e.into_inner()).take() {
            job.terminate(1);
            drop(job);
        }
        let mut child = self.shared.child.lock().await;
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        Ok(())
    }
}

impl Drop for JobStdioTransport {
    fn drop(&mut self) {
        self.stop_background();
        #[cfg(windows)]
        if let Some(job) = self.job.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // Dropping the job handle triggers JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
            drop(job);
        }
    }
}

#[cfg(windows)]
pub(crate) mod win_job {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    pub struct WindowsJob {
        handle: HANDLE,
    }

    // The handle is owned exclusively by this struct; Win32 job handles are
    // safe to use from any thread.
    unsafe impl Send for WindowsJob {}
    unsafe impl Sync for WindowsJob {}

    impl WindowsJob {
        pub fn create_kill_on_close() -> Result<Self, String> {
            // SAFETY: null security attributes and unnamed job object.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(format!(
                    "CreateJobObjectW failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                // SAFETY: plain-old-data Win32 struct; zeroed is a valid base.
                unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is a valid initialized struct for this info class.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let error = std::io::Error::last_os_error();
                // SAFETY: handle came from CreateJobObjectW and is owned here.
                unsafe { CloseHandle(handle) };
                return Err(format!("SetInformationJobObject failed: {error}"));
            }
            Ok(Self { handle })
        }

        pub fn assign_pid(&self, pid: u32) -> Result<(), String> {
            // SAFETY: opens our freshly spawned child by pid with the rights
            // required by AssignProcessToJobObject.
            let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if process.is_null() {
                return Err(format!(
                    "OpenProcess({pid}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: both handles are valid; process is closed below.
            let ok = unsafe { AssignProcessToJobObject(self.handle, process) };
            let error = if ok == 0 {
                Some(std::io::Error::last_os_error())
            } else {
                None
            };
            // SAFETY: process handle is owned by this function.
            unsafe { CloseHandle(process) };
            match error {
                Some(error) => Err(format!("AssignProcessToJobObject failed: {error}")),
                None => Ok(()),
            }
        }

        pub fn terminate(&self, exit_code: u32) {
            // SAFETY: handle is valid until Drop/close_now.
            unsafe {
                TerminateJobObject(self.handle, exit_code);
            }
        }

        pub fn close_now(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: handle is owned and freed exactly once.
                unsafe { CloseHandle(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }

    impl Drop for WindowsJob {
        fn drop(&mut self) {
            self.close_now();
        }
    }
}

#[cfg(all(test, windows))]
mod job_tests {
    use super::*;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const STILL_ACTIVE: u32 = 259;

    fn process_alive(pid: u32) -> bool {
        // SAFETY: query-only handle, closed before returning.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        // SAFETY: valid handle and out pointer.
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
        unsafe { CloseHandle(handle) };
        ok != 0 && code == STILL_ACTIVE
    }

    fn ping_path() -> String {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        format!("{root}\\System32\\ping.exe")
    }

    async fn wait_dead(pid: u32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if !process_alive(pid) {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("child process {pid} survived job handle release");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn job_object_kills_child_when_transport_is_dropped() {
        let transport = JobStdioTransport::spawn(
            &ping_path(),
            &["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            &HashMap::new(),
            &[],
        )
        .await
        .expect("spawn ping under job object");
        let pid = transport.child_pid().expect("child pid");
        assert!(process_alive(pid), "child should be running after spawn");
        drop(transport);
        wait_dead(pid).await;
    }

    #[tokio::test]
    async fn close_kills_child_and_job_release_is_idempotent() {
        let transport = JobStdioTransport::spawn(
            &ping_path(),
            &["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            &HashMap::new(),
            &[],
        )
        .await
        .expect("spawn ping under job object");
        let pid = transport.child_pid().expect("child pid");
        transport.close().await.expect("close transport");
        wait_dead(pid).await;
    }

    #[tokio::test]
    async fn env_sanitizer_drops_model_api_keys() {
        // SAFETY: test-only environment mutation; serialized by the test's
        // own process. No other test reads these variable names concurrently.
        unsafe {
            std::env::set_var("OPENAI_API_KEY", "sk-env-leak-sentinel");
            std::env::set_var("METIS_TEST_SECRET", "must-not-leak");
            std::env::set_var("METIS_SAFE_MARKER", "allowed-by-explicit-list");
        }
        let mut cmd = Command::new("cmd");
        apply_sanitized_env(
            &mut cmd,
            &HashMap::from([("EXPLICIT_FLAG".to_string(), "1".to_string())]),
            &[
                "METIS_SAFE_MARKER".to_string(),
                "OPENAI_API_KEY".to_string(),
            ],
        );
        let transport = JobStdioTransport::spawn(
            &ping_path(),
            &["-n".to_string(), "1".to_string(), "127.0.0.1".to_string()],
            &HashMap::from([("EXPLICIT_FLAG".to_string(), "1".to_string())]),
            &[
                "METIS_SAFE_MARKER".to_string(),
                "OPENAI_API_KEY".to_string(),
            ],
        )
        .await;
        assert!(transport.is_ok());
        // SAFETY: cleanup test-only environment mutation.
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("METIS_TEST_SECRET");
            std::env::remove_var("METIS_SAFE_MARKER");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ReadOnlyToolPolicy;

    fn tool(name: &str) -> McpToolInfo {
        McpToolInfo {
            name: name.to_string(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    #[test]
    fn filter_catalog_only_keeps_whitelisted_tools_and_reports_missing() {
        let policy = ReadOnlyToolPolicy::default();
        let discovered = vec![
            tool("web_search"),
            tool("web_fetch"),
            tool("bash"),
            tool("admin_tool"),
        ];
        let (catalog, missing, status) = filter_catalog(&policy, "magpie", discovered);
        let names: Vec<String> = catalog.into_iter().map(|c| c.tool.name).collect();
        assert_eq!(names, vec!["web_search", "web_fetch"]);
        assert!(missing.is_empty());
        assert_eq!(status, McpStatus::Connected);

        let (catalog, missing, status) =
            filter_catalog(&policy, "magpie", vec![tool("web_search")]);
        assert_eq!(catalog.len(), 1);
        assert_eq!(missing, vec!["web_fetch"]);
        assert!(status.is_degraded());
        let reason = status.reason().unwrap();
        assert!(reason.contains("web_fetch"));
        assert!(reason.contains("改名") || reason.contains("下线"));
    }

    #[test]
    fn filter_catalog_rejects_duplicate_and_case_conflicting_names_entirely() {
        let policy = ReadOnlyToolPolicy::empty()
            .with_tool("magpie", "web_search")
            .with_tool("magpie", "web_fetch");

        // Both case variants and both exact duplicates are rejected in full,
        // so an existing lowercase whitelist cannot expose an extra spelling.
        let (catalog, missing, status) = filter_catalog(
            &policy,
            "magpie",
            vec![
                tool("web_search"),
                tool("WEB_SEARCH"),
                tool("web_fetch"),
                tool("web_fetch"),
            ],
        );
        assert!(catalog.is_empty());
        assert_eq!(
            missing,
            vec!["web_fetch".to_string(), "web_search".to_string()]
        );
        assert!(status.is_degraded());
        let reason = status.reason().unwrap();
        assert!(reason.contains("web_fetch"));
        assert!(reason.contains("web_search"));

        // A non-conflicting unique whitelisted tool still survives.
        let (catalog, missing, status) = filter_catalog(
            &policy,
            "magpie",
            vec![tool("web_search"), tool("WEB_SEARCH"), tool("web_fetch")],
        );
        let names: Vec<String> = catalog.into_iter().map(|entry| entry.tool.name).collect();
        assert_eq!(names, vec!["web_fetch"]);
        assert_eq!(missing, vec!["web_search".to_string()]);
        assert!(status.is_degraded());
    }

    #[test]
    fn filter_catalog_matches_case_consistent_whitelist_without_false_missing() {
        let policy = ReadOnlyToolPolicy::empty()
            .with_tool("magpie", "Web_Search")
            .with_tool("magpie", "web_fetch");
        // whitelist_for returns lowercase keys even when the whitelist/config
        // spelling used mixed case.
        assert_eq!(
            policy.whitelist_for("magpie"),
            vec!["web_fetch".to_string(), "web_search".to_string()]
        );

        let (catalog, missing, status) = filter_catalog(
            &policy,
            "magpie",
            vec![tool("Web_Search"), tool("WEB_FETCH")],
        );
        let names: Vec<String> = catalog.into_iter().map(|entry| entry.tool.name).collect();
        assert_eq!(names, vec!["Web_Search", "WEB_FETCH"]);
        assert!(missing.is_empty());
        assert_eq!(status, McpStatus::Connected);
    }

    #[test]
    fn discovered_entries_preserve_names_and_fill_missing_descriptions() {
        let mut described = tool("web_search");
        described.description = Some("Search the web".to_string());
        let entries = discovered_entries(&[described, tool("hidden_admin")]);
        assert_eq!(
            entries,
            vec![
                ("web_search".to_string(), "Search the web".to_string()),
                ("hidden_admin".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn program_resolution_prefers_pathext_ignores_cwd_for_bare_and_uses_cwd_for_explicit_relative()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd_dir = temp.path().join("cwd-bin");
        let path_dir = temp.path().join("path-bin");
        std::fs::create_dir_all(&cwd_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();
        // Extensionless POSIX sh shim alongside npx.cmd: PATHEXT must win.
        std::fs::write(path_dir.join("npx"), "#!/bin/sh\n").unwrap();
        std::fs::write(path_dir.join("npx.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(cwd_dir.join("tool.exe"), b"MZ-CWD").unwrap();
        std::fs::write(path_dir.join("tool.exe"), b"MZ-PATH").unwrap();

        // Bare lookup receives only trusted PATH directories, never cwd_dir.
        let dirs = trusted_path_dirs_from(&std::env::join_paths([&path_dir]).unwrap());
        assert_eq!(dirs, vec![path_dir.clone()]);
        let exts = vec![".COM".into(), ".EXE".into(), ".BAT".into(), ".CMD".into()];
        let resolved_npx = resolve_program_in_dirs("npx", Path::new("npx"), &dirs, &exts).unwrap();
        assert_eq!(
            resolved_npx
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase(),
            "npx.cmd"
        );
        let resolved_tool =
            resolve_program_in_dirs("tool", Path::new("tool"), &dirs, &exts).unwrap();
        assert_eq!(
            resolved_tool.to_string_lossy().to_ascii_lowercase(),
            path_dir
                .join("tool.exe")
                .to_string_lossy()
                .to_ascii_lowercase()
        );

        // Relative and empty PATH entries are filtered out.
        let mixed = std::env::join_paths([
            Path::new("."),
            Path::new("rel/bin"),
            &path_dir,
            Path::new(""),
        ])
        .unwrap();
        assert_eq!(trusted_path_dirs_from(&mixed), vec![path_dir.clone()]);

        assert!(
            resolve_program_in_dirs(
                "definitely_missing_mcp_tool_xyz",
                Path::new("definitely_missing_mcp_tool_xyz"),
                &dirs,
                &exts,
            )
            .is_none()
        );
    }

    #[test]
    fn stdio_transport_and_config_debug_redact_secrets() {
        let transport_cfg = McpTransportConfig::Stdio {
            command: "npx".to_string(),
            args: vec!["-y".to_string(), "pkg".to_string()],
            env: HashMap::from([(
                "API_TOKEN".to_string(),
                "super_secret_env_value_123".to_string(),
            )]),
            inherit_env: Vec::new(),
            cwd: Some(PathBuf::from("D:\\work")),
        };
        let debug = format!("{transport_cfg:?}");
        assert!(debug.contains("API_TOKEN"));
        assert!(!debug.contains("super_secret_env_value_123"), "{debug}");

        let server_cfg = McpServerConfig::stdio("local", "npx", vec!["srv".to_string()])
            .with_env("API_TOKEN", "super_secret_env_value_123");
        let debug = format!("{server_cfg:?}");
        assert!(!debug.contains("super_secret_env_value_123"), "{debug}");
    }

    #[test]
    fn sensitive_env_names_are_classified() {
        assert!(is_sensitive_env_name("OPENAI_API_KEY"));
        assert!(is_sensitive_env_name("my_secret_value"));
        assert!(is_sensitive_env_name("Authorization"));
        assert!(!is_sensitive_env_name("PATH"));
        assert!(!is_sensitive_env_name("TEMP"));
    }
}
