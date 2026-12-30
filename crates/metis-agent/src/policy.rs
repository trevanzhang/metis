//! Tool authorization policy.
//!
//! `ToolPolicy` is the execution-time gate for every tool call. The default
//! implementation is a read-only allowlist: only explicitly listed
//! `(server, tool)` pairs may be advertised to the model or dispatched, the
//! assistant's stop reason must be `ToolUse`, arguments are validated against
//! a JSON-schema subset and dangerous built-in tool names (shell/file listing
//! helpers) are hard-denied.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use metis_core::contracts::{AppPaths, ToolPolicyDecision};
use serde_json::Value;
use yoagent::StopReason;

use crate::builtin_tools::{
    BUILTIN_EDIT_FILE, BUILTIN_READ_FILE, BUILTIN_SERVER_NAME, BUILTIN_SHELL, BUILTIN_WRITE_FILE,
    builtin_tool_schema, is_protected_path, is_within_workspace_real, normalize_builtin_tool_name,
    resolve_shell_cwd, resolve_tool_path,
};

/// Where a tool call would act. The policy uses it to keep side effects out:
/// a read-only policy denies mutation and out-of-workspace targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetScope {
    /// Pure in-memory / local read-only computation.
    ReadOnly,
    /// Read-only access to external data (e.g. web search/fetch over MCP).
    ExternalRead,
    /// Local filesystem read within the agent workspace sandbox.
    LocalWorkspace {
        path: String,
        within_workspace: bool,
    },
    /// A side-effecting operation (write, delete, send, execute, ...).
    Mutation { description: String },
    /// Scope could not be determined.
    Unknown(String),
}

/// Everything the policy is allowed to consider for one tool call.
#[derive(Debug, Clone)]
pub struct ToolInvocation {
    pub server_name: String,
    pub tool_name: String,
    pub stop_reason: StopReason,
    pub parsed_args: Value,
    pub target_scope: TargetScope,
}

/// Policy contract evaluated before any tool is dispatched.
pub trait ToolPolicy: Send + Sync {
    /// Decide a concrete call after the assistant snapshot and arguments were
    /// collected.
    fn decide(&self, invocation: &ToolInvocation) -> ToolPolicyDecision;

    /// Whether this tool may be advertised to the model at all. Tools for
    /// which this returns `false` must never appear in a model request.
    fn is_allowed_for_model(&self, server_name: &str, tool_name: &str) -> bool;

    /// Tools the policy expects on a given server. Used to detect remote
    /// renames/removals and report a degraded state.
    fn whitelist_for(&self, server_name: &str) -> Vec<String>;

    fn name(&self) -> &str {
        "tool-policy"
    }
}

/// Built-in names that are always denied by the default read-only policy,
/// even if someone accidentally puts them into its allowlist.
pub const DEFAULT_DENIED_TOOL_NAMES: &[&str] = &[
    "bash",
    "shell",
    "sh",
    "powershell",
    "pwsh",
    "cmd",
    "command",
    "execute",
    "exec",
    "run_command",
    "terminal",
    "find",
    "find_files",
    "list_files",
    "glob",
    "grep",
    "rg",
    "search_files",
    "write_file",
    "edit_file",
    "delete_file",
    "remove_file",
    "rm",
    "mv",
    "move_file",
    "copy_file",
    "file_write",
    "file_delete",
    "create_file",
    "append_file",
];

const DEFAULT_MAX_ARGS_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
struct AllowedTool {
    schema: Option<Value>,
}

/// Default read-only allowlist policy.
///
/// `Default` allows only the Magpie search tools (`web_search` and
/// `web_fetch` on server `"magpie"`). Use [`ReadOnlyToolPolicy::empty`] plus
/// [`with_tool`](Self::with_tool) /
/// [`with_tool_schema`](Self::with_tool_schema) to compose a narrower or
/// different whitelist.
#[derive(Debug, Clone)]
pub struct ReadOnlyToolPolicy {
    allowed: BTreeMap<(String, String), AllowedTool>,
    denied_names: HashSet<String>,
    max_args_bytes: usize,
}

impl Default for ReadOnlyToolPolicy {
    fn default() -> Self {
        Self::empty()
            .with_tool_schema(
                "magpie",
                "web_search",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1},
                        "max_results": {"type": "integer", "minimum": 1, "maximum": 50}
                    },
                    "required": ["query"],
                    "additionalProperties": true
                }),
            )
            .with_tool_schema(
                "magpie",
                "web_fetch",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "url": {"type": "string", "minLength": 1}
                    },
                    "required": ["url"],
                    "additionalProperties": true
                }),
            )
    }
}

impl ReadOnlyToolPolicy {
    /// A policy with no allowed tools at all.
    pub fn empty() -> Self {
        Self {
            allowed: BTreeMap::new(),
            denied_names: DEFAULT_DENIED_TOOL_NAMES
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect(),
            max_args_bytes: DEFAULT_MAX_ARGS_BYTES,
        }
    }

    /// Allow a read-only tool without a schema (arguments must be a JSON
    /// object).
    pub fn with_tool(self, server_name: impl Into<String>, tool_name: impl Into<String>) -> Self {
        self.with_tool_schema_opt(server_name, tool_name, None)
    }

    /// Allow a read-only tool and validate its arguments against `schema`.
    pub fn with_tool_schema(
        self,
        server_name: impl Into<String>,
        tool_name: impl Into<String>,
        schema: Value,
    ) -> Self {
        self.with_tool_schema_opt(server_name, tool_name, Some(schema))
    }

