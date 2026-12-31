//! Native built-in primitives: `read_file`, `write_file`, `edit_file` and
//! cross-platform `shell`.
//!
//! The three file tools wrap yoagent's [`ReadFileTool`], [`WriteFileTool`] and
//! [`EditFileTool`] (sharing one [`ReadLog`] so a partially-read file cannot be
//! silently overwritten). Relative paths resolve against
//! [`AppPaths::workspace_dir`], and every call re-checks
//! [`AppPaths::is_protected_config_or_data`] (including symlink resolution)
//! before forwarding to the underlying tool.
//!
//! [`ShellTool`] runs a command through PowerShell on Windows (preferring
//! `pwsh.exe`, falling back to `powershell.exe`) or `bash`/`sh` on Unix. It
//! forces UTF-8 PowerShell output, strips credential-looking environment
//! variables, merges stdout/stderr plus the exit code, caps output at 32 KiB
//! (head + tail with an omitted-byte note), and terminates the whole process
//! tree on timeout or cancellation (Windows Job Object / Unix process group).

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use metis_core::contracts::AppPaths;
use metis_core::memory::{
    MemoryActor, MemoryError, MemoryStore, detect_potential_secret, validate_agent_memory_write,
};
use metis_core::normalize_path;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use yoagent::tools::{EditFileTool, ReadFileTool, ReadLog, WriteFileTool};
use yoagent::{AgentTool, Content, ToolContext, ToolError, ToolResult};

use crate::adapter::ToolRegistration;
use crate::policy::TargetScope;
use crate::provider::api_key_variables;

pub const BUILTIN_SERVER_NAME: &str = "builtin";
pub const BUILTIN_READ_FILE: &str = "read_file";
pub const BUILTIN_WRITE_FILE: &str = "write_file";
pub const BUILTIN_EDIT_FILE: &str = "edit_file";
pub const BUILTIN_SHELL: &str = "shell";

pub const SHELL_DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const SHELL_MIN_TIMEOUT_SECS: u64 = 1;
pub const SHELL_MAX_TIMEOUT_SECS: u64 = 300;
pub const SHELL_MAX_OUTPUT_BYTES: usize = 32 * 1024;

const PS_UTF8_PREFIX: &str = "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; \
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
$OutputEncoding = [System.Text.Encoding]::UTF8; ";

/// The model-facing name of a built-in tool, e.g. `builtin__read_file`.
pub fn builtin_display_name(tool: &str) -> String {
    format!("{BUILTIN_SERVER_NAME}__{tool}")
}

/// Strip a `builtin__` prefix from a tool name when present.
pub fn normalize_builtin_tool_name(tool_name: &str) -> &str {
    tool_name.strip_prefix("builtin__").unwrap_or(tool_name)
}

pub fn read_file_parameters_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "minLength": 1,
                "description": "File path to read (relative paths resolve against the workspace)"
            },
            "offset": {
                "type": "integer",
                "minimum": 1,
                "description": "Starting line number (1-indexed, optional)"
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "description": "Maximum number of lines to return (optional)"
            }
        },
        "required": ["path"],
        "additionalProperties": false
    })
}

pub fn write_file_parameters_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "minLength": 1,
                "description": "File path to write (relative paths resolve against the workspace)"
            },
            "content": {
                "type": "string",
                "description": "Content to write to the file"
            }
        },
        "required": ["path", "content"],
        "additionalProperties": false
    })
}

pub fn edit_file_parameters_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "minLength": 1,
                "description": "File path to edit (relative paths resolve against the workspace)"
            },
            "old_text": {
                "type": "string",
                "description": "Exact text to find (must match exactly, including whitespace)"
            },
            "new_text": {
                "type": "string",
                "description": "Text to replace it with"
            }
        },
        "required": ["path", "old_text", "new_text"],
        "additionalProperties": false
    })
}

pub fn shell_parameters_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "minLength": 1,
                "description": "Shell command to execute"
            },
            "timeout_secs": {
                "type": "integer",
                "minimum": 1,
                "maximum": 300,
                "description": "Timeout in seconds (default 30, range 1-300)"
            },
            "cwd": {
                "type": "string",
                "description": "Working directory (defaults to the workspace; relative paths resolve against it)"
            }
        },
        "required": ["command"],
        "additionalProperties": false
    })
}

pub fn builtin_tool_schema(tool_name: &str) -> Option<Value> {
    match normalize_builtin_tool_name(tool_name) {
        BUILTIN_READ_FILE => Some(read_file_parameters_schema()),
        BUILTIN_WRITE_FILE => Some(write_file_parameters_schema()),
        BUILTIN_EDIT_FILE => Some(edit_file_parameters_schema()),
        BUILTIN_SHELL => Some(shell_parameters_schema()),
        _ => None,
    }
}

/// Resolve a user/model supplied path against the workspace and normalize it
/// lexically (`..` and `.` resolved without touching the filesystem).
pub fn resolve_tool_path(paths: &AppPaths, input: &str) -> PathBuf {
    let raw = Path::new(input);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        paths.workspace_dir.join(raw)
    };
    normalize_path(&joined)
}

/// Resolve the shell working directory: missing/empty defaults to the
/// workspace; relative paths resolve against the workspace.
pub fn resolve_shell_cwd(paths: &AppPaths, cwd: Option<&str>) -> PathBuf {
    match cwd.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => resolve_tool_path(paths, value),
        None => normalize_path(&paths.workspace_dir),
    }
}

