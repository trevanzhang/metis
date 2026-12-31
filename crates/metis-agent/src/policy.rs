//! Tool authorization policy.
//!
//! `ToolPolicy` is the execution-time gate for every tool call. The default
//! implementation is a read-only allowlist: only explicitly listed
//! `(server, tool)` pairs may be advertised to the model or dispatched, the
//! assistant's stop reason must be `ToolUse`, arguments are validated against
//! a JSON-schema subset and dangerous built-in tool names (shell/file listing
//! helpers) are hard-denied.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use metis_core::contracts::{AccessMode, AppPaths, ToolPolicyDecision};
use serde_json::Value;
use yoagent::StopReason;

use crate::builtin_tools::{
    BUILTIN_EDIT_FILE, BUILTIN_READ_FILE, BUILTIN_SERVER_NAME, BUILTIN_SHELL, BUILTIN_WRITE_FILE,
    builtin_tool_schema, is_memory_path_real, is_protected_data_path, is_protected_path,
    is_skill_path_real, is_soul_path_real, is_within_workspace_real, normalize_builtin_tool_name,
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
// Metis built-in policy + Restricted/FullAccess shell classifier
// ---------------------------------------------------------------------------

const SAFE_PIPE_CMDLETS: &[&str] = &[
    "select-object",
    "foreach-object",
    "where-object",
    "format-table",
    "format-list",
    "format-wide",
    "format-custom",
    "format-hex",
    "measure-object",
    "sort-object",
    "group-object",
    "convertto-json",
    "convertfrom-json",
    "convertto-csv",
    "convertto-xml",
    "out-string",
    "select-string",
    "write-output",
    "echo",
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
    "nvidia-smi",
    "dxdiag",
    "where.exe",
    "dir",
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
    "cat",
    "type",
    "findstr",
    "rg",
    // Version / VCS probes (validated further below)
    "git",
    "rustc",
    "cargo",
    "node",
    "python",
    "python3",
];

const FORBIDDEN_READONLY_COMMANDS: &[&str] = &[
    "remove-item",
    "set-content",
    "add-content",
    "clear-content",
    "set-item",
    "set-itemproperty",
    "new-itemproperty",
    "remove-itemproperty",
    "move-item",
    "copy-item",
    "rename-item",
    "new-item",
    "clear-item",
    "out-file",
    "export-csv",
    "export-clixml",
    "tee-object",
    "set-acl",
    "takeown",
    "icacls",
    "attrib",
    "del",
    "erase",
    "rmdir",
    "rd",
    "rm",
    "mv",
    "cp",
    "move",
    "copy",
    "mkdir",
    "md",
    "touch",
    "chmod",
    "chown",
    "ln",
    "dd",
    "mkfs",
    "fdisk",
    "diskpart",
    "bcdedit",
    "bootrec",
    "format-volume",
    "clear-disk",
    "remove-partition",
    "initialize-disk",
    "stop-process",
    "start-process",
    "kill",
    "taskkill",
    "taskkill.exe",
    "restart-computer",
    "stop-computer",
    "shutdown",
    "set-service",
    "start-service",
    "stop-service",
    "restart-service",
    "new-service",
    "remove-service",
    "suspend-service",
    "resume-service",
    "reg",
    "reg.exe",
    "setx",
    "schtasks",
    "winget",
    "choco",
    "choco.exe",
    "scoop",
    "pip",
    "pip3",
    "npm",
    "install",
    "invoke-webrequest",
    "invoke-restmethod",
    "iwr",
    "irm",
    "curl",
    "curl.exe",
    "wget",
    "wget.exe",
    "iex",
    "invoke-expression",
    "invoke-command",
    "start-bitstransfer",
    "ssh",
    "scp",
    "ftp",
    "telnet",
    "nc",
    "ncat",
    "runas",
    "sudo",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
    "cmd",
    "cmd.exe",
    "bash",
    "bash.exe",
    "sh",
    "cscript",
    "cscript.exe",
    "wscript",
    "wscript.exe",
    "mshta",
    "mshta.exe",
    "msiexec",
    "msiexec.exe",
    "dism",
    "dism.exe",
    "sfc",
    "sfc.exe",
    "chkdsk",
    "chkdsk.exe",
    "set-executionpolicy",
    "enable-psremoting",
    "add-type",
    "new-object",
    "mount",
    "dismount",
    "subst",
    "net",
    "net.exe",
    "netsh",
    "netsh.exe",
    "sc",
    "sc.exe",
];

const FORBIDDEN_METHOD_PATTERNS: &[&str] = &[
    ".delete(",
    ".deleteall",
    ".remove(",
    ".move(",
    ".moveto(",
    ".copy(",
    ".write",
    ".create(",
    ".createall",
    ".kill(",
    ".start(",
    ".stop(",
    ".invoke(",
    ".download",
    ".upload",
    ".set_",
    ".rename(",
];

/// Commands that mutate system state, persistent settings, or reach out to the
/// network. In `Restricted` mode these require explicit approval.
const SYSTEM_MUTATION_COMMANDS: &[&str] = &[
    "stop-process",
    "start-process",
    "restart-computer",
    "stop-computer",
    "set-service",
    "start-service",
    "stop-service",
    "restart-service",
    "new-service",
    "remove-service",
    "suspend-service",
    "resume-service",
    "set-executionpolicy",
    "enable-psremoting",
    "setx",
    "schtasks",
    "winget",
    "choco",
    "choco.exe",
    "scoop",
    "curl",
    "curl.exe",
    "wget",
    "wget.exe",
    "iwr",
    "irm",
    "invoke-webrequest",
    "invoke-restmethod",
    "iex",
    "invoke-expression",
    "invoke-command",
    "start-bitstransfer",
    "install-module",
    "install-script",
    "install-packageprovider",
    "ssh",
    "scp",
    "ftp",
    "telnet",
    "nc",
    "ncat",
    "runas",
    "sudo",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
    "cmd",
    "cmd.exe",
    "bash",
    "bash.exe",
    "sh",
    "wsl",
    "wsl.exe",
    "cscript",
    "cscript.exe",
    "wscript",
    "wscript.exe",
    "mshta",
    "mshta.exe",
    "msiexec",
    "msiexec.exe",
    "dism",
    "dism.exe",
    "sfc",
    "sfc.exe",
    "chkdsk",
    "chkdsk.exe",
    "reg",
    "reg.exe",
    "netsh",
    "netsh.exe",
    "net",
    "net.exe",
    "sc",
    "sc.exe",
    "taskkill",
    "taskkill.exe",
    "kill",
    "reboot",
    "poweroff",
    "mount",
    "dismount",
    "subst",
    "add-mp-preference",
    "disable-netadapter",
    "enable-netadapter",
    "new-netfirewallrule",
    "set-netfirewallprofile",
    "set-netipinterface",
    "disable-windowsoptionalfeature",
    "enable-windowsoptionalfeature",
    "reset-computer",
    "add-localgroupmember",
    "remove-localgroupmember",
    "new-localuser",
    "set-localuser",
    "rename-localuser",
    "remove-localuser",
    "clear-eventlog",
    "new-eventlog",
    "remove-eventlog",
    "set-winsystemlocale",
    "set-timezone",
    "set-date",
];

const SYSTEM_MUTATION_PHRASES: &[&str] = &[
    "pip install",
    "pip3 install",
    "pip uninstall",
    "python -m pip",
    "py -m pip",
    "npm install",
    "npm i ",
    "npm add",
    "npm uninstall",
    "yarn add",
    "yarn install",
    "pnpm add",
    "pnpm install",
    "cargo install",
    "cargo uninstall",
    "conda install",
    "-verb runas",
];

const DESTRUCTIVE_SHELL_PATTERNS: &[&str] = &[
    "format-volume",
    "clear-disk",
    "remove-partition",
    "initialize-disk",
    "diskpart",
    "bcdedit",
    "bootrec",
    "vssadmin delete",
    "wbadmin delete",
    "cipher /w",
    "shutdown",
    "reboot",
    "poweroff",
    "halt",
    "remove-item -recurse -force c:/",
    "remove-item -recurse -force /",
    "remove-item -recurse -force ~",
    "rm -rf /",
    "rm -fr /",
    "rm -rf ~",
    "rm -rf $home",
    "rm -rf .",
    "rm -rf /*",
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
    "del /f /s /q c:/",
    "rd /s /q c:/",
    "rd /s /q d:/",
    "del /s /q c:/",
    "rmdir /s /q c:/",
    "format c:",
    "format d:",
    "format e:",
];

fn normalize_command_text(command: &str) -> String {
    command.to_ascii_lowercase().replace('\\', "/")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn protected_data_literal_mentioned(normalized: &str) -> bool {
    normalized.contains("metis.db")
        || normalized.contains("memory-history.json")
        || normalized.contains("localappdata%/metis")
        || normalized.contains("localappdata/metis")
        || normalized.contains("appdata/local/metis")
}

fn readonly_config_literal_mentioned(normalized: &str) -> bool {
    if normalized.contains("../config.toml") {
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
                if !metis_subpath_allowed(rest) {
                    return true;
                }
            }
            search_from = idx + token.len();
        }
    }
    false
}