    fn with_tool_schema_opt(
        mut self,
        server_name: impl Into<String>,
        tool_name: impl Into<String>,
        schema: Option<Value>,
    ) -> Self {
        let key = (
            server_name.into().to_ascii_lowercase(),
            tool_name.into().to_ascii_lowercase(),
        );
        self.allowed.insert(key, AllowedTool { schema });
        self
    }

    pub fn with_max_args_bytes(mut self, limit: usize) -> Self {
        self.max_args_bytes = limit;
        self
    }

    pub fn is_hard_denied_name(&self, tool_name: &str) -> bool {
        self.denied_names.contains(&tool_name.to_ascii_lowercase())
    }

    fn lookup(&self, server_name: &str, tool_name: &str) -> Option<&AllowedTool> {
        let key = (
            server_name.to_ascii_lowercase(),
            tool_name.to_ascii_lowercase(),
        );
        self.allowed.get(&key)
    }

    fn effective_allowed(&self, server_name: &str, tool_name: &str) -> bool {
        !self.is_hard_denied_name(tool_name) && self.lookup(server_name, tool_name).is_some()
    }

    fn check_target_scope(&self, scope: &TargetScope) -> Result<(), String> {
        match scope {
            TargetScope::ReadOnly | TargetScope::ExternalRead => Ok(()),
            TargetScope::LocalWorkspace {
                within_workspace, ..
            } => {
                if *within_workspace {
                    Ok(())
                } else {
                    Err("target path is outside the agent workspace".to_string())
                }
            }
            TargetScope::Mutation { description } => Err(format!(
                "read-only policy refuses side-effecting target scope: {description}"
            )),
            TargetScope::Unknown(why) => Err(format!("target scope could not be verified: {why}")),
        }
    }

    fn validate_args(
        &self,
        tool_name: &str,
        allowed: &AllowedTool,
        args: &Value,
    ) -> Result<(), String> {
        let Some(obj) = args.as_object() else {
            return Err("invalid arguments: expected a JSON object".to_string());
        };
        let encoded_len = serde_json::to_vec(args)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if encoded_len > self.max_args_bytes {
            return Err(format!(
                "invalid arguments: serialized size {encoded_len} exceeds limit {}",
                self.max_args_bytes
            ));
        }
        match &allowed.schema {
            Some(schema) => validate_schema(schema, args, "$")
                .map_err(|e| format!("invalid arguments for tool '{tool_name}': {e}")),
            None => {
                let _ = obj;
                Ok(())
            }
        }
    }
}

impl ToolPolicy for ReadOnlyToolPolicy {
    fn decide(&self, invocation: &ToolInvocation) -> ToolPolicyDecision {
        let server = &invocation.server_name;
        let tool = &invocation.tool_name;

        if self.is_hard_denied_name(tool) {
            return ToolPolicyDecision::Deny {
                reason: format!(
                    "tool '{tool}' is on the built-in hard-deny list; shell/listing tools are disabled by default"
                ),
            };
        }

        match invocation.stop_reason {
            StopReason::ToolUse => {}
            StopReason::Length => {
                return ToolPolicyDecision::Deny {
                    reason: "assistant response was truncated (finish_reason=length); tool call rejected"
                        .to_string(),
                };
            }
            ref other => {
                return ToolPolicyDecision::Deny {
                    reason: format!(
                        "assistant stop reason '{}' does not permit tool execution",
                        stop_reason_label(other)
                    ),
                };
            }
        }

        let Some(allowed) = self.lookup(server, tool) else {
            return ToolPolicyDecision::Deny {
                reason: format!(
                    "tool '{tool}' on server '{server}' is not on the read-only allowlist"
                ),
            };
        };

        if let Err(reason) = self.check_target_scope(&invocation.target_scope) {
            return ToolPolicyDecision::Deny { reason };
        }

        if let Err(reason) = self.validate_args(tool, allowed, &invocation.parsed_args) {
            return ToolPolicyDecision::Deny { reason };
        }

        ToolPolicyDecision::Allow
    }

    fn is_allowed_for_model(&self, server_name: &str, tool_name: &str) -> bool {
        self.effective_allowed(server_name, tool_name)
    }

    fn whitelist_for(&self, server_name: &str) -> Vec<String> {
        let server_lower = server_name.to_ascii_lowercase();
        let mut names: Vec<String> = self
            .allowed
            .iter()
            .filter(|((server, tool), _)| {
                *server == server_lower && !self.is_hard_denied_name(tool)
            })
            .map(|((_, tool), _)| tool.clone())
            .collect();
        names.sort();
        names
    }

    fn name(&self) -> &str {
        "read-only-allowlist"
    }
}

// ---------------------------------------------------------------------------
// Metis built-in policy + read-only shell classifier
// ---------------------------------------------------------------------------

const SAFE_PIPE_CMDLETS: &[&str] = &[
    "select-object",
    "format-table",
    "format-list",
    "measure-object",
    "sort-object",
    "where-object",
    "convertto-json",
    "out-string",
];

const READONLY_FIRST_COMMANDS: &[&str] = &[
    // Windows / PowerShell probes
    "get-ciminstance",
    "get-wmiobject",
    "get-computerinfo",
    "get-volume",
    "get-psdrive",
    "get-disk",
    "get-physicaldisk",
    "get-process",
    "get-service",
    "get-netipaddress",
    "get-netadapter",
    "get-date",
    "get-location",
    "get-childitem",
    "get-item",
    "get-content",
    "get-host",
    "systeminfo",
    "hostname",
    "whoami",
    "ver",
    "wmic",
    "ipconfig",
    "where.exe",
    "nvidia-smi",
    "dxdiag",
    // Unix probes
    "uname",
    "sw_vers",
    "lscpu",
    "lsblk",
    "df",
    "free",
    "uptime",
    "date",
    "pwd",
    "ls",
    // Version / VCS probes (validated further below)
    "git",
    "rustc",
    "cargo",
    "node",
    "python",
    "python3",
];