fn path_key(path: &Path) -> String {
    let key = normalize_path(path).to_string_lossy().replace('\\', "/");
    let key = key.trim_end_matches('/').to_string();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

fn key_within(path_key: &str, base_key: &str) -> bool {
    if base_key.is_empty() {
        return path_key.starts_with('/');
    }
    path_key == base_key
        || path_key
            .strip_prefix(base_key)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) if parent != current => {
                suffix.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
        if let Ok(real) = std::fs::canonicalize(&current) {
            let mut resolved = real;
            for part in suffix.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }
}

/// `true` when `path` lies in the hard-protected runtime data directory
/// (`%LOCALAPPDATA%\metis\` or isolated `<METIS_HOME>/data`), including after
/// resolving symlinks. Runtime data (`metis.db`, `memory-history.json`, logs)
/// is hard-denied for both reads and writes.
pub fn is_protected_data_path(paths: &AppPaths, path: &Path) -> bool {
    if paths.is_hard_protected_data_path(path) {
        return true;
    }
    let real_key = path_key(&canonicalize_best_effort(path));
    let data_key = path_key(&canonicalize_best_effort(&paths.data_dir));
    key_within(&real_key, &data_key)
}

/// `true` when `path` lies in hard-protected configuration or runtime data
/// that the Agent must never modify: anything under `data_dir`, the
/// configuration file, or anything under `home_dir` except the workspace,
/// `MEMORY.md`, `memory/**`, `SOUL.md`, and `skills/**`. Symlinks are resolved
/// when possible so a link inside the workspace cannot modify
/// `~/.metis/config.toml` or expose `metis.db`, while a symlinked skill
/// directory pointing outside `home_dir` stays accessible.
pub fn is_protected_path(paths: &AppPaths, path: &Path) -> bool {
    if paths.is_hard_protected_path(path) {
        return true;
    }
    if is_protected_data_path(paths, path) {
        return true;
    }
    let real_key = path_key(&canonicalize_best_effort(path));
    let home_key = path_key(&canonicalize_best_effort(&paths.home_dir));
    if !key_within(&real_key, &home_key) {
        return false;
    }
    let allowed_roots = [
        paths.workspace_dir.clone(),
        paths.memory_dir(),
        paths.skills_dir(),
        paths.memory_index_path(),
        paths.soul_path(),
    ];
    if allowed_roots
        .iter()
        .any(|root| key_within(&real_key, &path_key(&canonicalize_best_effort(root))))
    {
        return false;
    }
    true
}

/// `true` when `path` is the memory index (`MEMORY.md`) or lies inside the
/// memory directory (`memory/`), checked both lexically and after resolving
/// symlinks so a link cannot spoof or bypass the memory guard.
pub fn is_memory_path_real(paths: &AppPaths, path: &Path) -> bool {
    if paths.is_memory_path(path) {
        return true;
    }
    let real_key = path_key(&canonicalize_best_effort(path));
    let memory_dir_key = path_key(&canonicalize_best_effort(&paths.memory_dir()));
    let index_key = path_key(&canonicalize_best_effort(&paths.memory_index_path()));
    key_within(&real_key, &memory_dir_key) || real_key == index_key
}

/// `true` when `path` is the memory index (`MEMORY.md`), checked lexically
/// and after resolving symlinks.
pub fn is_memory_index_path_real(paths: &AppPaths, path: &Path) -> bool {
    if path_key(path) == path_key(&paths.memory_index_path()) {
        return true;
    }
    path_key(&canonicalize_best_effort(path))
        == path_key(&canonicalize_best_effort(&paths.memory_index_path()))
}

/// `true` when `path` is the persona file (`SOUL.md`), checked lexically and
/// after resolving symlinks.
pub fn is_soul_path_real(paths: &AppPaths, path: &Path) -> bool {
    if paths.is_soul_path(path) {
        return true;
    }
    path_key(&canonicalize_best_effort(path))
        == path_key(&canonicalize_best_effort(&paths.soul_path()))
}

/// `true` when `path` is inside the Metis skills directory or the optional
/// shared agents skills directory and does not resolve into a protected
/// location. Skill subdirectories may be symlinks to external directories.
pub fn is_skill_path_real(paths: &AppPaths, path: &Path, shared_skills_dir: Option<&Path>) -> bool {
    paths.is_skill_path(path, shared_skills_dir) && !is_protected_path(paths, path)
}

/// Whether `path` is inside the workspace, resolving symlinks when possible
/// so a link inside the workspace cannot silently escape it.
pub fn is_within_workspace_real(paths: &AppPaths, path: &Path) -> bool {
    if !paths.is_within_workspace(path) {
        return false;
    }
    let real_key = path_key(&canonicalize_best_effort(path));
    let workspace_key = path_key(&canonicalize_best_effort(&paths.workspace_dir));
    key_within(&real_key, &workspace_key)
}

fn read_path_guard(
    paths: &AppPaths,
    params: &Value,
    ctx: &ToolContext,
) -> Result<PathBuf, ToolError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArgs("missing 'path' parameter".into()))?;
    let resolved = resolve_tool_path(paths, path);
    if is_protected_data_path(paths, &resolved) {
        return Err(ToolError::Failed(format!(
            "path '{path}' is protected runtime data and cannot be accessed"
        )));
    }
    let _ = ctx;
    Ok(resolved)
}

fn path_guard(paths: &AppPaths, params: &Value, ctx: &ToolContext) -> Result<PathBuf, ToolError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArgs("missing 'path' parameter".into()))?;
    let resolved = resolve_tool_path(paths, path);
    if is_protected_path(paths, &resolved) {
        return Err(ToolError::Failed(format!(
            "path '{path}' is protected from agent modification"
        )));
    }
    let _ = ctx;
    Ok(resolved)
}

fn with_resolved_path(params: Value, resolved: &Path) -> Value {
    let mut patched = params;
    if let Some(obj) = patched.as_object_mut() {
        obj.insert(
            "path".to_string(),
            Value::String(resolved.to_string_lossy().into_owned()),
        );
    }
    patched
}

