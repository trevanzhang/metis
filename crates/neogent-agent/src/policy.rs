//! Tool authorization policy.
//!
//! `ToolPolicy` is the execution-time gate for every tool call. The default
//! implementation is a read-only allowlist: only explicitly listed
//! `(server, tool)` pairs may be advertised to the model or dispatched, the
//! assistant's stop reason must be `ToolUse`, arguments are validated against
//! a JSON-schema subset and dangerous built-in tool names (shell/file listing
//! helpers) are hard-denied.

use std::collections::{BTreeMap, HashSet};

use neogent_core::contracts::ToolPolicyDecision;
use serde_json::Value;
use yoagent::StopReason;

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
                path: "~/.neogent/workspace/a.txt".into(),
                within_workspace: true,
            },
        };
        assert_eq!(policy.decide(&inv), ToolPolicyDecision::Allow);
    }
}