const DESTRUCTIVE_SHELL_PATTERNS: &[&str] = &[
    "format-volume",
    "clear-disk",
    "remove-partition",
    "initialize-disk",
    "diskpart",
    "bcdedit",
    "bootrec",
    "reg delete",
    "reg add",
    "reg import",
    "vssadmin delete",
    "wbadmin delete",
    "cipher /w",
    "shutdown",
    "restart-computer",
    "stop-computer",
    "reboot",
    "poweroff",
    "halt",
    "remove-item -recurse -force c:\\",
    "remove-item -recurse -force c:/",
    "rm -rf /",
    "rm -fr /",
    "rm -rf ~",
    "rm -rf $home",
    "rm -rf .",
    "chmod -r 777 /",
    "chown -r",
    "mkfs",
    "dd if=",
    "fdisk",
    "parted ",
    ":(){",
    "fork bomb",
    "kill -9 -1",
    "> /dev/sd",
    "del /f /s /q c:\\",
    "rd /s /q c:\\",
    "del /s /q c:\\",
    "rmdir /s /q c:\\",
    "format c:",
    "format d:",
];

fn normalize_command_text(command: &str) -> String {
    command.to_ascii_lowercase().replace('\\', "/")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn protected_literal_mentioned(normalized: &str) -> bool {
    if normalized.contains("config.toml") || normalized.contains("metis.db") {
        return true;
    }
    if normalized.contains("localappdata%/metis")
        || normalized.contains("localappdata/metis")
        || normalized.contains("appdata/local/metis")
    {
        return true;
    }
    for token in [".metis", "metis_home"] {
        let mut search_from = 0;
        while let Some(found) = normalized[search_from..].find(token) {
            let idx = search_from + found;
            let prefix_ok = token != ".metis"
                || idx == 0
                || !normalized[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric());
            if prefix_ok {
                let rest = &normalized[idx + token.len()..];
                let rest = rest.trim_start_matches(['%', '}', '"', '\'']);
                if !rest.starts_with("/workspace") {
                    return true;
                }
            }
            search_from = idx + token.len();
        }
    }
    false
}

fn path_key(path: &std::path::Path) -> String {
    let key = metis_core::normalize_path(path)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// Whether a shell command string references protected Metis config/data
/// paths (config.toml, metis.db, data dir, or home dir outside the workspace).
pub fn command_touches_protected_path(paths: &AppPaths, command: &str) -> bool {
    let normalized = normalize_command_text(command);
    if protected_literal_mentioned(&normalized) {
        return true;
    }
    for protected in [
        path_key(&paths.database_path()),
        path_key(&paths.config_path()),
        path_key(&paths.data_dir),
    ] {
        if !protected.is_empty() && normalized.contains(&protected) {
            return true;
        }
    }
    let workspace = path_key(&paths.workspace_dir);
    let home = path_key(&paths.home_dir);
    let mut stripped = normalized;
    if !workspace.is_empty() {
        stripped = stripped.replace(&workspace, "");
    }
    !home.is_empty() && stripped.contains(&home)
}

/// Commands that are destructive to the host and always hard-denied, even if
/// the user would otherwise be asked to approve them.
pub fn is_destructive_shell_command(command: &str) -> bool {
    let normalized = collapse_whitespace(&normalize_command_text(command));
    DESTRUCTIVE_SHELL_PATTERNS
        .iter()
        .any(|pattern| normalized.contains(pattern))
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    for ch in input.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    has_token = true;
                } else if ch.is_whitespace() {
                    if has_token {
                        words.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                } else {
                    current.push(ch);
                    has_token = true;
                }
            }
        }
    }
    if quote.is_some() {
        return Vec::new();
    }
    if has_token {
        words.push(current);
    }
    words
}

fn is_allowed_first_command(command: &str, words: &[String]) -> bool {
    let args: Vec<String> = words[1..]
        .iter()
        .map(|word| word.to_ascii_lowercase())
        .collect();
    let base = if command == "where.exe" {
        "where.exe"
    } else {
        command.strip_suffix(".exe").unwrap_or(command)
    };
    match base {
        "git" => {
            let Some(sub) = args.first() else {
                return false;
            };
            match sub.as_str() {
                "status" => true,
                "log" => !args.iter().any(|arg| arg.contains("--output")),
                "diff" => !args
                    .iter()
                    .any(|arg| arg.contains("--output") || arg.contains("--ext-diff")),
                "branch" => args[1..].iter().all(|arg| {
                    matches!(
                        arg.as_str(),
                        "-a" | "--all"
                            | "-r"
                            | "--remotes"
                            | "-v"
                            | "-vv"
                            | "--list"
                            | "-l"
                            | "--show-current"
                    )
                }),
                _ => false,
            }
        }
        "rustc" => args.len() == 1 && matches!(args[0].as_str(), "--version" | "-v" | "-V"),
        "cargo" => {
            args.len() == 1 && matches!(args[0].as_str(), "--version" | "-v" | "-V" | "version")
        }
        "node" => args.len() == 1 && matches!(args[0].as_str(), "--version" | "-v" | "-V"),
        "python" | "python3" => {
            args.len() == 1 && matches!(args[0].as_str(), "--version" | "-v" | "-V")
        }
        "date" => !args
            .iter()
            .any(|arg| arg == "-s" || arg == "--set" || arg.starts_with("--set=")),
        "hostname" => args.iter().all(|arg| arg.starts_with('-')),
        "wmic" => !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "call" | "create" | "delete" | "set" | "terminate"
            )
        }),
        "dxdiag" => !args
            .iter()
            .any(|arg| matches!(arg.as_str(), "/t" | "/x" | "/whql")),
        _ => READONLY_FIRST_COMMANDS.contains(&base),
    }
}