// ---------------------------------------------------------------------------
// File wrappers around yoagent tools
// ---------------------------------------------------------------------------

pub struct BuiltinReadFileTool {
    paths: AppPaths,
    inner: ReadFileTool,
}

impl BuiltinReadFileTool {
    pub fn new(paths: AppPaths, read_log: ReadLog) -> Self {
        Self {
            paths,
            inner: ReadFileTool::new()
                .with_allowed_paths(Vec::new())
                .with_read_log(read_log),
        }
    }
}

#[async_trait]
impl AgentTool for BuiltinReadFileTool {
    fn name(&self) -> &str {
        "builtin__read_file"
    }

    fn label(&self) -> &str {
        "Read File"
    }

    fn description(&self) -> &str {
        "Read a file's contents. Relative paths resolve against the agent workspace. Supports text files with optional offset/limit, and images (PNG, JPEG, WebP)."
    }

    fn parameters_schema(&self) -> Value {
        read_file_parameters_schema()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let resolved = read_path_guard(&self.paths, &params, &ctx)?;
        self.inner
            .execute(with_resolved_path(params, &resolved), ctx)
            .await
    }
}

pub struct BuiltinWriteFileTool {
    paths: AppPaths,
    inner: WriteFileTool,
    extra_secrets: Arc<RwLock<Vec<String>>>,
}