fn metis_subpath_allowed(rest: &str) -> bool {
    const ALLOWED_SUBPATHS: &[&str] = &["workspace", "skills", "memory", "memory.md", "soul.md"];
    for segment in ALLOWED_SUBPATHS {
        let prefix = format!("/{segment}");
        if let Some(after) = rest.strip_prefix(&prefix)
            && (after.is_empty()
                || after.starts_with('/')
                || after.starts_with(['"', '\'', ' ', '\t', ';', '|', ')', '}', ']', ',']))
        {
            return true;
        }
    }
    false
}

fn strip_path_occurrences(input: &str, needle: &str) -> String {
    if needle.is_empty() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find(needle) {
        out.push_str(&rest[..index]);
        let after = &rest[index + needle.len()..];
        let boundary = after.is_empty()
            || after.starts_with(['/', '"', '\'', ' ', '\t', ';', '|', ')', '}', ']', ',']);
        if boundary {
            rest = after;
        } else {
            out.push_str(needle);
            rest = after;
        }
    }
    out.push_str(rest);
    out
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

/// Whether a shell command string references hard-protected runtime data
/// (`metis.db`, `memory-history.json`, `%LOCALAPPDATA%\metis\`, or `data_dir`).
/// These paths are always hard-denied for both reads and writes.
pub fn command_touches_protected_data_path(paths: &AppPaths, command: &str) -> bool {
    let normalized = normalize_command_text(command);
    if protected_data_literal_mentioned(&normalized) {
        return true;
    }
    for protected in [
        path_key(&paths.database_path()),
        path_key(&paths.memory_history_path()),
        path_key(&paths.data_dir),
    ] {
        if !protected.is_empty() && normalized.contains(&protected) {
            return true;
        }
    }
    false
}

/// Whether a shell command string references read-only protected Metis
/// configuration paths (`~/.metis/config.toml` or `~/.metis/` outside
/// `workspace`, `skills`, `memory`, `MEMORY.md`, and `SOUL.md`).
/// Safe read-only commands are allowed to inspect these paths; any mutating or
/// non-readonly shell command referencing them is hard-denied.
pub fn command_touches_readonly_config_path(paths: &AppPaths, command: &str) -> bool {
    let normalized = normalize_command_text(command);
    if readonly_config_literal_mentioned(&normalized) {
        return true;
    }
    let config_key = path_key(&paths.config_path());
    if !config_key.is_empty() && normalized.contains(&config_key) {
        return true;
    }
    let workspace = path_key(&paths.workspace_dir);
    let home = path_key(&paths.home_dir);
    let mut stripped = normalized;
    if !workspace.is_empty() {
        stripped = stripped.replace(&workspace, "");
    }
    if !home.is_empty() {
        for suffix in ["workspace", "skills", "memory.md", "memory", "soul.md"] {
            stripped = strip_path_occurrences(&stripped, &format!("{home}/{suffix}"));
        }
    }
    !home.is_empty() && stripped.contains(&home)
}

/// Whether a shell command string references any protected Metis config or
/// runtime data path.
pub fn command_touches_protected_path(paths: &AppPaths, command: &str) -> bool {
    command_touches_protected_data_path(paths, command)
        || command_touches_readonly_config_path(paths, command)
}

/// Commands that are destructive to the host disk/boot state and are always
/// hard-denied, even in `FullAccess` mode.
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

fn is_allowed_readonly_command(command: &str, words: &[String]) -> bool {
    let base = if command == "where.exe" {
        "where.exe"
    } else {
        command.strip_suffix(".exe").unwrap_or(command)
    };
    if base.starts_with("get-") || base.starts_with("format-") {
        return true;
    }
    if SAFE_PIPE_CMDLETS.contains(&base) {
        return true;
    }
    if READONLY_FIRST_COMMANDS.contains(&base) {
        return is_allowed_first_command(command, words);
    }
    false
}

fn strip_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
                out.push(' ');
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    out.push(' ');
                } else {
                    out.push(ch);
                }
            }
        }
    }
    out
}

