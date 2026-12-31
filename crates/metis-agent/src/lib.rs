//! `metis-agent`: yoagent 0.28.4 adapter, execution-time safety gate, MCP
//! transport/whitelist layer, search adapter and event translation.

pub mod adapter;
pub mod builtin_tools;
pub mod connection;
pub mod mcp;
pub mod policy;
pub mod provider;
pub mod receipt;
pub mod redact;
pub mod search;
pub mod secret;

pub use metis_core::contracts;

pub use adapter::{
    AdapterConfig, AdapterError, AgentAdapter, ApprovalHandler, ApprovalRequest, RunOutcome,
    RunRequest, ToolRegistration, history_to_agent_messages,
};
pub use builtin_tools::{
    BUILTIN_EDIT_FILE, BUILTIN_READ_FILE, BUILTIN_SERVER_NAME, BUILTIN_SHELL, BUILTIN_WRITE_FILE,
    BuiltinEditFileTool, BuiltinReadFileTool, BuiltinWriteFileTool, SHELL_MAX_OUTPUT_BYTES,
    ShellTool, builtin_display_name, builtin_tool_registrations,
    builtin_tool_registrations_with_secrets, builtin_tools, builtin_tools_with_secrets,
    is_memory_index_path_real, is_memory_path_real, is_protected_data_path, is_protected_path,
    is_skill_path_real, is_soul_path_real, is_within_workspace_real, resolve_shell_cwd,
    resolve_tool_path,
};
pub use connection::{
    ConnectionErrorKind, ConnectionTestResult, DEFAULT_CONNECTION_TIMEOUT, FetchModelsResult,
    fetch_provider_models, fetch_provider_models_cancellable, test_model_connection,
    test_model_connection_cancellable,
};
pub use mcp::{
    ConnectionReport, McpServerConfig, McpService, McpServiceError, McpSnapshot, McpStatus,
    McpTransportConfig,
};
pub use policy::{
    MetisToolPolicy, ReadOnlyToolPolicy, SharedAccessMode, TargetScope, ToolInvocation, ToolPolicy,
    command_touches_protected_data_path, command_touches_protected_path,
    command_touches_readonly_config_path, is_destructive_shell_command,
    is_safe_readonly_shell_command,
};
pub use provider::{ProviderConfig, ProviderConfigError, TimeoutProvider};
pub use receipt::{ReceiptError, ReceiptTracker};
pub use redact::{redact_args, summarize_text};
pub use search::{
    DisconnectedSearchProvider, McpSearchProvider, SearchError, SearchOptions, SearchProvider,
};
pub use secret::SecretString;