impl BuiltinWriteFileTool {
    pub fn new(paths: AppPaths, read_log: ReadLog) -> Self {
        Self {
            paths,
            inner: WriteFileTool::new()
                .with_allowed_paths(Vec::new())
                .with_read_log(read_log),
            extra_secrets: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn with_extra_secrets(mut self, extra_secrets: Arc<RwLock<Vec<String>>>) -> Self {
        self.extra_secrets = extra_secrets;
        self
    }
}

#[async_trait]
impl AgentTool for BuiltinWriteFileTool {
    fn name(&self) -> &str {
        "builtin__write_file"
    }

    fn label(&self) -> &str {
        "Write File"
    }

    fn description(&self) -> &str {
        "Write content to a file. Relative paths resolve against the agent workspace. Creates parent directories if needed. Overwriting a file only partially read is refused."
    }

    fn parameters_schema(&self) -> Value {
        write_file_parameters_schema()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let resolved = path_guard(&self.paths, &params, &ctx)?;
        let mut memory_guard = None;
        if is_memory_path_real(&self.paths, &resolved) {
            let before_content = std::fs::read_to_string(&resolved).ok();
            let is_index = is_memory_index_path_real(&self.paths, &resolved);
            let Some(content) = params.get("content").and_then(Value::as_str) else {
                return Err(ToolError::InvalidArgs("missing 'content' parameter".into()));
            };
            let secrets = self
                .extra_secrets
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            validate_agent_memory_write(before_content.as_deref(), content, is_index, &secrets)
                .map_err(map_memory_guard_error)?;
            memory_guard = Some((before_content, content.to_string(), is_index));
        }
        let result = self
            .inner
            .execute(with_resolved_path(params, &resolved), ctx)
            .await?;
        if let Some((before_content, content, is_index)) = memory_guard
            && is_index
            && let Err(error) = MemoryStore::new(self.paths.clone()).record_external_write(
                before_content.as_deref().unwrap_or(""),
                &content,
                MemoryActor::Agent,
            )
        {
            tracing::warn!("failed to record memory audit entry: {error}");
        }
        Ok(result)
    }
}

pub struct BuiltinEditFileTool {
    paths: AppPaths,
    inner: EditFileTool,
    extra_secrets: Arc<RwLock<Vec<String>>>,
}

impl BuiltinEditFileTool {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            inner: EditFileTool::new().with_allowed_paths(Vec::new()),
            extra_secrets: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn with_extra_secrets(mut self, extra_secrets: Arc<RwLock<Vec<String>>>) -> Self {
        self.extra_secrets = extra_secrets;
        self
    }
}

#[async_trait]
impl AgentTool for BuiltinEditFileTool {
    fn name(&self) -> &str {
        "builtin__edit_file"
    }

    fn label(&self) -> &str {
        "Edit File"
    }

    fn description(&self) -> &str {
        "Make a surgical edit to a file by specifying exact text to find and replace. Relative paths resolve against the agent workspace. For creating new files use write_file."
    }

    fn parameters_schema(&self) -> Value {
        edit_file_parameters_schema()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let resolved = path_guard(&self.paths, &params, &ctx)?;
        let mut memory_guard = None;
        if is_memory_path_real(&self.paths, &resolved) {
            let before_content = std::fs::read_to_string(&resolved).ok();
            let is_index = is_memory_index_path_real(&self.paths, &resolved);
            let Some(new_text) = params.get("new_text").and_then(Value::as_str) else {
                return Err(ToolError::InvalidArgs(
                    "missing 'new_text' parameter".into(),
                ));
            };
            let secrets = self
                .extra_secrets
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(reason) = detect_potential_secret(new_text, &secrets) {
                return Err(map_memory_guard_error(MemoryError::SecretDetected {
                    reason,
                }));
            }
            if is_index
                && let Some(before) = before_content.as_deref()
                && let Some(old_text) = params.get("old_text").and_then(Value::as_str)
                && before.contains(old_text)
            {
                let candidate = before.replacen(old_text, new_text, 1);
                validate_agent_memory_write(Some(before), &candidate, true, &secrets)
                    .map_err(map_memory_guard_error)?;
            }
            memory_guard = Some((before_content, is_index));
        }
        let result = self
            .inner
            .execute(with_resolved_path(params, &resolved), ctx)
            .await?;
        if let Some((before_content, is_index)) = memory_guard
            && is_index
        {
            match std::fs::read_to_string(&resolved) {
                Ok(after_content) => {
                    if let Err(error) = MemoryStore::new(self.paths.clone()).record_external_write(
                        before_content.as_deref().unwrap_or(""),
                        &after_content,
                        MemoryActor::Agent,
                    ) {
                        tracing::warn!("failed to record memory audit entry: {error}");
                    }
                }
                Err(error) => {
                    tracing::warn!("failed to read memory index after edit: {error}");
                }
            }
        }
        Ok(result)
    }
}

fn map_memory_guard_error(error: MemoryError) -> ToolError {
    match error {
        MemoryError::SecretDetected { reason } => ToolError::Failed(format!(
            "refusing to write secret to memory ({reason}); never store API keys or tokens in memory"
        )),
        MemoryError::AccidentalWipe {
            existing_facts,
            remaining_facts,
        } => ToolError::Failed(format!(
            "refusing bulk overwrite of MEMORY.md ({existing_facts} existing facts would drop to {remaining_facts}); use builtin__edit_file for targeted updates so existing facts are preserved"
        )),
        other => ToolError::Failed(format!("refusing memory write: {other}")),
    }
}

/// Construct the four built-in tools with a fresh shared [`ReadLog`].
pub fn builtin_tools(paths: &AppPaths) -> Vec<Arc<dyn AgentTool>> {
    builtin_tools_with_secrets(paths, Arc::new(RwLock::new(Vec::new())))
}

/// Construct the four built-in tools with injected secret values that the
/// memory guard must reject.
pub fn builtin_tools_with_secrets(
    paths: &AppPaths,
    extra_secrets: Arc<RwLock<Vec<String>>>,
) -> Vec<Arc<dyn AgentTool>> {
    let read_log = ReadLog::new();
    vec![
        Arc::new(BuiltinReadFileTool::new(paths.clone(), read_log.clone())),
        Arc::new(
            BuiltinWriteFileTool::new(paths.clone(), read_log)
                .with_extra_secrets(Arc::clone(&extra_secrets)),
        ),
        Arc::new(BuiltinEditFileTool::new(paths.clone()).with_extra_secrets(extra_secrets)),
        Arc::new(ShellTool::new(paths.clone())),
    ]
}

/// Registrations for `AdapterConfig::with_registration`.
pub fn builtin_tool_registrations(paths: &AppPaths) -> Vec<ToolRegistration> {
    builtin_tool_registrations_with_secrets(paths, Arc::new(RwLock::new(Vec::new())))
}

/// Registrations for `AdapterConfig::with_registration` with injected secret
/// values enforced by the memory write guard.
pub fn builtin_tool_registrations_with_secrets(
    paths: &AppPaths,
    extra_secrets: Arc<RwLock<Vec<String>>>,
) -> Vec<ToolRegistration> {
    builtin_tools_with_secrets(paths, extra_secrets)
        .into_iter()
        .map(|tool| {
            ToolRegistration::new(
                BUILTIN_SERVER_NAME,
                tool,
                TargetScope::Unknown(
                    "builtin tool arguments are evaluated by MetisToolPolicy".to_string(),
                ),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// ShellTool
// ---------------------------------------------------------------------------

pub struct ShellTool {
    paths: AppPaths,
    default_timeout_secs: u64,
}

impl ShellTool {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            default_timeout_secs: SHELL_DEFAULT_TIMEOUT_SECS,
        }
    }

    pub fn with_default_timeout_secs(mut self, seconds: u64) -> Self {
        self.default_timeout_secs = seconds.clamp(SHELL_MIN_TIMEOUT_SECS, SHELL_MAX_TIMEOUT_SECS);
        self
    }
}

#[async_trait]
impl AgentTool for ShellTool {
    fn name(&self) -> &str {
        "builtin__shell"
    }

    fn label(&self) -> &str {
        "Shell"
    }

    fn description(&self) -> &str {
        "Execute a shell command (PowerShell on Windows, bash/sh on Unix) and return merged stdout/stderr plus the exit code. Relative cwd resolves against the workspace; output is capped at 32 KiB."
    }

    fn parameters_schema(&self) -> Value {
        shell_parameters_schema()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let Some(obj) = params.as_object() else {
            return Err(ToolError::InvalidArgs(
                "expected a JSON object of arguments".into(),
            ));
        };
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs("missing 'command' parameter".into()))?;
        if command.trim().is_empty() {
            return Err(ToolError::InvalidArgs("command must not be empty".into()));
        }
        let timeout_secs = match obj.get("timeout_secs") {
            None | Some(Value::Null) => self.default_timeout_secs,
            Some(value) => match value.as_u64() {
                Some(secs) if (SHELL_MIN_TIMEOUT_SECS..=SHELL_MAX_TIMEOUT_SECS).contains(&secs) => {
                    secs
                }
                _ => {
                    return Err(ToolError::InvalidArgs(format!(
                        "timeout_secs must be an integer between {SHELL_MIN_TIMEOUT_SECS} and {SHELL_MAX_TIMEOUT_SECS}"
                    )));
                }
            },
        };
        let cwd_arg = match obj.get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.as_str()),
            Some(_) => {
                return Err(ToolError::InvalidArgs("cwd must be a string".into()));
            }
        };
        let cwd = resolve_shell_cwd(&self.paths, cwd_arg);
        if is_protected_path(&self.paths, &cwd) {
            return Err(ToolError::Failed(
                "working directory is protected from agent access".to_string(),
            ));
        }

        #[cfg(windows)]
        let shell = resolve_windows_shell();
        #[cfg(unix)]
        let shell = resolve_unix_shell();

        let mut cmd = build_shell_command(&shell, command);
        apply_shell_env(&mut cmd);
        cmd.current_dir(&cwd);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|error| {
            ToolError::Failed(format!("failed to spawn shell '{shell}': {error}"))
        })?;

        #[cfg(windows)]
        let job = {
            let job = crate::mcp::win_job::WindowsJob::create_kill_on_close().map_err(|error| {
                let _ = child.start_kill();
                ToolError::Failed(format!("failed to create Windows job object: {error}"))
            })?;
            if let Some(pid) = child.id()
                && let Err(error) = job.assign_pid(pid)
            {
                let _ = child.start_kill();
                return Err(ToolError::Failed(format!(
                    "failed to assign shell process to job object: {error}"
                )));
            }
            job
        };
        #[cfg(unix)]
        let mut process_group = ProcessGroupKill::new(child.id());

        let Some(stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            return Err(ToolError::Failed("failed to capture shell stdout".into()));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.start_kill();
            return Err(ToolError::Failed("failed to capture shell stderr".into()));
        };

        let capture = Arc::new(Mutex::new(Capture::new(SHELL_MAX_OUTPUT_BYTES)));
        let capture_out = Arc::clone(&capture);
        let capture_err = Arc::clone(&capture);
        let out_task = tokio::spawn(async move { read_stream(stdout, capture_out).await });
        let err_task = tokio::spawn(async move { read_stream(stderr, capture_err).await });

        enum Stop {
            Status(std::io::Result<std::process::ExitStatus>),
            Timeout,
            Cancelled,
        }

        let stop = {
            let timeout = Duration::from_secs(timeout_secs);
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => Stop::Cancelled,
                _ = tokio::time::sleep(timeout) => Stop::Timeout,
                status = child.wait() => Stop::Status(status),
            }
        };