/// Conservative classifier for pure read-only probe commands that may run
/// without user approval.
///
/// Only a single command is accepted: no `;`, `&&`, `||`, background `&`,
/// backticks, `$()`, subshells/script blocks, redirection (`>`/`<`), or
/// newlines. Pipes are allowed only into a short list of read-only filter /
/// format cmdlets. The first command must come from an explicit whitelist and
/// its arguments must not reference protected config/data paths.
pub fn is_safe_readonly_shell_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains(['\n', '\r', ';', '`', '>', '<', '&', '(', ')', '{', '}']) {
        return false;
    }
    if trimmed.contains("$(") {
        return false;
    }
    let normalized = normalize_command_text(trimmed);
    if protected_literal_mentioned(&normalized) || is_destructive_shell_command(trimmed) {
        return false;
    }
    let segments: Vec<&str> = trimmed.split('|').map(str::trim).collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    for (index, segment) in segments.iter().enumerate() {
        let words = split_shell_words(segment);
        if words.is_empty() {
            return false;
        }
        let first = words[0].to_ascii_lowercase();
        if index == 0 {
            if !is_allowed_first_command(&first, &words) {
                return false;
            }
        } else if !SAFE_PIPE_CMDLETS.contains(&first.as_str()) {
            return false;
        }
    }
    true
}

/// Three-tier policy for Metis's native built-in tools plus the existing MCP
/// read-only whitelist.
///
/// - Hard `Deny`: protected config/data paths, shell commands touching them,
///   destructive host commands.
/// - Auto `Allow`: non-protected `read_file`, workspace-contained
///   `write_file`/`edit_file`, and shell commands matching
///   [`is_safe_readonly_shell_command`].
/// - `RequireApproval`: writes/edits outside the workspace and any other shell
///   command, with the full command / target path and cwd in the summary.
#[derive(Clone)]
pub struct MetisToolPolicy {
    paths: AppPaths,
    mcp: Arc<dyn ToolPolicy>,
}

impl MetisToolPolicy {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            mcp: Arc::new(ReadOnlyToolPolicy::empty()),
        }
    }

    pub fn with_mcp_policy(mut self, mcp: Arc<dyn ToolPolicy>) -> Self {
        self.mcp = mcp;
        self
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    fn denial(reason: impl Into<String>) -> ToolPolicyDecision {
        ToolPolicyDecision::Deny {
            reason: reason.into(),
        }
    }

    fn builtin_decide(
        &self,
        tool: &str,
        args: &Value,
        stop_reason: &StopReason,
    ) -> ToolPolicyDecision {
        match stop_reason {
            StopReason::ToolUse => {}
            StopReason::Length => {
                return Self::denial(
                    "assistant response was truncated (finish_reason=length); tool call rejected",
                );
            }
            other => {
                return Self::denial(format!(
                    "assistant stop reason '{}' does not permit tool execution",
                    stop_reason_label(other)
                ));
            }
        }
        let Some(schema) = builtin_tool_schema(tool) else {
            return Self::denial(format!("unknown built-in tool '{tool}' is not allowed"));
        };
        if let Err(error) = validate_schema(&schema, args, "$") {
            return Self::denial(format!(
                "invalid arguments for built-in tool '{tool}': {error}"
            ));
        }
        match tool {
            BUILTIN_READ_FILE => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    return Self::denial("invalid arguments: missing 'path'");
                };
                let resolved = resolve_tool_path(&self.paths, path);
                if is_protected_path(&self.paths, &resolved) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__{tool}' cannot access protected configuration or data path '{}'",
                        resolved.display()
                    ));
                }
                ToolPolicyDecision::Allow
            }
            BUILTIN_WRITE_FILE | BUILTIN_EDIT_FILE => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    return Self::denial("invalid arguments: missing 'path'");
                };
                let resolved = resolve_tool_path(&self.paths, path);
                if is_protected_path(&self.paths, &resolved) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__{tool}' cannot modify protected configuration or data path '{}'",
                        resolved.display()
                    ));
                }
                if is_within_workspace_real(&self.paths, &resolved) {
                    ToolPolicyDecision::Allow
                } else {
                    let workspace = metis_core::normalize_path(&self.paths.workspace_dir);
                    let action = if tool == BUILTIN_WRITE_FILE {
                        "写入"
                    } else {
                        "编辑"
                    };
                    ToolPolicyDecision::RequireApproval {
                        summary: format!(
                            "工具 {BUILTIN_SERVER_NAME}__{tool} 请求{action}工作区外路径：\n目标路径：{}\n工作目录：{}",
                            resolved.display(),
                            workspace.display()
                        ),
                    }
                }
            }
            BUILTIN_SHELL => {
                let Some(command) = args.get("command").and_then(Value::as_str) else {
                    return Self::denial("invalid arguments: missing 'command'");
                };
                let cwd_arg = args.get("cwd").and_then(Value::as_str);
                let cwd = resolve_shell_cwd(&self.paths, cwd_arg);
                if is_protected_path(&self.paths, &cwd) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__shell' cannot run in protected directory '{}'",
                        cwd.display()
                    ));
                }
                if command_touches_protected_path(&self.paths, command) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__shell' command references protected configuration or data paths"
                    ));
                }
                if is_destructive_shell_command(command) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__shell' command is destructive and always denied"
                    ));
                }
                if is_safe_readonly_shell_command(command) {
                    ToolPolicyDecision::Allow
                } else {
                    ToolPolicyDecision::RequireApproval {
                        summary: format!(
                            "工具 {BUILTIN_SERVER_NAME}__shell 请求执行命令：\n{command}\n工作目录：{}",
                            cwd.display()
                        ),
                    }
                }
            }
            _ => Self::denial(format!("unknown built-in tool '{tool}' is not allowed")),
        }
    }
}