fn lowercase_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    for ch in text.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':' | '$' | '@') {
            token.push(ch);
        } else if !token.is_empty() {
            tokens.push(std::mem::take(&mut token));
        }
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    tokens
}

fn has_forbidden_readonly_operators(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '>' | '<' | '&' => return true,
            '|' if index + 1 < chars.len() && chars[index + 1] == '|' => return true,
            _ => {}
        }
        index += 1;
    }
    false
}

fn forbidden_readonly_token_scan(stripped: &str) -> bool {
    let lower = stripped.to_ascii_lowercase();
    if FORBIDDEN_METHOD_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return true;
    }
    if lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("ftp://")
        || lower.contains("ws://")
        || lower.contains("wss://")
    {
        return true;
    }
    lowercase_tokens(stripped)
        .iter()
        .any(|token| FORBIDDEN_READONLY_COMMANDS.contains(&token.as_str()))
}

fn split_top_level(input: &str, separators: &[char]) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut depth: i32 = 0;
    for ch in input.chars() {
        if let Some(q) = quote {
            current.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '(' | '{' | '[' => {
                depth += 1;
                current.push(ch);
            }
            ')' | '}' | ']' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
                current.push(ch);
            }
            _ if depth == 0 && separators.contains(&ch) => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if quote.is_some() || depth != 0 {
        return None;
    }
    parts.push(current);
    Some(parts)
}

fn balanced_group(text: &str, start_byte: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let open = *bytes.get(start_byte)?;
    let close = match open {
        b'(' => b')',
        b'{' => b'}',
        b'[' => b']',
        _ => return None,
    };
    let mut stack = vec![close];
    let mut quote: Option<u8> = None;
    let mut index = start_byte + 1;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
            index += 1;
            continue;
        }
        match byte {
            b'(' => stack.push(b')'),
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b')' | b'}' | b']' => {
                if stack.pop() != Some(byte) {
                    return None;
                }
                if stack.is_empty() {
                    return Some((start_byte + 1, index));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn assignment_rhs(stage: &str) -> Option<&str> {
    if !stage.starts_with('$') {
        return None;
    }
    let mut end = 1;
    for (offset, ch) in stage[1..].char_indices() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '.') {
            end = 1 + offset + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 1 {
        return None;
    }
    let rest = stage[end..].trim_start();
    let rest = rest.strip_prefix('=')?;
    if rest.starts_with('=') || rest.starts_with('~') {
        return None;
    }
    Some(rest.trim_start())
}

fn validate_hash_literal(inner: &str) -> bool {
    let mut index = 0;
    let bytes = inner.as_bytes();
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                index += 1;
            }
            b'{' | b'(' => {
                let Some((inner_start, inner_end)) = balanced_group(inner, index) else {
                    return false;
                };
                if !validate_readonly_script(&inner[inner_start..inner_end]) {
                    return false;
                }
                index = inner_end + 1;
            }
            b'[' => {
                let Some((_, inner_end)) = balanced_group(inner, index) else {
                    return false;
                };
                index = inner_end + 1;
            }
            _ => index += 1,
        }
    }
    quote.is_none()
}