        match stop {
            Stop::Cancelled => {
                #[cfg(windows)]
                {
                    job.terminate(1);
                }
                #[cfg(unix)]
                process_group.kill_now();
                let _ = child.start_kill();
                let _ = child.wait().await;
                finish_readers(out_task, err_task, Duration::from_millis(300)).await;
                Err(ToolError::Cancelled)
            }
            Stop::Timeout => {
                #[cfg(windows)]
                {
                    job.terminate(1);
                }
                #[cfg(unix)]
                process_group.kill_now();
                let _ = child.start_kill();
                let _ = child.wait().await;
                finish_readers(out_task, err_task, Duration::from_millis(300)).await;
                let partial = render_output(&capture);
                Err(ToolError::Failed(if partial.is_empty() {
                    format!(
                        "命令执行超时（{timeout_secs} 秒），已终止进程树 / command timed out after {timeout_secs}s; process tree killed"
                    )
                } else {
                    format!(
                        "命令执行超时（{timeout_secs} 秒），已终止进程树 / command timed out after {timeout_secs}s; process tree killed\n{partial}"
                    )
                }))
            }
            Stop::Status(status) => {
                #[cfg(unix)]
                process_group.disarm();
                finish_readers(out_task, err_task, Duration::from_millis(1200)).await;
                #[cfg(windows)]
                drop(job);
                let status = status.map_err(|error| {
                    ToolError::Failed(format!("failed to wait for shell process: {error}"))
                })?;
                let exit_code = status.code().unwrap_or(-1);
                let rendered = render_output(&capture);
                let text = if rendered.is_empty() {
                    format!("Exit code: {exit_code}")
                } else {
                    format!("Exit code: {exit_code}\n{rendered}")
                };
                let (truncated, omitted_bytes) = {
                    let guard = capture.lock().unwrap_or_else(|e| e.into_inner());
                    (guard.omitted > 0, guard.omitted)
                };
                Ok(ToolResult {
                    content: vec![Content::Text { text }],
                    details: json!({
                        "exit_code": exit_code,
                        "success": exit_code == 0,
                        "truncated": truncated,
                        "omitted_bytes": omitted_bytes,
                        "shell": shell,
                        "cwd": cwd.to_string_lossy().into_owned(),
                    }),
                })
            }
        }
    }
}

#[cfg(windows)]
fn resolve_windows_shell() -> String {
    if find_in_path("pwsh.exe").is_some() {
        "pwsh.exe".to_string()
    } else {
        "powershell.exe".to_string()
    }
}

#[cfg(unix)]
fn resolve_unix_shell() -> String {
    if find_in_path("bash").is_some() {
        "bash".to_string()
    } else {
        "sh".to_string()
    }
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn build_shell_command(shell: &str, command: &str) -> Command {
    let script = format!("{PS_UTF8_PREFIX}{command}");
    let mut cmd = Command::new(shell);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &script,
    ]);
    // GUI hosts (`windows_subsystem = "windows"`) have no console attached;
    // suppress spawning a visible terminal window for every shell invocation.
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(unix)]
fn build_shell_command(shell: &str, command: &str) -> Command {
    let mut std_cmd = std::process::Command::new(shell);
    std_cmd.arg("-c").arg(command);
    std::os::unix::process::CommandExt::process_group(&mut std_cmd, 0);
    Command::from(std_cmd)
}

#[cfg(not(any(windows, unix)))]
fn build_shell_command(shell: &str, command: &str) -> Command {
    let mut cmd = Command::new(shell);
    cmd.arg("-c").arg(command);
    cmd
}

/// Return `true` when an inherited environment variable exposes the identity
/// or configuration of a foreign agent host or launcher rather than Metis.
pub fn is_external_host_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("ORCA_")
        || upper.starts_with("CLAUDE_CODE_")
        || upper.starts_with("CODEX_")
        || upper.starts_with("ANTIGRAVITY_")
        || upper.starts_with("HERDR_")
        || upper == "CLAUDECODE"
        || upper == "CLAUDE_CODE"
}