impl ToolPolicy for MetisToolPolicy {
    fn decide(&self, invocation: &ToolInvocation) -> ToolPolicyDecision {
        let raw_tool = invocation.tool_name.as_str();
        let is_builtin = invocation
            .server_name
            .eq_ignore_ascii_case(BUILTIN_SERVER_NAME)
            || raw_tool.starts_with("builtin__");
        if !is_builtin {
            return self.mcp.decide(invocation);
        }
        let tool = normalize_builtin_tool_name(raw_tool);
        self.builtin_decide(tool, &invocation.parsed_args, &invocation.stop_reason)
    }

    fn is_allowed_for_model(&self, server_name: &str, tool_name: &str) -> bool {
        let is_builtin = server_name.eq_ignore_ascii_case(BUILTIN_SERVER_NAME)
            || tool_name.starts_with("builtin__");
        if is_builtin {
            matches!(
                normalize_builtin_tool_name(tool_name),
                BUILTIN_READ_FILE | BUILTIN_WRITE_FILE | BUILTIN_EDIT_FILE | BUILTIN_SHELL
            )
        } else {
            self.mcp.is_allowed_for_model(server_name, tool_name)
        }
    }

    fn whitelist_for(&self, server_name: &str) -> Vec<String> {
        if server_name.eq_ignore_ascii_case(BUILTIN_SERVER_NAME) {
            let mut names = vec![
                BUILTIN_EDIT_FILE.to_string(),
                BUILTIN_READ_FILE.to_string(),
                BUILTIN_SHELL.to_string(),
                BUILTIN_WRITE_FILE.to_string(),
            ];
            names.sort();
            names
        } else {
            self.mcp.whitelist_for(server_name)
        }
    }

    fn name(&self) -> &str {
        "metis-builtin-policy"
    }
}

pub fn stop_reason_label(reason: &StopReason) -> &'static str {
    match reason {
        StopReason::Stop => "stop",
        StopReason::Length => "length",
        StopReason::ToolUse => "tool_use",
        StopReason::Error => "error",
        StopReason::Aborted => "aborted",
        StopReason::Refusal => "refusal",
        _ => "unknown",
    }
}

/// Validate `value` against a small JSON-schema subset (enough for MCP tool
/// input schemas used in Phase 1B): `type`, `required`, `properties`,
/// `additionalProperties`, `enum`, `items`, `minItems`/`maxItems`,
/// `minLength`/`maxLength`, `minimum`/`maximum`.
///
/// Error messages only name fields and expected types — they never echo the
/// raw argument value.
pub fn validate_schema(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    if schema == &Value::Bool(true) {
        return Ok(());
    }
    if schema == &Value::Bool(false) {
        return Err(format!("{path}: no value is allowed here"));
    }
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };

    if let Some(type_spec) = schema_obj.get("type") {
        let matches = match type_spec {
            Value::String(t) => json_type_matches(value, t),
            Value::Array(types) => types
                .iter()
                .filter_map(Value::as_str)
                .any(|t| json_type_matches(value, t)),
            _ => true,
        };
        if !matches {
            let expected = match type_spec {
                Value::String(t) => t.clone(),
                Value::Array(types) => types
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("|"),
                _ => "valid".to_string(),
            };
            return Err(format!(
                "{path}: expected type {expected}, got {}",
                json_type_name(value)
            ));
        }
    }

    if let Some(enum_values) = schema_obj.get("enum").and_then(Value::as_array)
        && !enum_values.iter().any(|v| v == value)
    {
        return Err(format!(
            "{path}: value is not one of the allowed enum values"
        ));
    }

    if let Some(obj) = value.as_object() {
        if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(key) {
                    return Err(format!("{path}.{key}: missing required field"));
                }
            }
        }
        let properties = schema_obj.get("properties").and_then(Value::as_object);
        let additional = schema_obj.get("additionalProperties");
        for (key, child) in obj {
            match properties.and_then(|props| props.get(key)) {
                Some(child_schema) => {
                    validate_schema(child_schema, child, &format!("{path}.{key}"))?;
                }
                None => {
                    if additional == Some(&Value::Bool(false)) {
                        return Err(format!("{path}.{key}: unknown field"));
                    }
                }
            }
        }
    }

    if let Some(items) = value.as_array() {
        if let Some(min_items) = schema_obj.get("minItems").and_then(Value::as_u64)
            && (items.len() as u64) < min_items
        {
            return Err(format!("{path}: expected at least {min_items} items"));
        }
        if let Some(max_items) = schema_obj.get("maxItems").and_then(Value::as_u64)
            && (items.len() as u64) > max_items
        {
            return Err(format!("{path}: expected at most {max_items} items"));
        }
        if let Some(item_schema) = schema_obj.get("items") {
            for (index, item) in items.iter().enumerate() {
                validate_schema(item_schema, item, &format!("{path}[{index}]"))?;
            }
        }
    }

    if let Some(text) = value.as_str() {
        let len = text.chars().count() as u64;
        if let Some(min_len) = schema_obj.get("minLength").and_then(Value::as_u64)
            && len < min_len
        {
            return Err(format!(
                "{path}: string is shorter than {min_len} characters"
            ));
        }
        if let Some(max_len) = schema_obj.get("maxLength").and_then(Value::as_u64)
            && len > max_len
        {
            return Err(format!(
                "{path}: string is longer than {max_len} characters"
            ));
        }
    }

    if let Some(number) = value.as_f64() {
        if let Some(min) = schema_obj.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            return Err(format!("{path}: number is below minimum {min}"));
        }
        if let Some(max) = schema_obj.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            return Err(format!("{path}: number is above maximum {max}"));
        }
    }

    Ok(())
}