fn validate_readonly_args(args: &str) -> bool {
    let mut index = 0;
    let bytes = args.as_bytes();
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(q) = quote {
            if byte == q {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                index += 1;
            }
            b'@' if bytes.get(index + 1) == Some(&b'{') => {
                let Some((inner_start, inner_end)) = balanced_group(args, index + 1) else {
                    return false;
                };
                if !validate_hash_literal(&args[inner_start..inner_end]) {
                    return false;
                }
                index = inner_end + 1;
            }
            b'@' if bytes.get(index + 1) == Some(&b'(') => {
                let Some((inner_start, inner_end)) = balanced_group(args, index + 1) else {
                    return false;
                };
                if !validate_readonly_script(&args[inner_start..inner_end]) {
                    return false;
                }
                index = inner_end + 1;
            }
            b'$' if bytes.get(index + 1) == Some(&b'(') => {
                let Some((inner_start, inner_end)) = balanced_group(args, index + 1) else {
                    return false;
                };
                if !validate_readonly_script(&args[inner_start..inner_end]) {
                    return false;
                }
                index = inner_end + 1;
            }
            b'(' | b'{' => {
                let Some((inner_start, inner_end)) = balanced_group(args, index) else {
                    return false;
                };
                if !validate_readonly_script(&args[inner_start..inner_end]) {
                    return false;
                }
                index = inner_end + 1;
            }
            b'[' => {
                let Some((_, inner_end)) = balanced_group(args, index) else {
                    return false;
                };
                index = inner_end + 1;
            }
            _ => index += 1,
        }
    }
    quote.is_none()
}

fn first_command_word(stage: &str) -> Option<(String, &str)> {
    let trimmed = stage.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = 0;
    for (index, ch) in trimmed.char_indices() {
        if ch.is_whitespace() || matches!(ch, '{' | '}' | '(' | ')' | '|' | ';' | ',') {
            break;
        }
        end = index + ch.len_utf8();
    }
    if end == 0 {
        return None;
    }
    Some((trimmed[..end].to_string(), &trimmed[end..]))
}

fn validate_readonly_command_stage(stage: &str) -> bool {
    let Some((word, args)) = first_command_word(stage) else {
        return false;
    };
    if word.contains('&')
        || word.starts_with('.')
        || word.contains('"')
        || word.contains('\'')
        || word.contains('=')
    {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    let words = split_shell_words(stage);
    if words.is_empty() || !is_allowed_readonly_command(&lower, &words) {
        return false;
    }
    validate_readonly_args(args)
}

fn validate_readonly_stage(stage: &str) -> bool {
    let trimmed = stage.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(rhs) = assignment_rhs(trimmed) {
        if rhs.is_empty() {
            return false;
        }
        return validate_readonly_pipeline(rhs);
    }
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    match first {
        '$' => validate_readonly_args(trimmed),
        '(' | '@' => {
            let bytes = trimmed.as_bytes();
            let group_start = if first == '@' {
                if matches!(bytes.get(1), Some(b'(' | b'{')) {
                    1
                } else {
                    return false;
                }
            } else {
                0
            };
            let Some((inner_start, inner_end)) = balanced_group(trimmed, group_start) else {
                return false;
            };
            let inner = &trimmed[inner_start..inner_end];
            let valid = if bytes[group_start] == b'{' {
                validate_hash_literal(inner)
            } else {
                validate_readonly_script(inner)
            };
            if !valid {
                return false;
            }
            let trailing = trimmed[inner_end + 1..].trim();
            trailing.is_empty() || trailing.starts_with('.') || trailing.starts_with('[')
        }
        '\'' | '"' => true,
        c if c.is_ascii_digit() => validate_readonly_args(trimmed),
        '[' => validate_readonly_args(trimmed),
        _ => validate_readonly_command_stage(trimmed),
    }
}

fn validate_readonly_pipeline(statement: &str) -> bool {
    let Some(stages) = split_top_level(statement, &['|']) else {
        return false;
    };
    for stage in stages {
        let trimmed = stage.trim();
        if trimmed.is_empty() || !validate_readonly_stage(trimmed) {
            return false;
        }
    }
    true
}

fn validate_readonly_script(script: &str) -> bool {
    let Some(statements) = split_top_level(script, &[';', '\n', '\r']) else {
        return false;
    };
    for statement in statements {
        let trimmed = statement.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !validate_readonly_pipeline(trimmed) {
            return false;
        }
    }
    true
}

/// Conservative classifier for pure read-only probe / query commands that may
/// run without user approval in `Restricted` mode.
///
/// Composite command lines are supported as long as every statement and pipe
/// stage only uses read-only probes or in-memory filter/format cmdlets:
/// `;`, newlines, top-level pipes, `$()` / `(...)` / `@(...)` expressions,
/// `@{n=...;e=...}` property hashes, `ForEach-Object` / `Where-Object` script
/// blocks, and local variable assignments (`$x = ...`). Redirection,
/// `&&`/`||`/`&`, backticks, URL literals, protected Metis paths, destructive
/// host commands, and any write/delete/modify/system/network verb are rejected.
pub fn is_safe_readonly_shell_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('`') {
        return false;
    }
    let normalized = normalize_command_text(trimmed);
    if protected_data_literal_mentioned(&normalized) || is_destructive_shell_command(trimmed) {
        return false;
    }
    if has_forbidden_readonly_operators(trimmed) {
        return false;
    }
    let stripped = strip_quoted(trimmed);
    if forbidden_readonly_token_scan(&stripped) {
        return false;
    }
    validate_readonly_script(trimmed)
}

