//! Stable cross-crate contract types shared by `metis-core`, `metis-agent`,
//! and `apps/metis-desktop`.
//!
//! Workers extending `metis-core` may add modules and extend these types in
//! backwards-compatible ways, while keeping existing public field/variant names
//! intact so parallel crates compile cleanly on merge.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub type SessionId = String;
pub type RunId = String;
pub type ToolCallId = String;
pub type QueueItemId = String;

/// Resolved three-tier local directory layout for metis.
///
/// - `home_dir`: `~/.metis/` (or `$METIS_HOME`) - user-editable config & assets,
///   read-only to the Agent by default.
/// - `workspace_dir`: `~/.metis/workspace/` - default Agent `cwd` and write sandbox.
/// - `data_dir`: `%LOCALAPPDATA%\metis\` - SQLite DB, WAL, logs, caches;
///   not directly accessible to the Agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPaths {
    pub home_dir: PathBuf,
    pub workspace_dir: PathBuf,
    pub data_dir: PathBuf,
}

/// Runtime access mode for the builtin file/shell tools.
///
/// - `Restricted` (default): workspace-first boundary. Reads and queries are
///   allowed, writes inside `workspace_dir` are allowed, and out-of-workspace
///   or system-changing operations require explicit approval.
/// - `FullAccess`: local file and command tools run without approval, still
///   subject to the hard redlines (protected paths, destructive disk/boot
///   commands, unknown tools, truncated runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    #[default]
    Restricted,
    FullAccess,
}

impl AccessMode {
    pub fn is_full_access(self) -> bool {
        matches!(self, Self::FullAccess)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLink {
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
    pub provider: Option<String>,
}

/// Maximum number of images attached to one composer draft or message.
pub const MAX_IMAGE_ATTACHMENTS: usize = 8;
/// Maximum encoded byte size of a single image attachment.
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

/// Byte range of an atomic `#图片N` reference inside a message's text content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageReference {
    pub start: usize,
    pub end: usize,
}

/// One image attached to a user message or saved with a composer draft.
///
/// `number` is the 1-based composer-local ordinal rendered as `#图片{number}`.
/// It is never reused while the draft or message lives, and the original
/// encoded bytes are kept so history re-renders and multi-turn model requests
/// keep the real image payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<FileSource>,
    pub id: String,
    pub number: u32,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    #[serde(default)]
    pub reference: Option<ImageReference>,
}

/// Only workspace references retain a local root, for stale draft detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileSource {
    External(String),
    Workspace {
        root: std::path::PathBuf,
        relative: String,
    },
}

pub const MAX_TEXT_BYTES: usize = 128 * 1024;
pub const MAX_FILES: usize = 12;

impl ImageAttachment {
    pub fn is_image(&self) -> bool {
        self.mime_type.starts_with("image/")
    }

    pub fn label(&self) -> String {
        match &self.source {
            Some(FileSource::External(name)) => name.clone(),
            Some(FileSource::Workspace { relative, .. }) => format!("@{relative}"),
            None => format!("#图片{}", self.number),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub session_id: SessionId,
    pub role: MessageRole,
    pub content: String,
    pub sources: Vec<SourceLink>,
    pub format_version: u32,
    pub provider_metadata: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub attachments: Vec<ImageAttachment>,
}

/// Persisted parts of one session that changed since the previous UI snapshot.
/// Every entry also invalidates the session's summary (including draft state).
#[derive(Default, Debug)]
pub struct HistoryChange {
    pub messages: bool,
    pub runs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    WaitingApproval,
    Succeeded,
    Failed,
    Cancelled,
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPhase {
    NotDispatched,
    WaitingApproval,
    Dispatched,
    Completed,
    Denied,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolPolicyDecision {
    Allow,
    Deny { reason: String },
    RequireApproval { summary: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReceipt {
    pub tool_call_id: ToolCallId,
    pub server_name: String,
    pub tool_name: String,
    pub phase: ToolPhase,
    pub verifiable: bool,
    pub summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub query: String,
    pub max_results: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultItem {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppEventKind {
    RunStarted,
    TextDelta {
        delta: String,
    },
    ToolRequested {
        tool_call_id: ToolCallId,
        server_name: String,
        tool_name: String,
        redacted_args: String,
    },
    ToolApprovalRequired {
        tool_call_id: ToolCallId,
        server_name: String,
        tool_name: String,
        summary: String,
    },
    ToolFinished {
        receipt: ToolReceipt,
    },
    SourcesAttached {
        sources: Vec<SourceLink>,
    },
    RunTruncated {
        reason: String,
    },
    RunFinished {
        status: RunStatus,
        message: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEvent {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub kind: AppEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LocalCommand {
    NewSession,
    ResumeSession { query: Option<String> },
    SendMessage { content: String },
    SteerActiveRun { content: String },
    CancelRun { session_id: SessionId },
}