fn json_type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn invocation(server: &str, tool: &str, stop: StopReason, args: Value) -> ToolInvocation {
        ToolInvocation {
            server_name: server.to_string(),
            tool_name: tool.to_string(),
            stop_reason: stop,
            parsed_args: args,
            target_scope: TargetScope::ExternalRead,
        }
    }

    #[test]
    fn default_policy_allows_only_magpie_search_tools() {
        let policy = ReadOnlyToolPolicy::default();
        assert!(policy.is_allowed_for_model("magpie", "web_search"));
        assert!(policy.is_allowed_for_model("magpie", "web_fetch"));
        assert!(!policy.is_allowed_for_model("magpie", "bash"));
        assert!(!policy.is_allowed_for_model("other", "web_search"));
        assert_eq!(
            policy.whitelist_for("magpie"),
            vec!["web_fetch".to_string(), "web_search".to_string()]
        );
        assert!(policy.whitelist_for("other").is_empty());
    }

    #[test]
    fn builtin_shell_names_are_hard_denied_even_if_added() {
        let policy = ReadOnlyToolPolicy::empty().with_tool("local", "bash");
        assert!(!policy.is_allowed_for_model("local", "bash"));
        let decision = policy.decide(&invocation("local", "bash", StopReason::ToolUse, json!({})));
        assert!(matches!(decision, ToolPolicyDecision::Deny { .. }));
    }

    #[test]
    fn stop_reason_must_be_tool_use() {
        let policy = ReadOnlyToolPolicy::default();
        let decision = policy.decide(&invocation(
            "magpie",
            "web_search",
            StopReason::Length,
            json!({"query": "rust"}),
        ));
        match decision {
            ToolPolicyDecision::Deny { reason } => assert!(reason.contains("length")),
            other => panic!("expected deny, got {other:?}"),
        }
        let decision = policy.decide(&invocation(
            "magpie",
            "web_search",
            StopReason::Stop,
            json!({"query": "rust"}),
        ));
        assert!(matches!(decision, ToolPolicyDecision::Deny { .. }));
        assert_eq!(
            policy.decide(&invocation(
                "magpie",
                "web_search",
                StopReason::ToolUse,
                json!({"query": "rust"})
            )),
            ToolPolicyDecision::Allow
        );
    }

    #[test]
    fn schema_validation_rejects_missing_or_wrong_types_without_echoing_args() {
        let policy = ReadOnlyToolPolicy::default();
        for (args, needle) in [
            (json!({}), "missing required field"),
            (json!({"query": 42}), "expected type string"),
            (json!({"query": ""}), "shorter than"),
            (json!({"query": "ok", "max_results": 999}), "above maximum"),
        ] {
            let decision = policy.decide(&invocation(
                "magpie",
                "web_search",
                StopReason::ToolUse,
                args,
            ));
            match decision {
                ToolPolicyDecision::Deny { reason } => {
                    assert!(reason.contains(needle), "reason was: {reason}");
                    assert!(!reason.contains("42"));
                    assert!(!reason.contains("999"));
                }
                other => panic!("expected deny, got {other:?}"),
            }
        }
    }

    #[test]
    fn mutation_and_outside_workspace_scopes_are_denied() {
        let policy = ReadOnlyToolPolicy::empty().with_tool("fs", "read");
        for scope in [
            TargetScope::Mutation {
                description: "delete file".into(),
            },
            TargetScope::LocalWorkspace {
                path: "C:/Windows/System32".into(),
                within_workspace: false,
            },
            TargetScope::Unknown("no idea".into()),
        ] {
            let inv = ToolInvocation {
                server_name: "fs".into(),
                tool_name: "read".into(),
                stop_reason: StopReason::ToolUse,
                parsed_args: json!({}),
                target_scope: scope,
            };
            assert!(matches!(
                policy.decide(&inv),
                ToolPolicyDecision::Deny { .. }
            ));
        }
        let inv = ToolInvocation {
            server_name: "fs".into(),
            tool_name: "read".into(),
            stop_reason: StopReason::ToolUse,
            parsed_args: json!({}),
            target_scope: TargetScope::LocalWorkspace {
                path: "~/.metis/workspace/a.txt".into(),
                within_workspace: true,
            },
        };
        assert_eq!(policy.decide(&inv), ToolPolicyDecision::Allow);
    }
}