fn contains_system_or_network_mutation(command: &str) -> bool {
    let stripped = strip_quoted(command);
    let lower = stripped.to_ascii_lowercase();
    if lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("ftp://")
        || lower.contains("ws://")
        || lower.contains("wss://")
    {
        return true;
    }
    if lower.contains("hklm:")
        || lower.contains("hkcu:")
        || lower.contains("hkcr:")
        || lower.contains("hku:")
        || lower.contains("hkcc:")
        || lower.contains("registry::")
    {
        return true;
    }
    let collapsed = collapse_whitespace(&lower);
    if SYSTEM_MUTATION_PHRASES
        .iter()
        .any(|phrase| collapsed.contains(phrase))
    {
        return true;
    }
    let tokens = lowercase_tokens(&lower);
    if tokens
        .iter()
        .any(|token| SYSTEM_MUTATION_COMMANDS.contains(&token.as_str()))
    {
        return true;
    }
    if tokens.iter().any(|token| token == "wmic")
        && tokens.iter().any(|token| {
            matches!(
                token.as_str(),
                "call" | "create" | "delete" | "set" | "terminate"
            )
        })
    {
        return true;
    }
    false
}

fn raw_shell_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c.is_whitespace()
                || matches!(
                    c,
                    ';' | '|' | '(' | ')' | '{' | '}' | ',' | '=' | '<' | '>' | '&' | '[' | ']'
                ) =>
            {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn token_is_outside_path(paths: &AppPaths, cwd: &std::path::Path, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let lower = token.to_ascii_lowercase().replace('\\', "/");
    if lower.contains("hklm:/")
        || lower.contains("hkcu:/")
        || lower.contains("hkcr:/")
        || lower.contains("hku:/")
        || lower.contains("hkcc:/")
        || lower.contains("registry::")
        || token.to_ascii_lowercase().contains("hklm:")
        || token.to_ascii_lowercase().contains("hkcu:")
    {
        return true;
    }
    for marker in [
        "$env:userprofile",
        "$env:appdata",
        "$env:localappdata",
        "$env:home",
        "$env:temp",
        "$env:tmp",
        "$env:programfiles",
        "$env:programdata",
        "$env:systemroot",
        "$env:windir",
        "%userprofile%",
        "%appdata%",
        "%localappdata%",
        "%temp%",
        "%tmp%",
        "%programfiles%",
        "%programdata%",
        "%systemroot%",
        "%windir%",
        "$home",
    ] {
        if lower.contains(marker) {
            if lower.contains("/.metis/workspace") || lower.contains(".metis/workspace") {
                continue;
            }
            return true;
        }
    }
    if lower.starts_with('~') || lower.starts_with("$home") {
        return true;
    }
    let bytes = token.as_bytes();
    if bytes.len() >= 3 {
        for index in 0..=bytes.len() - 3 {
            if bytes[index].is_ascii_alphabetic()
                && bytes[index + 1] == b':'
                && (bytes[index + 2] == b'\\' || bytes[index + 2] == b'/')
            {
                let candidate = &token[index..];
                let normalized = metis_core::normalize_path(std::path::Path::new(candidate));
                return !paths.is_within_workspace(&normalized);
            }
        }
    }
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && !bytes.get(2).is_some_and(|b| *b == b'\\' || *b == b'/')
    {
        // Drive-relative path (`C:foo`) resolves against an unknown drive cwd.
        return true;
    }
    if token.starts_with("//") || token.starts_with("\\\\") || token.starts_with('/') {
        return true;
    }
    if token.split(['/', '\\']).any(|component| component == "..") {
        let normalized = metis_core::normalize_path(&cwd.join(token));
        return !paths.is_within_workspace(&normalized);
    }
    false
}

fn shell_references_outside_workspace(
    paths: &AppPaths,
    command: &str,
    cwd: &std::path::Path,
) -> bool {
    raw_shell_tokens(command)
        .iter()
        .any(|token| token_is_outside_path(paths, cwd, token))
}

/// Shared, runtime-switchable access-mode handle. Cloning gives another crate
/// (for example the desktop backend) immediate control over policy decisions.
pub type SharedAccessMode = Arc<RwLock<AccessMode>>;

fn read_access_mode(lock: &RwLock<AccessMode>) -> AccessMode {
    *lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_access_mode(lock: &RwLock<AccessMode>, mode: AccessMode) {
    *lock
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
}

/// Policy for Metis's native built-in tools plus the existing MCP read-only
/// whitelist, supporting runtime-switchable [`AccessMode`].
///
/// - Hard `Deny` in every mode: non-`ToolUse` stop reasons, unknown tools,
///   protected Metis config/data paths, and destructive disk/boot commands.
/// - `Restricted` (default): workspace-first boundary. Reads and composite
///   read-only probes are allowed, workspace-contained writes/edits and shell
///   file/script operations are allowed; out-of-workspace writes or shell
///   access and system/network mutations require explicit approval.
/// - `FullAccess`: the four built-in tools are allowed without approval,
///   except for the hard redlines above.
#[derive(Clone)]
pub struct MetisToolPolicy {
    paths: AppPaths,
    mcp: Arc<dyn ToolPolicy>,
    access_mode: SharedAccessMode,
    shared_skills_dir: Option<PathBuf>,
}

impl MetisToolPolicy {
    pub fn new(paths: AppPaths) -> Self {
        let shared_skills_dir = AppPaths::resolve_shared_skills_dir();
        Self {
            paths,
            mcp: Arc::new(ReadOnlyToolPolicy::empty()),
            access_mode: Arc::new(RwLock::new(AccessMode::Restricted)),
            shared_skills_dir,
        }
    }

    pub fn with_mcp_policy(mut self, mcp: Arc<dyn ToolPolicy>) -> Self {
        self.mcp = mcp;
        self
    }

    /// Override the shared agents skills directory (`~/.agents/skills` by
    /// default), for deterministic tests and desktop wiring.
    pub fn with_shared_skills_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.shared_skills_dir = dir;
        self
    }

    /// Share an externally owned runtime access-mode handle.
    pub fn with_access_mode(mut self, handle: SharedAccessMode) -> Self {
        self.access_mode = handle;
        self
    }

    /// Initialize with a fresh handle set to `mode`.
    pub fn with_initial_access_mode(mut self, mode: AccessMode) -> Self {
        self.access_mode = Arc::new(RwLock::new(mode));
        self
    }

    pub fn access_mode_handle(&self) -> SharedAccessMode {
        Arc::clone(&self.access_mode)
    }

    pub fn access_mode(&self) -> AccessMode {
        read_access_mode(&self.access_mode)
    }

    /// Switch the mode immediately; the next decision observes the new value
    /// without rebuilding the policy or the adapter.
    pub fn set_access_mode(&self, mode: AccessMode) {
        write_access_mode(&self.access_mode, mode);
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
        let mode = self.access_mode();
        match tool {
            BUILTIN_READ_FILE => {
                let Some(path) = args.get("path").and_then(Value::as_str) else {
                    return Self::denial("invalid arguments: missing 'path'");
                };
                let resolved = resolve_tool_path(&self.paths, path);
                if is_protected_data_path(&self.paths, &resolved) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__{tool}' cannot access protected runtime data path '{}'",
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
                if is_within_workspace_real(&self.paths, &resolved)
                    || is_memory_path_real(&self.paths, &resolved)
                    || mode.is_full_access()
                {
                    return ToolPolicyDecision::Allow;
                }
                let workspace = metis_core::normalize_path(&self.paths.workspace_dir);
                if is_soul_path_real(&self.paths, &resolved) {
                    return ToolPolicyDecision::RequireApproval {
                        summary: format!(
                            "正在请求修改人格文件 SOUL.md：{}\n工具：{BUILTIN_SERVER_NAME}__{tool}\n工作目录：{}",
                            resolved.display(),
                            workspace.display()
                        ),
                    };
                }
                if is_skill_path_real(&self.paths, &resolved, self.shared_skills_dir.as_deref()) {
                    return ToolPolicyDecision::RequireApproval {
                        summary: format!(
                            "正在请求修改技能文件：{}\n工具：{BUILTIN_SERVER_NAME}__{tool}\n工作目录：{}",
                            resolved.display(),
                            workspace.display()
                        ),
                    };
                }
                ToolPolicyDecision::RequireApproval {
                    summary: format!(
                        "正在请求修改沙箱工作区外的文件：{}\n工具：{BUILTIN_SERVER_NAME}__{tool}\n工作目录：{}",
                        resolved.display(),
                        workspace.display()
                    ),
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
                if command_touches_protected_data_path(&self.paths, command) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__shell' command references protected runtime data paths"
                    ));
                }
                if command_touches_readonly_config_path(&self.paths, command)
                    && !is_safe_readonly_shell_command(command)
                {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__shell' cannot modify protected configuration paths (read-only access is permitted)"
                    ));
                }
                if is_destructive_shell_command(command) {
                    return Self::denial(format!(
                        "built-in tool '{BUILTIN_SERVER_NAME}__shell' command is destructive and always denied"
                    ));
                }
                if mode.is_full_access() {
                    return ToolPolicyDecision::Allow;
                }
                if !is_within_workspace_real(&self.paths, &cwd) {
                    return ToolPolicyDecision::RequireApproval {
                        summary: format!(
                            "命令请求在沙箱工作区外的目录执行：\n{command}\n工作目录：{}",
                            cwd.display()
                        ),
                    };
                }
                if is_safe_readonly_shell_command(command) {
                    return ToolPolicyDecision::Allow;
                }
                if contains_system_or_network_mutation(command)
                    || shell_references_outside_workspace(&self.paths, command, &cwd)
                {
                    return ToolPolicyDecision::RequireApproval {
                        summary: format!(
                            "命令尝试访问沙箱工作区外路径或执行系统变更，需确认：\n{command}\n工作目录：{}",
                            cwd.display()
                        ),
                    };
                }
                ToolPolicyDecision::Allow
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
            // Composite read-only probes: statements, pipes, hashes, blocks,
            // subexpressions, and local variable assignments.
            "Get-CimInstance Win32_OperatingSystem; Get-CimInstance Win32_Processor",
            "Get-CimInstance Win32_OperatingSystem\nGet-CimInstance Win32_Processor",
            "Get-CimInstance Win32_OperatingSystem\r\nGet-CimInstance Win32_Processor",
            "Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores,NumberOfLogicalProcessors | Format-List",
            "Get-CimInstance Win32_VideoController | Select-Object @{n='Name';e={$_.Name}}",
            "Get-CimInstance Win32_Processor | ForEach-Object { $_.Name }",
            "Get-Process | Where-Object { $_.CPU -gt 1 } | Sort-Object CPU -Descending | Select-Object -First 5 | Measure-Object",
            "$cpu = Get-CimInstance Win32_Processor; $cpu | Select-Object Name | ConvertTo-Json",
            "$os = Get-CimInstance Win32_OperatingSystem\n$os | Format-List Caption, Version",
            "$(Get-CimInstance Win32_OperatingSystem).Caption",
            "Get-Date $(whoami)",
            "echo hello",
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
            "Remove-Item notes.txt",
            "Set-Content notes.txt hi",
            "Invoke-WebRequest https://example.com",
            "iex (Get-Content script.txt)",
            "Get-Content ~/.metis/metis.db",
            "Get-Content $env:LOCALAPPDATA/metis/metis.db",
            "Get-Content memory-history.json",
            "Get-ChildItem | ForEach-Object { $_.Delete() }",
            "Get-CimInstance Win32_Process | ForEach-Object { Stop-Process -Id $_.ProcessId }",
            "Get-Date `whoami`",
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

        // ~/.metis/config.toml is read-only: read_file is allowed.
        assert_eq!(
            policy.decide(&builtin(
                "read_file",
                json!({"path": paths.config_path().to_string_lossy()}),
            )),
            ToolPolicyDecision::Allow
        );

        // Runtime data paths remain hard-denied for reads.
        for protected in [
            paths.database_path(),
            paths.memory_history_path(),
            paths.data_dir.join("credentials.json"),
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
                    assert!(summary.starts_with(&format!(
                        "正在请求修改沙箱工作区外的文件：{}",
                        metis_core::normalize_path(&outside_path).display()
                    )));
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

        // Workspace-contained file organization / scripts are auto-allowed.
        for command in [
            "Set-Content -Path notes.txt -Value 'hello'",
            "Remove-Item notes.txt",
            "Move-Item notes.txt archive/notes.txt",
            "Copy-Item notes.txt backup.txt",
            "New-Item -ItemType Directory -Path drafts",
            "Get-Date; Set-Content -Path notes.txt -Value 'hi'",
        ] {
            match policy.decide(&builtin(
                "shell",
                json!({"command": command, "cwd": "subdir"}),
            )) {
                ToolPolicyDecision::Allow => {}
                other => panic!("expected Allow for workspace command {command}, got {other:?}"),
            }
        }

        // Explicit cwd outside the workspace always needs approval.
        let outside_dir = tempfile::tempdir().expect("outside tempdir");
        match policy.decide(&builtin(
            "shell",
            json!({"command": "Get-Date", "cwd": outside_dir.path().to_string_lossy()}),
        )) {
            ToolPolicyDecision::RequireApproval { summary } => {
                assert!(summary.contains("Get-Date"));
                assert!(
                    summary.contains(
                        &metis_core::normalize_path(outside_dir.path())
                            .display()
                            .to_string()
                    )
                );
            }
            other => panic!("expected RequireApproval for outside cwd, got {other:?}"),
        }

        let outside_file = outside_dir.path().join("escape.txt");
        for command in [
            format!("Remove-Item {}", outside_file.display()),
            "Remove-Item ..\\escape.txt".to_string(),
            "Set-Content $env:USERPROFILE\\metis-out.txt hi".to_string(),
            "Set-Content D:\\metis-out.txt hi".to_string(),
            "Set-Content notes.txt hi > C:\\metis-out.txt".to_string(),
            "Move-Item notes.txt ..\\moved.txt".to_string(),
            "Copy-Item notes.txt $env:APPDATA\\copied.txt".to_string(),
        ] {
            match policy.decide(&builtin("shell", json!({"command": command}))) {
                ToolPolicyDecision::RequireApproval { summary } => {
                    assert!(
                        summary.contains(&command),
                        "summary must include full command: {summary}"
                    );
                    assert!(summary.contains("沙箱工作区外路径或执行系统变更"));
                }
                other => panic!("expected RequireApproval for {command}, got {other:?}"),
            }
        }

        for command in [
            "Invoke-WebRequest https://example.com",
            "Invoke-RestMethod https://example.com/api",
            "curl https://example.com",
            "wget https://example.com",
            "iex (Get-Content script.txt)",
            "Start-Process notepad.exe",
            "Stop-Process -Name notepad",
            "Restart-Computer -Force",
            "Set-Service -Name W32Time -StartupType Automatic",
            "reg add HKCU\\Software\\Test /v x /d 1",
            "reg delete HKLM\\Software\\Metis /f",
            "schtasks /create /tn test /tr calc.exe /sc once /st 00:00",
            "winget install --id Git.Git",
            "choco install git",
            "pip install requests",
            "Set-Content notes.txt hi; Stop-Process -Name notepad",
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

        // Read-only inspection of ~/.metis/config.toml is allowed.
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "Get-Content ~/.metis/config.toml"})
            )),
            ToolPolicyDecision::Allow
        );

        for command in [
            "Get-Content metis.db",
            "Get-Content memory-history.json",
            "Set-Content ~/.metis/config.toml hi",
            "Set-Content ..\\config.toml hi",
            "echo x >> ~/.metis/config.toml",
            "Format-Volume -DriveLetter C",
            "Clear-Disk -Number 0",
            "diskpart /s script.txt",
            "bcdedit /set {default}",
            "rm -rf /",
            "rd /s /q C:\\",
            "Remove-Item -Recurse -Force C:\\",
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

    #[test]
    fn restricted_composite_hardware_queries_need_zero_approvals() {
        let (_dir, paths) = test_paths();
        let policy = MetisToolPolicy::new(paths);
        let commands = [
            "Get-CimInstance Win32_Processor | Select-Object Name,NumberOfCores,NumberOfLogicalProcessors | Format-List",
            "Get-CimInstance Win32_VideoController | Select-Object @{n='Name';e={$_.Name}} | ConvertTo-Json",
            "$cpu = Get-CimInstance Win32_Processor; $mem = Get-CimInstance Win32_OperatingSystem; $cpu | Select-Object Name; $mem | Select-Object TotalVisibleMemorySize",
            "Get-CimInstance Win32_OperatingSystem\nGet-CimInstance Win32_Processor\nGet-CimInstance Win32_DiskDrive | Select-Object Model,Size",
            "Get-Process | Where-Object { $_.CPU -gt 1 } | Sort-Object CPU -Descending | Select-Object -First 5",
            "Get-CimInstance Win32_Processor | ForEach-Object { $_.Name }",
            "$cpu = Get-CimInstance Win32_Processor; $gpu = Get-CimInstance Win32_VideoController; $os = Get-CimInstance Win32_OperatingSystem; [PSCustomObject]@{ CPU = $cpu.Name; GPU = $gpu.Name; OS = $os.Caption } | ConvertTo-Json -Compress",
        ];
        for command in commands {
            let args = json!({"command": command});
            let decision = policy.decide(&builtin("shell", args));
            assert_eq!(
                decision,
                ToolPolicyDecision::Allow,
                "expected Allow for composite query: {command}"
            );
        }
    }

    #[test]
    fn full_access_allows_local_writes_and_system_commands_but_keeps_hard_redlines() {
        let (_dir, paths) = test_paths();
        let policy =
            MetisToolPolicy::new(paths.clone()).with_initial_access_mode(AccessMode::FullAccess);
        assert_eq!(policy.access_mode(), AccessMode::FullAccess);
        let outside_dir = tempfile::tempdir().expect("outside tempdir");
        let outside = outside_dir.path().join("outside.txt");

        assert_eq!(
            policy.decide(&builtin(
                "write_file",
                json!({"path": outside.to_string_lossy(), "content": "hello"})
            )),
            ToolPolicyDecision::Allow
        );
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "Restart-Computer -Force"})
            )),
            ToolPolicyDecision::Allow
        );
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": format!("Set-Content {} hi", outside.display())})
            )),
            ToolPolicyDecision::Allow
        );
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "reg add HKCU\\Software\\Test /v x /d 1"})
            )),
            ToolPolicyDecision::Allow
        );
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "Get-Date", "cwd": outside_dir.path().to_string_lossy()})
            )),
            ToolPolicyDecision::Allow
        );

        // config.toml is read-only (read allowed, write/mutating shell hard-denied)
        // while runtime data stays hard-denied for both reads and writes.
        assert_eq!(
            policy.decide(&builtin(
                "read_file",
                json!({"path": paths.config_path().to_string_lossy()})
            )),
            ToolPolicyDecision::Allow
        );
        assert!(matches!(
            policy.decide(&builtin(
                "write_file",
                json!({"path": paths.config_path().to_string_lossy(), "content": "x"})
            )),
            ToolPolicyDecision::Deny { .. }
        ));
        assert_eq!(
            policy.decide(&builtin(
                "shell",
                json!({"command": "Get-Content ~/.metis/config.toml"})
            )),
            ToolPolicyDecision::Allow
        );

        for protected_data in [paths.database_path(), paths.data_dir.join("metis.db")] {
            assert!(matches!(
                policy.decide(&builtin(
                    "read_file",
                    json!({"path": protected_data.to_string_lossy()})
                )),
                ToolPolicyDecision::Deny { .. }
            ));
            assert!(matches!(
                policy.decide(&builtin(
                    "write_file",
                    json!({"path": protected_data.to_string_lossy(), "content": "x"})
                )),
                ToolPolicyDecision::Deny { .. }
            ));
        }
        for command in [
            "Set-Content ~/.metis/config.toml 'hacked'",
            "echo x >> ~/.metis/config.toml",
            "Get-Content $env:LOCALAPPDATA/metis/metis.db",
            "Format-Volume -DriveLetter C",
            "Clear-Disk -Number 0",
            "diskpart /s script.txt",
            "bcdedit /set {default}",
            "rm -rf /",
            "rd /s /q C:\\",
        ] {
            assert!(
                matches!(
                    policy.decide(&builtin("shell", json!({"command": command}))),
                    ToolPolicyDecision::Deny { .. }
                ),
                "expected hard Deny in FullAccess for {command}"
            );
        }
        assert!(matches!(
            policy.decide(&invocation(
                "builtin",
                "builtin__shell",
                json!({"command": "Get-Date"}),
                StopReason::Length,
            )),
            ToolPolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            policy.decide(&builtin("delete_everything", json!({"path": "x"}))),
            ToolPolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn dynamic_access_mode_switch_changes_next_decision_without_rebuild() {
        let (_dir, paths) = test_paths();
        let policy = MetisToolPolicy::new(paths.clone());
        let handle = policy.access_mode_handle();
        let outside_dir = tempfile::tempdir().expect("outside tempdir");
        let outside_command = format!(
            "Set-Content {} hi",
            outside_dir.path().join("outside.txt").display()
        );
        let args = json!({"command": outside_command});

        assert_eq!(policy.access_mode(), AccessMode::Restricted);
        assert!(matches!(
            policy.decide(&builtin("shell", args.clone())),
            ToolPolicyDecision::RequireApproval { .. }
        ));

        // Switch through the shared handle used by the backend; the same policy
        // instance immediately observes the new mode.
        *handle.write().unwrap() = AccessMode::FullAccess;
        assert_eq!(
            policy.decide(&builtin("shell", args.clone())),
            ToolPolicyDecision::Allow
        );

        policy.set_access_mode(AccessMode::Restricted);
        assert_eq!(policy.access_mode(), AccessMode::Restricted);
        assert!(matches!(
            policy.decide(&builtin("shell", args)),
            ToolPolicyDecision::RequireApproval { .. }
        ));
    }
}