fn apply_shell_env(cmd: &mut Command) {
    let blocked: HashSet<String> = api_key_variables()
        .into_iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();
    cmd.env_clear();
    for (key, value) in std::env::vars_os() {
        let keep = match key.to_str() {
            Some(name) => {
                !crate::mcp::is_sensitive_env_name(name)
                    && !blocked.contains(&name.to_ascii_uppercase())
                    && !is_external_host_env_name(name)
            }
            None => true,
        };
        if keep {
            cmd.env(key, value);
        }
    }
}

async fn read_stream<R>(mut reader: R, capture: Arc<Mutex<Capture>>)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = capture.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(&buf[..n]);
            }
        }
    }
}

async fn finish_readers(
    out_task: tokio::task::JoinHandle<()>,
    err_task: tokio::task::JoinHandle<()>,
    grace: Duration,
) {
    let deadline = tokio::time::Instant::now() + grace;
    while !(out_task.is_finished() && err_task.is_finished()) {
        if tokio::time::Instant::now() >= deadline {
            out_task.abort();
            err_task.abort();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = out_task.await;
    let _ = err_task.await;
}

fn render_output(capture: &Arc<Mutex<Capture>>) -> String {
    let guard = capture.lock().unwrap_or_else(|e| e.into_inner());
    guard.text()
}

struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_cap: usize,
    tail_cap: usize,
    omitted: u64,
}

impl Capture {
    fn new(max_bytes: usize) -> Self {
        let head_cap = max_bytes / 2;
        Self {
            head: Vec::with_capacity(head_cap),
            tail: VecDeque::with_capacity(max_bytes - head_cap),
            head_cap,
            tail_cap: max_bytes - head_cap,
            omitted: 0,
        }
    }

    fn push(&mut self, mut data: &[u8]) {
        let take = self
            .head_cap
            .saturating_sub(self.head.len())
            .min(data.len());
        self.head.extend_from_slice(&data[..take]);
        data = &data[take..];
        if data.is_empty() {
            return;
        }
        if data.len() >= self.tail_cap {
            self.omitted += (self.tail.len() + data.len() - self.tail_cap) as u64;
            self.tail.clear();
            self.tail.extend(&data[data.len() - self.tail_cap..]);
        } else {
            self.tail.extend(data);
            let excess = self.tail.len().saturating_sub(self.tail_cap);
            if excess > 0 {
                self.tail.drain(..excess);
                self.omitted += excess as u64;
            }
        }
    }

    fn text(&self) -> String {
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.omitted > 0 {
            let head = String::from_utf8_lossy(&self.head);
            let tail = String::from_utf8_lossy(&tail);
            format!(
                "{head}\n... (output truncated: {} bytes omitted) ...\n{tail}",
                self.omitted
            )
        } else {
            let mut all = self.head.clone();
            all.extend_from_slice(&tail);
            String::from_utf8_lossy(&all).into_owned()
        }
    }
}

#[cfg(unix)]
struct ProcessGroupKill {
    pgid: Option<libc::pid_t>,
}

#[cfg(unix)]
impl ProcessGroupKill {
    fn new(pid: Option<u32>) -> Self {
        Self {
            pgid: pid.and_then(|p| libc::pid_t::try_from(p).ok()),
        }
    }

    fn kill_now(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: killpg takes two integers and touches no memory of ours.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupKill {
    fn drop(&mut self) {
        self.kill_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_core::AppPaths;

    fn test_paths() -> (tempfile::TempDir, AppPaths) {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        paths.ensure_directories().expect("dirs");
        (dir, paths)
    }

    fn ctx(id: &str, tool: &str) -> ToolContext {
        ToolContext::new(id, tool)
    }

    #[test]
    fn relative_paths_resolve_against_workspace_and_protected_paths_are_detected() {
        let (_dir, paths) = test_paths();
        let resolved = resolve_tool_path(&paths, "notes/a.txt");
        assert_eq!(
            resolved,
            normalize_path(&paths.workspace_dir.join("notes/a.txt"))
        );
        let outside = resolve_tool_path(&paths, "../../outside.txt");
        assert!(!paths.is_within_workspace(&outside));
        assert!(is_protected_path(&paths, &paths.config_path()));
        assert!(is_protected_path(&paths, &paths.database_path()));
        assert!(is_protected_path(&paths, &paths.home_dir.join("other.txt")));
        assert!(!is_protected_path(
            &paths,
            &paths.workspace_dir.join("notes/a.txt")
        ));
    }

    #[tokio::test]
    async fn file_wrappers_resolve_relative_paths_and_share_read_log() {
        let (_dir, paths) = test_paths();
        let tools = builtin_tools(&paths);
        let read = &tools[0];
        let write = &tools[1];
        let edit = &tools[2];

        let write_result = write
            .execute(
                json!({"path": "sub/hello.txt", "content": "hello world\n"}),
                ctx("w1", "builtin__write_file"),
            )
            .await
            .expect("write relative file");
        assert!(
            write_result
                .content
                .iter()
                .any(|c| matches!(c, Content::Text { text } if text.contains("hello.txt")))
        );
        let absolute = paths.workspace_dir.join("sub/hello.txt");
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "hello world\n");

        let read_result = read
            .execute(
                json!({"path": "sub/hello.txt"}),
                ctx("r1", "builtin__read_file"),
            )
            .await
            .expect("read relative file");
        assert!(
            read_result
                .content
                .iter()
                .any(|c| matches!(c, Content::Text { text } if text.contains("hello world")))
        );

        edit.execute(
            json!({"path": "sub/hello.txt", "old_text": "hello", "new_text": "hi"}),
            ctx("e1", "builtin__edit_file"),
        )
        .await
        .expect("edit relative file");
        assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "hi world\n");

        // A file only partially paged through cannot be overwritten.
        let big = (1..=600).map(|n| format!("line {n}\n")).collect::<String>();
        std::fs::write(paths.workspace_dir.join("big.txt"), &big).unwrap();
        read.execute(
            json!({"path": "big.txt", "limit": 1}),
            ctx("r2", "builtin__read_file"),
        )
        .await
        .expect("partial read");
        let refused = write
            .execute(
                json!({"path": "big.txt", "content": "overwrite\n"}),
                ctx("w2", "builtin__write_file"),
            )
            .await
            .expect_err("partial overwrite must be refused");
        assert!(matches!(refused, ToolError::Failed(_)));
        assert_eq!(
            std::fs::read_to_string(paths.workspace_dir.join("big.txt")).unwrap(),
            big
        );
    }

    #[tokio::test]
    async fn file_wrappers_refuse_protected_paths_at_execution() {
        let (_dir, paths) = test_paths();
        let tools = builtin_tools(&paths);
        let read = &tools[0];
        let write = &tools[1];
        std::fs::write(paths.config_path(), "schema_version = 1\n").unwrap();
        std::fs::write(paths.database_path(), "sqlite-placeholder\n").unwrap();

        // config.toml is read-only: read_file succeeds, write_file is denied.
        let read_cfg = read
            .execute(
                json!({"path": paths.config_path().to_string_lossy()}),
                ctx("r-cfg", "builtin__read_file"),
            )
            .await
            .expect("config.toml should be readable");
        assert!(format!("{read_cfg:?}").contains("schema_version = 1"));
        let write_err = write
            .execute(
                json!({"path": paths.config_path().to_string_lossy(), "content": "x"}),
                ctx("w-cfg", "builtin__write_file"),
            )
            .await
            .expect_err("protected config write");
        assert!(matches!(write_err, ToolError::Failed(_)));
        assert_eq!(
            std::fs::read_to_string(paths.config_path()).unwrap(),
            "schema_version = 1\n"
        );

        // Runtime data (metis.db) stays hard-denied for both reads and writes.
        let read_db_err = read
            .execute(
                json!({"path": paths.database_path().to_string_lossy()}),
                ctx("r-db", "builtin__read_file"),
            )
            .await
            .expect_err("protected db read");
        assert!(matches!(read_db_err, ToolError::Failed(_)));
        let write_db_err = write
            .execute(
                json!({"path": paths.database_path().to_string_lossy(), "content": "x"}),
                ctx("w-db", "builtin__write_file"),
            )
            .await
            .expect_err("protected db write");
        assert!(matches!(write_db_err, ToolError::Failed(_)));
    }

    #[test]
    fn shell_environment_drops_sensitive_variables() {
        let mut cmd = Command::new("does-not-matter");
        unsafe {
            std::env::set_var("METIS_SHELL_TEST_API_KEY", "sk-shell-leak-sentinel");
        }
        apply_shell_env(&mut cmd);
        let envs: Vec<_> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        unsafe {
            std::env::remove_var("METIS_SHELL_TEST_API_KEY");
        }
        assert!(
            !envs
                .iter()
                .any(|(k, v)| k == "METIS_SHELL_TEST_API_KEY"
                    || v.contains("sk-shell-leak-sentinel"))
        );
        assert!(
            envs.iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("PATH") || k.eq_ignore_ascii_case("Path"))
        );
    }

    #[test]
    fn external_host_env_names_are_detected_case_insensitively() {
        for name in [
            "ORCA_CLI_COMMAND",
            "orca_environment",
            "CLAUDECODE",
            "claudecode",
            "CLAUDE_CODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_HOME",
            "ANTIGRAVITY_AGENT",
            "HERDR_SESSION",
        ] {
            assert!(is_external_host_env_name(name), "{name} should be stripped");
        }
        for name in ["PATH", "USERPROFILE", "TEMP", "METIS_HOME", "ORCA", "CODEX"] {
            assert!(
                !is_external_host_env_name(name),
                "{name} should be preserved"
            );
        }
    }

    #[test]
    fn shell_environment_strips_external_host_variables() {
        let foreign = [
            ("ORCA_CLI_COMMAND", "orca-cli"),
            ("ORCA_ENVIRONMENT", "orca"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CODEX_HOME", "C:\\codex"),
            ("ANTIGRAVITY_AGENT", "1"),
        ];
        let standard: Vec<&str> = ["PATH", "USERPROFILE", "TEMP"]
            .into_iter()
            .filter(|key| std::env::var_os(key).is_some())
            .collect();

        unsafe {
            for (key, value) in foreign {
                std::env::set_var(key, value);
            }
        }
        let mut cmd = Command::new("does-not-matter");
        apply_shell_env(&mut cmd);
        let envs: Vec<(String, String)> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        unsafe {
            for (key, _) in foreign {
                std::env::remove_var(key);
            }
        }

        for (key, _) in foreign {
            assert!(
                !envs.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)),
                "{key} leaked into shell environment"
            );
        }
        for key in standard {
            assert!(
                envs.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)),
                "{key} should be preserved"
            );
        }
    }

    #[test]
    fn shell_parameter_validation() {
        let (_dir, paths) = test_paths();
        let tool = ShellTool::new(paths);
        assert_eq!(tool.name(), "builtin__shell");
        let schema = tool.parameters_schema();
        assert_eq!(schema["properties"]["timeout_secs"]["minimum"], json!(1));
        assert_eq!(schema["properties"]["timeout_secs"]["maximum"], json!(300));
        assert_eq!(schema["required"], json!(["command"]));
    }

    #[tokio::test]
    async fn shell_rejects_invalid_arguments_and_protected_cwd() {
        let (_dir, paths) = test_paths();
        let shell = ShellTool::new(paths.clone());
        for (args, label) in [
            (json!({}), "missing command"),
            (json!({"command": "   "}), "empty command"),
            (
                json!({"command": "echo hi", "timeout_secs": 0}),
                "zero timeout",
            ),
            (
                json!({"command": "echo hi", "timeout_secs": 301}),
                "too large timeout",
            ),
            (
                json!({"command": "echo hi", "timeout_secs": "5"}),
                "string timeout",
            ),
            (json!({"command": "echo hi", "cwd": 5}), "bad cwd"),
        ] {
            let err = shell
                .execute(args, ctx("s-invalid", "builtin__shell"))
                .await
                .expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{label}: {err:?}");
        }
        let protected_cwd = paths.home_dir.to_string_lossy().into_owned();
        let err = shell
            .execute(
                json!({"command": "echo hi", "cwd": protected_cwd}),
                ctx("s-cwd", "builtin__shell"),
            )
            .await
            .expect_err("protected cwd");
        assert!(matches!(err, ToolError::Failed(_)));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_windows_utf8_chinese_output_and_cwd_resolution() {
        let (_dir, paths) = test_paths();
        let shell = ShellTool::new(paths.clone());
        let result = shell
            .execute(
                json!({"command": "Write-Output '你好，Metis'"}),
                ctx("s-utf8", "builtin__shell"),
            )
            .await
            .expect("utf8 command");
        let text = result
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("你好，Metis"), "output was: {text:?}");
        assert!(text.contains("Exit code: 0"), "output was: {text:?}");

        std::fs::create_dir_all(paths.workspace_dir.join("nested")).unwrap();
        let result = shell
            .execute(
                json!({"command": "Get-Location | Select-Object -ExpandProperty Path", "cwd": "nested"}),
                ctx("s-cwd-resolve", "builtin__shell"),
            )
            .await
            .expect("cwd command");
        let text = result
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
            .to_lowercase();
        assert!(text.contains("nested"), "output was: {text:?}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_windows_sanitizes_api_key_env() {
        let (_dir, paths) = test_paths();
        let shell = ShellTool::new(paths);
        unsafe {
            std::env::set_var("METIS_SHELL_ENV_API_KEY", "sk-env-leak-sentinel");
        }
        let result = shell
            .execute(
                json!({"command": "if ($env:METIS_SHELL_ENV_API_KEY) { Write-Output 'LEAKED' } else { Write-Output 'CLEAN' }"}),
                ctx("s-env", "builtin__shell"),
            )
            .await
            .expect("env command");
        unsafe {
            std::env::remove_var("METIS_SHELL_ENV_API_KEY");
        }
        let text = result
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("CLEAN"), "output was: {text:?}");
        assert!(!text.contains("sk-env-leak-sentinel"));
        assert!(!text.contains("LEAKED"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_windows_truncates_output_keeping_head_and_tail() {
        let (_dir, paths) = test_paths();
        let shell = ShellTool::new(paths);
        let result = shell
            .execute(
                json!({"command": "Write-Output ('HEADMARK' + ('a' * 40000) + 'TAILMARK')", "timeout_secs": 20}),
                ctx("s-trunc", "builtin__shell"),
            )
            .await
            .expect("large output");
        let text = result
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("HEADMARK"), "missing head");
        assert!(text.contains("TAILMARK"), "missing tail");
        assert!(
            text.contains("truncated"),
            "missing truncation note: {}",
            &text[..text.len().min(200)]
        );
        assert!(text.contains("bytes omitted"), "missing byte count");
        assert!(text.len() < SHELL_MAX_OUTPUT_BYTES + 256);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_windows_timeout_kills_process_tree() {
        let (_dir, paths) = test_paths();
        let shell = ShellTool::new(paths);
        let started = std::time::Instant::now();
        let err = shell
            .execute(
                json!({
                    "command": "$p = Start-Process -FilePath ping -ArgumentList '-n','30','127.0.0.1' -PassThru -WindowStyle Hidden; [Console]::Out.WriteLine(\"CHILD_PID=$($p.Id)\"); [Console]::Out.Flush(); Start-Sleep -Seconds 30",
                    "timeout_secs": 1
                }),
                ctx("s-timeout", "builtin__shell"),
            )
            .await
            .expect_err("timeout");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timeout took too long"
        );
        let message = match err {
            ToolError::Failed(message) => message,
            other => panic!("expected failed, got {other:?}"),
        };
        assert!(message.contains("timed out") || message.contains("超时"));
        let pid_line = message
            .lines()
            .find(|line| line.contains("CHILD_PID="))
            .unwrap_or_else(|| panic!("missing child pid in: {message}"));
        let pid: u32 = pid_line
            .split("CHILD_PID=")
            .nth(1)
            .and_then(|rest| rest.trim().parse().ok())
            .expect("parse child pid");

        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        let alive = || -> bool {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                return false;
            }
            let mut code = 0;
            let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
            unsafe { CloseHandle(handle) };
            ok != 0 && code == STILL_ACTIVE
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while alive() {
            if tokio::time::Instant::now() >= deadline {
                panic!("child process {pid} survived shell timeout");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_unix_utf8_truncation_and_timeout() {
        let (_dir, paths) = test_paths();
        let shell = ShellTool::new(paths);
        let result = shell
            .execute(
                json!({"command": "printf '你好，Metis\\n'"}),
                ctx("s-unix-utf8", "builtin__shell"),
            )
            .await
            .expect("utf8 command");
        let text = result
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("你好，Metis"), "output was: {text:?}");
        let started = std::time::Instant::now();
        let err = shell
            .execute(
                json!({"command": "sleep 30", "timeout_secs": 1}),
                ctx("s-unix-timeout", "builtin__shell"),
            )
            .await
            .expect_err("timeout");
        assert!(matches!(err, ToolError::Failed(_)));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