#[cfg(test)]
mod metis_tool_policy_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn test_paths() -> (tempfile::TempDir, AppPaths) {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = AppPaths::from_home(dir.path());
        paths.ensure_directories().expect("dirs");
        (dir, paths)
    }

    fn invocation(
        server: &str,
        tool: &str,
        args: Value,
        stop_reason: StopReason,
    ) -> ToolInvocation {
        ToolInvocation {
            server_name: server.to_string(),
            tool_name: tool.to_string(),
            stop_reason,
            parsed_args: args,
            target_scope: TargetScope::Unknown("test".into()),
        }
    }

    fn builtin(tool: &str, args: Value) -> ToolInvocation {
        invocation(
            "builtin",
            &format!("builtin__{tool}"),
            args,
            StopReason::ToolUse,
        )
    }

    #[test]
    fn readonly_classifier_allows_safe_probes_and_filters() {
        for command in [
            "Get-CimInstance Win32_OperatingSystem",
            "Get-Date",
            "Get-ChildItem -Force",
            "Get-Content notes.txt",
            "Get-Process | Select-Object Name, Id | Format-Table",
            "Get-ChildItem | Select-Object Name, Length | Format-Table",
            "systeminfo",
            "hostname",
            "whoami",
            "ipconfig",
            "git status",
            "git log --oneline -5",
            "git branch --show-current",
            "git diff --stat",
            "rustc --version",
            "cargo --version",
            "node --version",
            "python --version",
            "uname -a",
            "sw_vers",
            "lscpu",
            "lsblk",
            "df -h",
            "free -h",
            "uptime",
            "date",
            "pwd",
            "ls -la",
            "Get-Disk | ConvertTo-Json",
        ] {
            assert!(
                is_safe_readonly_shell_command(command),
                "expected safe readonly: {command}"
            );
        }
    }

    #[test]
    fn readonly_classifier_rejects_metacharacters_mutations_and_protected_paths() {
        for command in [
            "Get-Date; Remove-Item notes.txt",
            "Get-Date && whoami",
            "Get-Date || whoami",
            "Get-Date > out.txt",
            "Get-Content notes.txt 2> err.txt",
            "Get-Date | Out-File out.txt",
            "Get-Date\nwhoami",
            "Get-Date\r\nwhoami",
            "Remove-Item notes.txt",
            "Set-Content notes.txt hi",
            "Invoke-WebRequest https://example.com",
            "iex (Get-Content script.txt)",
            "Get-Content config.toml",
            "Get-Content ~/.metis/metis.db",
            "Get-Content $env:LOCALAPPDATA/metis/metis.db",
            "Get-CimInstance Win32_OperatingSystem | ForEach-Object { $_ }",
            "echo hello",
            "Get-Date `whoami`",
            "Get-Date $(whoami)",
            "git push",
            "git log --output=leak.txt",
            "hostname new-name",
            "date -s 2020-01-01",
            "dxdiag /t out.txt",
            "Format-Volume -DriveLetter C",
            "Clear-Disk -Number 0",
            "bcdedit /set",
            "reg delete HKLM\\Software\\Test",
            "rm -rf /",
            "unexpected command",
            "",
            "   ",
            "Get-Date |",
            "| Get-Date",
        ] {
            assert!(
                !is_safe_readonly_shell_command(command),
                "expected NOT safe readonly: {command:?}"
            );
        }
    }

    #[test]
    fn builtin_read_policy_allows_non_protected_and_denies_protected() {
        let (_dir, paths) = test_paths();
        let policy = MetisToolPolicy::new(paths.clone());

        let allow = policy.decide(&builtin(
            "read_file",
            json!({"path": paths.workspace_dir.join("notes.txt").to_string_lossy()}),
        ));
        assert_eq!(allow, ToolPolicyDecision::Allow);

        let outside = policy.decide(&builtin(
            "read_file",
            json!({"path": "/tmp/some-other-file.txt"}),
        ));
        assert_eq!(outside, ToolPolicyDecision::Allow);

        for protected in [
            paths.config_path(),
            paths.database_path(),
            paths.data_dir.join("credentials.json"),
            paths.home_dir.join("config.toml"),
        ] {
            let decision = policy.decide(&builtin(
                "read_file",
                json!({"path": protected.to_string_lossy()}),
            ));
            assert!(
                matches!(decision, ToolPolicyDecision::Deny { .. }),
                "expected protected deny for {}",
                protected.display()
            );
        }
    }

    #[test]
    fn builtin_write_edit_policy_allows_workspace_and_requires_approval_outside() {
        let (_dir, paths) = test_paths();
        let policy = MetisToolPolicy::new(paths.clone());

        for tool in ["write_file", "edit_file"] {
            let mut args = json!({"path": "notes/inside.txt"});
            if tool == "write_file" {
                args["content"] = json!("hello");
            } else {
                args["old_text"] = json!("a");
                args["new_text"] = json!("b");
            }
            assert_eq!(
                policy.decide(&builtin(tool, args)),
                ToolPolicyDecision::Allow
            );

            let outside_dir = tempfile::tempdir().expect("outside tempdir");
            let outside_path = outside_dir.path().join("outside.txt");
            let mut args = json!({"path": outside_path.to_string_lossy()});
            if tool == "write_file" {
                args["content"] = json!("hello");
            } else {
                args["old_text"] = json!("a");
                args["new_text"] = json!("b");
            }
            match policy.decide(&builtin(tool, args)) {
                ToolPolicyDecision::RequireApproval { summary } => {
                    assert!(summary.contains(&format!("builtin__{tool}")));
                    assert!(summary.contains("outside.txt"));
                    assert!(
                        summary.contains(
                            &metis_core::normalize_path(&paths.workspace_dir)
                                .display()
                                .to_string()
                        )
                    );
                }
                other => panic!("expected RequireApproval for {tool}, got {other:?}"),
            }

            let protected = paths.config_path();
            let mut args = json!({"path": protected.to_string_lossy()});
            if tool == "write_file" {
                args["content"] = json!("hello");
            } else {
                args["old_text"] = json!("a");
                args["new_text"] = json!("b");
            }
            assert!(matches!(
                policy.decide(&builtin(tool, args)),
                ToolPolicyDecision::Deny { .. }
            ));
        }
    }

    #[test]
    fn builtin_shell_policy_classifies_allow_approval_and_deny() {
        let (_dir, paths) = test_paths();
        let policy = MetisToolPolicy::new(paths.clone());

        assert_eq!(
            policy.decide(&builtin("shell", json!({"command": "Get-Date"}))),
            ToolPolicyDecision::Allow
        );
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "Get-CimInstance Win32_OperatingSystem | Select-Object Caption"})
            )),
            ToolPolicyDecision::Allow
        );

        let command = "Set-Content -Path notes.txt -Value 'hello'";
        match policy.decide(&builtin(
            "shell",
            json!({"command": command, "cwd": "subdir"}),
        )) {
            ToolPolicyDecision::RequireApproval { summary } => {
                assert!(summary.contains("builtin__shell"));
                assert!(summary.contains(command));
                assert!(
                    summary.contains(
                        &metis_core::normalize_path(&paths.workspace_dir.join("subdir"))
                            .display()
                            .to_string()
                    )
                );
            }
            other => panic!("expected RequireApproval, got {other:?}"),
        }

        for command in [
            "Remove-Item notes.txt",
            "Get-Date; Remove-Item notes.txt",
            "Invoke-WebRequest https://example.com",
        ] {
            match policy.decide(&builtin("shell", json!({"command": command}))) {
                ToolPolicyDecision::RequireApproval { summary } => {
                    assert!(
                        summary.contains(command),
                        "summary must include full command: {summary}"
                    );
                }
                other => panic!("expected RequireApproval for {command}, got {other:?}"),
            }
        }

        for command in [
            "Get-Content config.toml",
            "Get-Content metis.db",
            "Format-Volume -DriveLetter C",
            "reg delete HKLM\\Software\\Metis",
            "rm -rf /",
        ] {
            assert!(
                matches!(
                    policy.decide(&builtin("shell", json!({"command": command}))),
                    ToolPolicyDecision::Deny { .. }
                ),
                "expected Deny for {command}"
            );
        }

        assert!(matches!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "Get-Date", "cwd": paths.config_path().parent().unwrap().to_string_lossy()})
            )),
            ToolPolicyDecision::Deny { .. }
        ));

        for bad in [
            json!({}),
            json!({"command": ""}),
            json!({"command": "Get-Date", "timeout_secs": 0}),
            json!({"command": "Get-Date", "timeout_secs": 301}),
            json!({"command": "Get-Date", "unknown": true}),
        ] {
            assert!(matches!(
                policy.decide(&builtin("shell", bad)),
                ToolPolicyDecision::Deny { .. }
            ));
        }
    }

    #[test]
    fn builtin_policy_rejects_length_stop_reason_and_unknown_tools() {
        let (_dir, paths) = test_paths();
        let policy = MetisToolPolicy::new(paths);
        let decision = policy.decide(&invocation(
            "builtin",
            "builtin__shell",
            json!({"command": "Get-Date"}),
            StopReason::Length,
        ));
        assert!(matches!(decision, ToolPolicyDecision::Deny { .. }));

        let unknown = policy.decide(&builtin("delete_everything", json!({"path": "x"})));
        assert!(matches!(unknown, ToolPolicyDecision::Deny { .. }));

        let legacy_name = policy.decide(&invocation(
            "builtin",
            "read_file",
            json!({"path": "notes.txt"}),
            StopReason::ToolUse,
        ));
        assert_eq!(legacy_name, ToolPolicyDecision::Allow);
    }

    #[test]
    fn builtin_policy_exposes_whitelist_and_delegates_mcp() {
        let (_dir, paths) = test_paths();
        let mcp = Arc::new(ReadOnlyToolPolicy::empty().with_tool("magpie", "web_search"));
        let policy = MetisToolPolicy::new(paths).with_mcp_policy(mcp);

        assert_eq!(
            policy.whitelist_for("builtin"),
            vec!["edit_file", "read_file", "shell", "write_file"]
        );
        for tool in ["edit_file", "read_file", "shell", "write_file"] {
            assert!(policy.is_allowed_for_model("builtin", tool));
            assert!(policy.is_allowed_for_model("builtin", &format!("builtin__{tool}")));
        }
        assert!(!policy.is_allowed_for_model("builtin", "delete_file"));
        assert!(policy.is_allowed_for_model("magpie", "web_search"));
        assert!(!policy.is_allowed_for_model("magpie", "write_file"));

        let mcp_invocation = |tool: &str, args: Value| ToolInvocation {
            server_name: "magpie".into(),
            tool_name: tool.into(),
            stop_reason: StopReason::ToolUse,
            parsed_args: args,
            target_scope: TargetScope::ExternalRead,
        };
        let allowed_mcp = policy.decide(&mcp_invocation("web_search", json!({"query": "rust"})));
        assert_eq!(allowed_mcp, ToolPolicyDecision::Allow);
        let denied_mcp = policy.decide(&mcp_invocation("shell", json!({"command": "Get-Date"})));
        assert!(matches!(denied_mcp, ToolPolicyDecision::Deny { .. }));
        assert_eq!(policy.name(), "metis-builtin-policy");
    }
}
