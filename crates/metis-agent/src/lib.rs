//! `metis-agent`: yoagent 0.28.4 adapter, execution-time safety gate, MCP
//! transport/whitelist layer, search adapter and event translation.

pub mod adapter;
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
    AdapterConfig, AdapterError, AgentAdapter, RunOutcome, RunRequest, ToolRegistration,
    history_to_agent_messages,
};
pub use connection::{
    ConnectionErrorKind, ConnectionTestResult, DEFAULT_CONNECTION_TIMEOUT, test_model_connection,
    test_model_connection_cancellable,
};
pub use mcp::{
    ConnectionReport, McpServerConfig, McpService, McpServiceError, McpSnapshot, McpStatus,
    McpTransportConfig,
};
pub use policy::{ReadOnlyToolPolicy, TargetScope, ToolInvocation, ToolPolicy};
pub use provider::{ProviderConfig, ProviderConfigError, TimeoutProvider};
pub use receipt::{ReceiptError, ReceiptTracker};
pub use redact::{redact_args, summarize_text};
pub use search::{
    DisconnectedSearchProvider, McpSearchProvider, SearchError, SearchOptions, SearchProvider,
};
pub use secret::SecretString;
