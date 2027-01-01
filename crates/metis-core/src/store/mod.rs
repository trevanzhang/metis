//! SQLite persistence for metis.
//!
//! The database lives under the protected runtime data directory
//! (`%LOCALAPPDATA%\metis\metis.db`, or an isolated data directory when
//! `METIS_HOME` is set). It runs with WAL journaling, foreign keys, and
//! `secure_delete` enabled. Failed reads or migrations return structured
//! errors and never silently replace an existing database with an empty one.

pub mod migrations;

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::contracts::{
    ChatMessage, HistoryChange, ImageAttachment, ImageReference, MessageRole, RunId, RunStatus,
    SessionId, SourceLink, ToolCallId, ToolPhase, ToolPolicyDecision,
};
use crate::queue::{QueueState, QueuedMessage};
use crate::run::{RunState, ToolCallRecord};
use crate::session::{Draft, SessionInfo};

pub use migrations::LATEST_SCHEMA_VERSION;

const ACTIVE_SESSION_KEY: &str = "active_session_id";
const QUEUE_PAUSED_KEY_PREFIX: &str = "queue_paused:";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error during {operation}: {source}")]
    Sqlite {
        operation: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("database migration {version} ({name}) failed: {source}")]
    Migration {
        version: u32,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },
    #[error("database schema version {found} is newer than supported version {latest}")]
    UnsupportedSchemaVersion { found: u32, latest: u32 },
    #[error("corrupt row in {table}: {detail}")]
    CorruptRow { table: &'static str, detail: String },
    #[error("session not found: {0}")]
    SessionNotFound(SessionId),
    #[error("record not found: {0}")]
    NotFound(String),
    #[error("invalid data: {0}")]
    InvalidData(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session: SessionInfo,
    pub matched_title: bool,
    pub matched_messages: u64,
    pub snippet: Option<String>,
    pub latest_run_status: Option<RunStatus>,
}

/// Result of atomically truncating a session's history for a regenerate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncateForRegenerate {
    /// Target user prompt message right before the truncated assistant turn.
    pub target_user_message: ChatMessage,
    /// All remaining messages in the session (up to and including
    /// `target_user_message`).
    pub remaining_messages: Vec<ChatMessage>,
    /// Number of deleted messages (the target assistant message and any
    /// trailing turns).
    pub deleted_count: u64,
}

/// Result of atomically editing a user prompt and truncating later turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditUserMessageResult {
    /// The updated user message (same id, revised content and attachments).
    pub target_user_message: ChatMessage,
    /// Messages up to and including the revised user prompt.
    pub remaining_messages: Vec<ChatMessage>,
    /// Number of deleted messages after `user_seq`.
    pub deleted_count: u64,
    /// Original user prompt text before the edit.
    pub previous_content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClearSummary {
    pub sessions: u64,
    pub messages: u64,
    pub drafts: u64,
    pub runs: u64,
    pub queued_messages: u64,
    pub tool_calls: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub unverified_run_ids: Vec<RunId>,
    pub unknown_tool_call_ids: Vec<ToolCallId>,
    pub paused_sessions: Vec<SessionId>,
}

impl RecoveryReport {
    pub fn has_changes(&self) -> bool {
        !self.unverified_run_ids.is_empty()
            || !self.unknown_tool_call_ids.is_empty()
            || !self.paused_sessions.is_empty()
    }
}

#[derive(Default)]
struct HistoryTracker {
    data_version: Option<i64>,
    pending: HashMap<SessionId, HistoryChange>,
}

pub struct Store {
    history: Mutex<HistoryTracker>,
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    is_memory: bool,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .field("is_memory", &self.is_memory)
            .finish()
    }
}

impl Store {
    /// Open (or initialize) a file-backed database.
    ///
    /// Existing corrupt or empty database files are rejected with an error and
    /// left on disk; they are never replaced with a fresh empty database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let existed = match std::fs::metadata(&path) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    return Err(StoreError::InvalidData(format!(
                        "database path is a directory: {}",
                        path.display()
                    )));
                }
                if metadata.len() == 0 {
                    return Err(StoreError::InvalidData(format!(
                        "existing database file is empty: {}",
                        path.display()
                    )));
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(StoreError::Io {
                    path: path.clone(),
                    source,
                });
            }
        };

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let mut conn = Connection::open(&path).map_err(|source| StoreError::Sqlite {
            operation: "open database",
            source,
        })?;

        let setup = (|| -> Result<(), StoreError> {
            configure_connection(&conn, false)?;
            migrations::apply_migrations(&mut conn)?;
            Ok(())
        })();

        if let Err(error) = setup {
            drop(conn);
            if !existed {
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(sidecar_path(&path, "-wal"));
                let _ = std::fs::remove_file(sidecar_path(&path, "-shm"));
            }
            return Err(error);
        }

        Ok(Self {
            conn: Mutex::new(conn),
            history: Mutex::default(),
            path: Some(path),
            is_memory: false,
        })
    }

    /// Open an in-memory database for tests and ephemeral use.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory().map_err(|source| StoreError::Sqlite {
            operation: "open in-memory database",
            source,
        })?;
        configure_connection(&conn, true)?;
        migrations::apply_migrations(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            history: Mutex::default(),
            path: None,
            is_memory: true,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn is_in_memory(&self) -> bool {
        self.is_memory
    }

    pub fn schema_version(&self) -> Result<u32, StoreError> {
        let conn = self.lock_conn();
        migrations::current_version(&conn)
    }

    fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- snapshot invalidation ---------------------------------------------

    // Record committed writes before releasing the connection lock. Always
    // lock conn before history, including when draining changes. Keep only a
    // small set of IDs, never message contents or credentials.
    fn mark_history(&self, id: &str, messages: bool, runs: bool) {
        let mut tracker = self.history.lock().unwrap_or_else(|e| e.into_inner());
        if tracker.data_version.is_none() {
            return;
        }
        if tracker.pending.len() >= 32 {
            *tracker = HistoryTracker::default();
            return;
        }
        let change = tracker.pending.entry(id.to_owned()).or_default();
        change.messages |= messages;
        change.runs |= runs;
    }

    fn reset_history_tracker(&self) {
        *self.history.lock().unwrap_or_else(|e| e.into_inner()) = HistoryTracker::default();
    }

    /// Single consumer per Store. None requires a full reload (first use,
    /// bulk writes, clear, recovery, or a commit by another connection).
    /// SQLite data_version only detects *other* connections, so local changes
    /// are tracked above. Queue lengths and live buffers are read separately.
    pub fn take_history_changes(
        &self,
    ) -> Result<Option<HashMap<SessionId, HistoryChange>>, StoreError> {
        let conn = self.lock_conn();
        let version: i64 = conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .map_err(|e| db_err("read history data version", e))?;
        let mut tracker = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let changes = std::mem::take(&mut tracker.pending);
        Ok((tracker.data_version.replace(version) == Some(version)).then_some(changes))
    }

    // ---- app state ----------------------------------------------------------

    pub fn get_app_state(&self, key: &str) -> Result<Option<String>, StoreError> {
        let conn = self.lock_conn();
        read_app_state(&conn, key)
    }

    pub fn set_app_state(&self, key: &str, value: Option<&str>) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        write_app_state(&conn, key, value)
    }

    pub fn get_active_session_id(&self) -> Result<Option<SessionId>, StoreError> {
        let conn = self.lock_conn();
        read_app_state(&conn, ACTIVE_SESSION_KEY)
    }

    pub fn set_active_session_id(&self, session_id: Option<&str>) -> Result<(), StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin active session transaction", source))?;
        set_active_session_in(&tx, session_id)?;
        tx.commit()
            .map_err(|source| db_err("commit active session", source))
    }

    // ---- sessions -----------------------------------------------------------

    pub fn create_session(&self, title: &str) -> Result<SessionInfo, StoreError> {
        let session = SessionInfo::new(title, Utc::now());
        self.insert_session(&session)?;
        Ok(session)
    }

    pub fn insert_session(&self, session: &SessionInfo) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO sessions(id, title, scroll_anchor, created_at, updated_at, workspace_root)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &session.id,
                &session.title,
                session.scroll_anchor.as_deref(),
                format_ts(session.created_at),
                format_ts(session.updated_at),
                session
                    .workspace_root
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
            ],
        )
        .map_err(|source| db_err("insert session", source))?;
        self.mark_history(&session.id, false, false);
        Ok(())
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionInfo>, StoreError> {
        let conn = self.lock_conn();
        let raw = conn
            .query_row(
                "SELECT id, title, scroll_anchor, created_at, updated_at, workspace_root
                 FROM sessions WHERE id = ?1",
                [session_id],
                read_session_raw,
            )
            .optional()
            .map_err(|source| db_err("read session", source))?;
        raw.map(parse_session_raw).transpose()
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>, StoreError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, title, scroll_anchor, created_at, updated_at, workspace_root
                 FROM sessions ORDER BY updated_at DESC, id DESC",
            )
            .map_err(|source| db_err("prepare list sessions", source))?;
        let rows = stmt
            .query_map([], read_session_raw)
            .map_err(|source| db_err("query sessions", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect sessions", source))?;
        rows.into_iter().map(parse_session_raw).collect()
    }

    /// Rename a session (used to derive a readable title from the first user
    /// message). Does not alter timestamps by itself.
    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        let changed = conn
            .execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![title, session_id],
            )
            .map_err(|source| db_err("update session title", source))?;
        if changed == 0 {
            return Err(StoreError::SessionNotFound(session_id.to_string()));
        }
        self.mark_history(session_id, false, false);
        Ok(())
    }

    /// Persist the per-session workspace root (`None` restores the default).
    pub fn update_session_workspace(
        &self,
        session_id: &str,
        workspace_root: Option<&Path>,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        let value = workspace_root.map(|path| path.to_string_lossy().into_owned());
        let changed = conn
            .execute(
                "UPDATE sessions SET workspace_root = ?1 WHERE id = ?2",
                params![value, session_id],
            )
            .map_err(|source| db_err("update session workspace", source))?;
        if changed == 0 {
            return Err(StoreError::SessionNotFound(session_id.to_string()));
        }
        self.mark_history(session_id, false, false);
        Ok(())
    }

    pub fn set_scroll_anchor(
        &self,
        session_id: &str,
        scroll_anchor: Option<&str>,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        let changed = conn
            .execute(
                "UPDATE sessions SET scroll_anchor = ?1 WHERE id = ?2",
                params![scroll_anchor, session_id],
            )
            .map_err(|source| db_err("update scroll anchor", source))?;
        if changed == 0 {
            return Err(StoreError::SessionNotFound(session_id.to_string()));
        }
        Ok(())
    }

    // ---- drafts and atomic session switching --------------------------------

    pub fn save_draft(&self, session_id: &str, content: &str) -> Result<Draft, StoreError> {
        self.save_draft_with_attachments(session_id, content, &[], 0)
    }

    /// Atomically save draft text, image attachments, and the composer's next
    /// image ordinal.
    pub fn save_draft_with_attachments(
        &self,
        session_id: &str,
        content: &str,
        attachments: &[ImageAttachment],
        next_number: u32,
    ) -> Result<Draft, StoreError> {
        let now = Utc::now();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin save draft transaction", source))?;
        ensure_session_exists(&tx, session_id)?;
        upsert_draft(&tx, session_id, content, next_number, now)?;
        replace_draft_attachments(&tx, session_id, attachments)?;
        touch_session(&tx, session_id, now)?;
        tx.commit()
            .map_err(|source| db_err("commit save draft", source))?;
        self.mark_history(session_id, false, false);
        Ok(Draft {
            session_id: session_id.to_string(),
            content: content.to_string(),
            updated_at: now,
            attachments: attachments.to_vec(),
            next_number,
        })
    }

    pub fn get_draft(&self, session_id: &str) -> Result<Option<Draft>, StoreError> {
        let conn = self.lock_conn();
        let raw = conn
            .query_row(
                "SELECT session_id, content, updated_at, next_number
                 FROM drafts WHERE session_id = ?1",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|source| db_err("read draft", source))?;
        let Some((session_id, content, updated_at, next_number)) = raw else {
            return Ok(None);
        };
        let next_number = u32::try_from(next_number).map_err(|_| StoreError::CorruptRow {
            table: "drafts",
            detail: format!("invalid next_number {next_number}"),
        })?;
        let attachments = load_draft_attachments(&conn, &session_id)?;
        Ok(Some(Draft {
            session_id,
            content,
            updated_at: parse_ts(&updated_at, "drafts", "updated_at")?,
            attachments,
            next_number,
        }))
    }

    pub fn delete_draft(&self, session_id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn();
        let deleted = conn
            .execute("DELETE FROM drafts WHERE session_id = ?1", [session_id])
            .map_err(|source| db_err("delete draft", source))?;
        if deleted > 0 {
            self.mark_history(session_id, false, false);
        }
        Ok(deleted > 0)
    }

    /// Bulk-check which sessions have a draft with non-whitespace content.
    ///
    /// Runs a single query per batch of session ids instead of one `get_draft`
    /// call per session. Whitespace is evaluated with Rust's `str::trim` in
    /// the caller-facing semantics, so tabs, newlines and Unicode whitespace
    /// are treated as blank just like the single-session lookup path. Sessions
    /// without a draft row are omitted from the map.
    pub fn draft_presence(
        &self,
        session_ids: &[SessionId],
    ) -> Result<HashMap<SessionId, bool>, StoreError> {
        let mut presence = HashMap::new();
        if session_ids.is_empty() {
            return Ok(presence);
        }
        let conn = self.lock_conn();
        for chunk in session_ids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT d.session_id, d.content,
                        EXISTS(SELECT 1 FROM draft_attachments da
                               WHERE da.session_id = d.session_id)
                 FROM drafts d WHERE d.session_id IN ({placeholders})"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|source| db_err("prepare draft presence", source))?;
            let rows = stmt
                .query_map(
                    rusqlite::params_from_iter(chunk.iter().map(String::as_str)),
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, bool>(2)?,
                        ))
                    },
                )
                .map_err(|source| db_err("query draft presence", source))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|source| db_err("collect draft presence", source))?;
            for (session_id, content, has_attachments) in rows {
                presence.insert(session_id, !content.trim().is_empty() || has_attachments);
            }
        }
        Ok(presence)
    }

    /// Atomically save the outgoing session's draft (when supplied) and switch
    /// `active_session_id` to `to_session_id`.
    ///
    /// Every step runs in one immediate transaction: if either session is
    /// missing or a write fails, the draft save and active-session switch are
    /// both rolled back.
    pub fn switch_active_session(
        &self,
        to_session_id: &str,
        outgoing_draft: Option<(&str, &str)>,
    ) -> Result<(), StoreError> {
        let now = Utc::now();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin switch session transaction", source))?;
        ensure_session_exists(&tx, to_session_id)?;
        if let Some((from_session_id, content)) = outgoing_draft {
            ensure_session_exists(&tx, from_session_id)?;
            upsert_draft(&tx, from_session_id, content, 0, now)?;
            replace_draft_attachments(&tx, from_session_id, &[])?;
            touch_session(&tx, from_session_id, now)?;
        }
        set_active_session_in(&tx, Some(to_session_id))?;
        tx.commit()
            .map_err(|source| db_err("commit switch session", source))?;
        if let Some((id, _)) = outgoing_draft {
            self.mark_history(id, false, false);
        }
        Ok(())
    }

    // ---- messages -----------------------------------------------------------

    /// Insert a message without touching any draft (used for assistant, tool,
    /// and system messages).
    pub fn append_message(&self, message: &ChatMessage) -> Result<u64, StoreError> {
        self.insert_message(message, false)
    }

    /// Insert a user-submitted message and clear that session's draft in the
    /// same transaction.
    pub fn commit_message(&self, message: &ChatMessage) -> Result<u64, StoreError> {
        self.insert_message(message, true)
    }

    fn insert_message(&self, message: &ChatMessage, clear_draft: bool) -> Result<u64, StoreError> {
        let sources_json = serde_json::to_string(&message.sources).map_err(|source| {
            StoreError::InvalidData(format!("failed to encode message sources: {source}"))
        })?;
        let provider_metadata_json = message
            .provider_metadata
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|source| {
                StoreError::InvalidData(format!("failed to encode provider metadata: {source}"))
            })?;
        let format_version = i64::from(message.format_version);

        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin message transaction", source))?;
        ensure_session_exists(&tx, &message.session_id)?;
        let next_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
                [&message.session_id],
                |row| row.get(0),
            )
            .map_err(|source| db_err("allocate message seq", source))?;
        tx.execute(
            "INSERT INTO messages(
                id, session_id, seq, role, content, sources_json,
                format_version, provider_metadata_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                &message.id,
                &message.session_id,
                next_seq,
                role_to_str(message.role),
                &message.content,
                &sources_json,
                format_version,
                provider_metadata_json.as_deref(),
                format_ts(message.created_at)
            ],
        )
        .map_err(|source| db_err("insert message", source))?;
        insert_message_attachments(&tx, &message.id, &message.attachments)?;
        if clear_draft {
            tx.execute(
                "DELETE FROM drafts WHERE session_id = ?1",
                [&message.session_id],
            )
            .map_err(|source| db_err("clear draft with message", source))?;
        }
        touch_session(&tx, &message.session_id, message.created_at)?;
        tx.commit()
            .map_err(|source| db_err("commit message", source))?;
        self.mark_history(&message.session_id, true, false);
        u64::try_from(next_seq).map_err(|_| StoreError::CorruptRow {
            table: "messages",
            detail: format!("invalid allocated seq {next_seq}"),
        })
    }

    /// Update the content and sources of an existing message (used to
    /// checkpoint streaming assistant output). Returns `NotFound` if missing.
    pub fn update_message(
        &self,
        message_id: &str,
        content: &str,
        sources: &[SourceLink],
    ) -> Result<(), StoreError> {
        let sources_json = serde_json::to_string(sources).map_err(|source| {
            StoreError::InvalidData(format!("failed to encode message sources: {source}"))
        })?;
        let conn = self.lock_conn();
        let session_id: String = conn
            .query_one(
                "UPDATE messages SET content = ?1, sources_json = ?2 WHERE id = ?3 RETURNING session_id",
                params![content, &sources_json, message_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| db_err("update message", source))?
            .ok_or_else(|| StoreError::NotFound(format!("message {message_id}")))?;
        self.mark_history(&session_id, true, false);
        Ok(())
    }

    pub fn list_messages(&self, session_id: &str) -> Result<Vec<ChatMessage>, StoreError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, role, content, sources_json,
                        format_version, provider_metadata_json, created_at
                 FROM messages WHERE session_id = ?1 ORDER BY seq ASC",
            )
            .map_err(|source| db_err("prepare list messages", source))?;
        let rows = stmt
            .query_map([session_id], read_message_raw)
            .map_err(|source| db_err("query messages", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect messages", source))?;
        let attachments = load_message_attachments(&conn, session_id)?;
        rows.into_iter()
            .map(|raw| {
                let mut message = parse_message_raw(raw)?;
                message.attachments = attachments.get(&message.id).cloned().unwrap_or_default();
                Ok(message)
            })
            .collect()
    }

    /// Atomically truncate the session history at `assistant_message_id`.
    ///
    /// The target assistant message and every later message (trailing turns,
    /// failure notices, ...) are deleted, while the nearest preceding user
    /// prompt is kept as the anchor for a fresh generation. Runs tied to the
    /// deleted turns are removed in the same transaction so residual failure
    /// state cannot outlive the truncated history, and the session's
    /// `updated_at` is refreshed.
    ///
    /// Validation errors (`SessionNotFound`, `InvalidData` for a missing or
    /// non-assistant target, or an assistant message without a preceding user
    /// message) leave the database completely untouched.
    pub fn truncate_for_regenerate(
        &self,
        session_id: &str,
        assistant_message_id: &str,
    ) -> Result<TruncateForRegenerate, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin regenerate truncate transaction", source))?;
        ensure_session_exists(&tx, session_id)?;

        let rows: Vec<(i64, MessageRaw)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, id, session_id, role, content, sources_json,
                            format_version, provider_metadata_json, created_at
                     FROM messages WHERE session_id = ?1 ORDER BY seq ASC",
                )
                .map_err(|source| db_err("prepare regenerate messages", source))?;
            let mapped = stmt
                .query_map([session_id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        MessageRaw {
                            id: row.get(1)?,
                            session_id: row.get(2)?,
                            role: row.get(3)?,
                            content: row.get(4)?,
                            sources_json: row.get(5)?,
                            format_version: row.get(6)?,
                            provider_metadata_json: row.get(7)?,
                            created_at: row.get(8)?,
                        },
                    ))
                })
                .map_err(|source| db_err("query regenerate messages", source))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|source| db_err("collect regenerate messages", source))?
        };

        let attachments = load_message_attachments(&tx, session_id)?;
        let mut messages: Vec<(i64, ChatMessage)> = Vec::with_capacity(rows.len());
        for (seq, raw) in rows {
            let mut message = parse_message_raw(raw)?;
            message.attachments = attachments.get(&message.id).cloned().unwrap_or_default();
            messages.push((seq, message));
        }

        let (assistant_index, assistant_seq) = messages
            .iter()
            .enumerate()
            .find(|(_, (_, message))| message.id == assistant_message_id)
            .map(|(index, (seq, _))| (index, *seq))
            .ok_or_else(|| {
                StoreError::InvalidData(format!(
                    "message {assistant_message_id} not found in session {session_id}"
                ))
            })?;

        let (_, assistant_message) = &messages[assistant_index];
        if assistant_message.role != MessageRole::Assistant {
            return Err(StoreError::InvalidData(format!(
                "message {assistant_message_id} is not an assistant message"
            )));
        }

        let target_user_index = messages[..assistant_index]
            .iter()
            .rposition(|(_, message)| message.role == MessageRole::User)
            .ok_or_else(|| {
                StoreError::InvalidData(format!(
                    "assistant message {assistant_message_id} has no preceding user message"
                ))
            })?;

        // Runs tied to the deleted turns are cleaned up with the messages.
        let mut run_ids = BTreeSet::new();
        for (_, message) in &messages[assistant_index..] {
            if let Some(run_id) = message
                .provider_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("run_id"))
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
            {
                run_ids.insert(run_id.to_string());
            } else if message.role == MessageRole::Assistant
                && let Some(run_id) = message.id.strip_prefix("assistant-")
                && !run_id.is_empty()
            {
                run_ids.insert(run_id.to_string());
            }
        }

        let deleted = tx
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND seq >= ?2",
                params![session_id, assistant_seq],
            )
            .map_err(|source| db_err("delete regenerated messages", source))?;
        let deleted_count = u64::try_from(deleted).map_err(|_| StoreError::CorruptRow {
            table: "messages",
            detail: format!("negative deleted message count {deleted}"),
        })?;

        for run_id in &run_ids {
            tx.execute(
                "DELETE FROM runs WHERE session_id = ?1 AND id = ?2",
                params![session_id, run_id],
            )
            .map_err(|source| db_err("delete truncated run", source))?;
        }

        touch_session(&tx, session_id, Utc::now())?;
        tx.commit()
            .map_err(|source| db_err("commit regenerate truncate", source))?;
        self.mark_history(session_id, true, true);

        let remaining_messages: Vec<ChatMessage> = messages[..assistant_index]
            .iter()
            .map(|(_, message)| message)
            .cloned()
            .collect();
        let target_user_message = messages[target_user_index].1.clone();
        Ok(TruncateForRegenerate {
            target_user_message,
            remaining_messages,
            deleted_count,
        })
    }

    /// Atomically revise a user message in place, replace its attachments and
    /// delete every later message and its associated runs in the same
    /// transaction.
    ///
    /// Validation errors (`SessionNotFound`, `InvalidData` for a missing or
    /// non-user target) leave the database completely untouched.
    pub fn edit_user_message_and_truncate(
        &self,
        session_id: &str,
        user_message_id: &str,
        new_content: &str,
        updated_attachments: &[ImageAttachment],
    ) -> Result<EditUserMessageResult, StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin edit user message transaction", source))?;
        ensure_session_exists(&tx, session_id)?;

        let rows: Vec<(i64, MessageRaw)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, id, session_id, role, content, sources_json,
                            format_version, provider_metadata_json, created_at
                     FROM messages WHERE session_id = ?1 ORDER BY seq ASC",
                )
                .map_err(|source| db_err("prepare edit messages", source))?;
            let mapped = stmt
                .query_map([session_id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        MessageRaw {
                            id: row.get(1)?,
                            session_id: row.get(2)?,
                            role: row.get(3)?,
                            content: row.get(4)?,
                            sources_json: row.get(5)?,
                            format_version: row.get(6)?,
                            provider_metadata_json: row.get(7)?,
                            created_at: row.get(8)?,
                        },
                    ))
                })
                .map_err(|source| db_err("query edit messages", source))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|source| db_err("collect edit messages", source))?
        };

        let attachments = load_message_attachments(&tx, session_id)?;
        let mut messages: Vec<(i64, ChatMessage)> = Vec::with_capacity(rows.len());
        for (seq, raw) in rows {
            let mut message = parse_message_raw(raw)?;
            message.attachments = attachments.get(&message.id).cloned().unwrap_or_default();
            messages.push((seq, message));
        }

        let (user_index, user_seq) = messages
            .iter()
            .enumerate()
            .find(|(_, (_, message))| message.id == user_message_id)
            .map(|(index, (seq, _))| (index, *seq))
            .ok_or_else(|| {
                StoreError::InvalidData(format!(
                    "message {user_message_id} not found in session {session_id}"
                ))
            })?;
        if messages[user_index].1.role != MessageRole::User {
            return Err(StoreError::InvalidData(format!(
                "message {user_message_id} is not a user message"
            )));
        }

        let previous_content = messages[user_index].1.content.clone();

        let mut run_ids = BTreeSet::new();
        for (_, message) in &messages[user_index + 1..] {
            if let Some(run_id) = message
                .provider_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("run_id"))
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
            {
                run_ids.insert(run_id.to_string());
            } else if message.role == MessageRole::Assistant
                && let Some(run_id) = message.id.strip_prefix("assistant-")
                && !run_id.is_empty()
            {
                run_ids.insert(run_id.to_string());
            }
        }

        tx.execute(
            "UPDATE messages SET content = ?1 WHERE session_id = ?2 AND id = ?3",
            params![new_content, session_id, user_message_id],
        )
        .map_err(|source| db_err("update user message content", source))?;
        tx.execute(
            "DELETE FROM message_attachments WHERE message_id = ?1",
            [user_message_id],
        )
        .map_err(|source| db_err("clear user message attachments", source))?;
        insert_message_attachments(&tx, user_message_id, updated_attachments)?;

        let deleted = tx
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND seq > ?2",
                params![session_id, user_seq],
            )
            .map_err(|source| db_err("delete trailing messages after user edit", source))?;
        let deleted_count = u64::try_from(deleted).map_err(|_| StoreError::CorruptRow {
            table: "messages",
            detail: format!("negative deleted message count {deleted}"),
        })?;

        for run_id in &run_ids {
            tx.execute(
                "DELETE FROM runs WHERE session_id = ?1 AND id = ?2",
                params![session_id, run_id],
            )
            .map_err(|source| db_err("delete edited trailing run", source))?;
        }

        touch_session(&tx, session_id, Utc::now())?;
        tx.commit()
            .map_err(|source| db_err("commit edit user message", source))?;
        self.mark_history(session_id, true, true);

        let mut target_user_message = messages[user_index].1.clone();
        target_user_message.content = new_content.to_string();
        target_user_message.attachments = updated_attachments.to_vec();
        let mut remaining_messages: Vec<ChatMessage> = messages[..user_index]
            .iter()
            .map(|(_, message)| message)
            .cloned()
            .collect();
        remaining_messages.push(target_user_message.clone());

        Ok(EditUserMessageResult {
            target_user_message,
            remaining_messages,
            deleted_count,
            previous_content,
        })
    }

    // ---- runs ---------------------------------------------------------------

    pub fn upsert_run(&self, run: &RunState) -> Result<(), StoreError> {
        let last_seq = i64::try_from(run.last_seq).map_err(|_| {
            StoreError::InvalidData(format!("run last_seq overflows i64: {}", run.last_seq))
        })?;
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin run transaction", source))?;
        ensure_session_exists(&tx, &run.session_id)?;
        let owner: String = tx.query_one(
            "INSERT INTO runs(id, session_id, status, last_seq, error_message, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                last_seq = excluded.last_seq,
                error_message = excluded.error_message,
                updated_at = excluded.updated_at RETURNING session_id",
            params![
                &run.id,
                &run.session_id,
                run_status_to_str(run.status),
                last_seq,
                run.error_message.as_deref(),
                format_ts(run.created_at),
                format_ts(run.updated_at)
            ],
            |row| row.get(0),
        )
        .map_err(|source| db_err("upsert run", source))?;
        touch_session(&tx, &run.session_id, run.updated_at)?;
        tx.commit().map_err(|source| db_err("commit run", source))?;
        self.mark_history(&owner, false, true);
        if owner != run.session_id {
            self.mark_history(&run.session_id, false, false);
        }
        Ok(())
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<RunState>, StoreError> {
        let conn = self.lock_conn();
        let raw = conn
            .query_row(
                "SELECT id, session_id, status, last_seq, error_message, created_at, updated_at
                 FROM runs WHERE id = ?1",
                [run_id],
                read_run_raw,
            )
            .optional()
            .map_err(|source| db_err("read run", source))?;
        raw.map(parse_run_raw).transpose()
    }

    pub fn list_runs(&self, session_id: &str) -> Result<Vec<RunState>, StoreError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, status, last_seq, error_message, created_at, updated_at
                 FROM runs WHERE session_id = ?1 ORDER BY created_at ASC, id ASC",
            )
            .map_err(|source| db_err("prepare list runs", source))?;
        let rows = stmt
            .query_map([session_id], read_run_raw)
            .map_err(|source| db_err("query runs", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect runs", source))?;
        rows.into_iter().map(parse_run_raw).collect()
    }

    // ---- queue persistence --------------------------------------------------

    pub fn insert_queued_message(
        &self,
        message: &QueuedMessage,
        paused: bool,
    ) -> Result<(), StoreError> {
        let position = i64::try_from(message.position).map_err(|_| {
            StoreError::InvalidData(format!(
                "queue position overflows i64: {}",
                message.position
            ))
        })?;
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin enqueue transaction", source))?;
        ensure_session_exists(&tx, &message.session_id)?;
        tx.execute(
            "INSERT INTO queued_messages(id, session_id, position, content, paused, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &message.id,
                &message.session_id,
                position,
                &message.content,
                i64::from(paused),
                format_ts(message.created_at)
            ],
        )
        .map_err(|source| db_err("insert queued message", source))?;
        tx.commit()
            .map_err(|source| db_err("commit enqueue", source))
    }

    /// Restore non-empty and explicitly paused queues in two scans. A saved
    /// app_state value overrides legacy per-row flags just like queue_is_paused.
    /// Sessions missing from the result start with an empty active queue.
    pub fn load_queues(
        &self,
    ) -> Result<HashMap<SessionId, (QueueState, Vec<QueuedMessage>)>, StoreError> {
        let conn = self.lock_conn();
        let mut queues = HashMap::new();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, position, content, created_at, paused = 1
             FROM queued_messages ORDER BY session_id, position",
            )
            .map_err(|e| db_err("prepare startup queues", e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((read_queued_raw(row)?, row.get::<_, bool>(5)?))
            })
            .map_err(|e| db_err("query startup queues", e))?;
        for row in rows {
            let (raw, paused) = row.map_err(|e| db_err("collect startup queues", e))?;
            let item = parse_queued_raw(raw)?;
            let (state, items) = queues
                .entry(item.session_id.clone())
                .or_insert_with(|| (QueueState::Active, Vec::new()));
            if paused {
                *state = QueueState::Paused;
            }
            items.push(item);
        }
        let mut flags = conn
            .prepare("SELECT key, value FROM app_state WHERE key GLOB ?1")
            .map_err(|e| db_err("prepare startup queue flags", e))?;
        let rows = flags
            .query_map([format!("{QUEUE_PAUSED_KEY_PREFIX}*")], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| db_err("query startup queue flags", e))?;
        for row in rows {
            let (key, value) = row.map_err(|e| db_err("collect startup queue flags", e))?;
            let Some(id) = key.strip_prefix(QUEUE_PAUSED_KEY_PREFIX) else {
                continue;
            };
            if value == "true" || value == "1" {
                queues
                    .entry(id.to_owned())
                    .or_insert_with(|| (QueueState::Paused, Vec::new()))
                    .0 = QueueState::Paused;
            } else if let Some((state, _)) = queues.get_mut(id) {
                *state = QueueState::Active;
            }
        }
        Ok(queues)
    }

    pub fn list_queued_messages(&self, session_id: &str) -> Result<Vec<QueuedMessage>, StoreError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, position, content, created_at
                 FROM queued_messages WHERE session_id = ?1 ORDER BY position ASC",
            )
            .map_err(|source| db_err("prepare list queued messages", source))?;
        let rows = stmt
            .query_map([session_id], read_queued_raw)
            .map_err(|source| db_err("query queued messages", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect queued messages", source))?;
        rows.into_iter().map(parse_queued_raw).collect()
    }

    pub fn update_queued_message_content(
        &self,
        message_id: &str,
        content: &str,
    ) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        let changed = conn
            .execute(
                "UPDATE queued_messages SET content = ?1 WHERE id = ?2",
                params![content, message_id],
            )
            .map_err(|source| db_err("update queued message", source))?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("queued message {message_id}")));
        }
        Ok(())
    }

    pub fn delete_queued_message(&self, message_id: &str) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        let changed = conn
            .execute("DELETE FROM queued_messages WHERE id = ?1", [message_id])
            .map_err(|source| db_err("delete queued message", source))?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("queued message {message_id}")));
        }
        Ok(())
    }

    /// Persist the paused/active state of one session's queue.
    pub fn set_queue_paused(&self, session_id: &str, paused: bool) -> Result<(), StoreError> {
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin queue state transaction", source))?;
        ensure_session_exists(&tx, session_id)?;
        let key = queue_paused_key(session_id);
        write_app_state(&tx, &key, Some(if paused { "true" } else { "false" }))?;
        tx.execute(
            "UPDATE queued_messages SET paused = ?1 WHERE session_id = ?2",
            params![i64::from(paused), session_id],
        )
        .map_err(|source| db_err("update queued message paused flags", source))?;
        tx.commit()
            .map_err(|source| db_err("commit queue state", source))
    }

    pub fn queue_is_paused(&self, session_id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn();
        if let Some(value) = read_app_state(&conn, &queue_paused_key(session_id))? {
            return Ok(value == "true" || value == "1");
        }
        let any_paused: i64 = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM queued_messages WHERE session_id = ?1 AND paused = 1
                 )",
                [session_id],
                |row| row.get(0),
            )
            .map_err(|source| db_err("read queued message paused flags", source))?;
        Ok(any_paused != 0)
    }

    // ---- tool calls ---------------------------------------------------------

    pub fn upsert_tool_call(&self, record: &ToolCallRecord) -> Result<(), StoreError> {
        let policy_decision = record
            .policy_decision
            .as_ref()
            .map(policy_to_json)
            .transpose()?;
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin tool call transaction", source))?;
        ensure_session_exists(&tx, &record.session_id)?;
        let run_session: Option<String> = tx
            .query_row(
                "SELECT session_id FROM runs WHERE id = ?1",
                [&record.run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| db_err("check tool call run", source))?;
        match run_session {
            Some(session_id) if session_id == record.session_id => {}
            Some(_) => {
                return Err(StoreError::InvalidData(format!(
                    "tool call {} references run {} from another session",
                    record.tool_call_id, record.run_id
                )));
            }
            None => {
                return Err(StoreError::InvalidData(format!(
                    "tool call {} references unknown run {}",
                    record.tool_call_id, record.run_id
                )));
            }
        }
        tx.execute(
            "INSERT INTO tool_calls(
                tool_call_id, run_id, session_id, server_name, tool_name,
                redacted_args, policy_decision, phase, verifiable, summary,
                error, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(tool_call_id) DO UPDATE SET
                run_id = excluded.run_id,
                session_id = excluded.session_id,
                server_name = excluded.server_name,
                tool_name = excluded.tool_name,
                redacted_args = excluded.redacted_args,
                policy_decision = excluded.policy_decision,
                phase = excluded.phase,
                verifiable = excluded.verifiable,
                summary = excluded.summary,
                error = excluded.error,
                updated_at = excluded.updated_at",
            params![
                &record.tool_call_id,
                &record.run_id,
                &record.session_id,
                &record.server_name,
                &record.tool_name,
                &record.redacted_args,
                policy_decision.as_deref(),
                tool_phase_to_str(record.phase),
                i64::from(record.verifiable),
                record.summary.as_deref(),
                record.error.as_deref(),
                format_ts(record.created_at),
                format_ts(record.updated_at)
            ],
        )
        .map_err(|source| db_err("upsert tool call", source))?;
        touch_session(&tx, &record.session_id, record.updated_at)?;
        tx.commit()
            .map_err(|source| db_err("commit tool call", source))?;
        self.mark_history(&record.session_id, false, false);
        Ok(())
    }

    pub fn get_tool_call(&self, tool_call_id: &str) -> Result<Option<ToolCallRecord>, StoreError> {
        let conn = self.lock_conn();
        let raw = conn
            .query_row(
                "SELECT tool_call_id, run_id, session_id, server_name, tool_name,
                        redacted_args, policy_decision, phase, verifiable, summary,
                        error, created_at, updated_at
                 FROM tool_calls WHERE tool_call_id = ?1",
                [tool_call_id],
                read_tool_call_raw,
            )
            .optional()
            .map_err(|source| db_err("read tool call", source))?;
        raw.map(parse_tool_call_raw).transpose()
    }

    pub fn list_tool_calls_for_run(&self, run_id: &str) -> Result<Vec<ToolCallRecord>, StoreError> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT tool_call_id, run_id, session_id, server_name, tool_name,
                        redacted_args, policy_decision, phase, verifiable, summary,
                        error, created_at, updated_at
                 FROM tool_calls WHERE run_id = ?1 ORDER BY created_at ASC, tool_call_id ASC",
            )
            .map_err(|source| db_err("prepare list tool calls", source))?;
        let rows = stmt
            .query_map([run_id], read_tool_call_raw)
            .map_err(|source| db_err("query tool calls", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect tool calls", source))?;
        rows.into_iter().map(parse_tool_call_raw).collect()
    }

    // ---- history search -----------------------------------------------------

    /// Same projection as an empty search, restricted to the changed IDs.
    /// An empty slice selects all sessions.
    pub fn history_hits(&self, ids: &[SessionId]) -> Result<Vec<SessionSearchHit>, StoreError> {
        let conn = self.lock_conn();
        let filter = if ids.is_empty() {
            String::new()
        } else {
            format!(
                "WHERE s.id IN ({})",
                std::iter::repeat_n("?", ids.len())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        };
        let sql = format!(
            "SELECT s.id, s.title, s.scroll_anchor, s.created_at, s.updated_at, s.workspace_root,
                        (SELECT m.content FROM messages m
                          WHERE m.session_id = s.id ORDER BY m.seq DESC LIMIT 1),
                        (SELECT r.status FROM runs r
                          WHERE r.session_id = s.id
                          ORDER BY r.created_at DESC, r.id DESC LIMIT 1)
                     FROM sessions s {filter}
                     ORDER BY s.updated_at DESC, s.id DESC",
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|source| db_err("prepare list sessions search", source))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(ids), |row| {
                Ok((
                    read_session_raw(row)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .map_err(|source| db_err("query history search", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect history search", source))?;
        rows.into_iter()
            .map(|(session, snippet, latest_status)| {
                Ok(SessionSearchHit {
                    session: parse_session_raw(session)?,
                    matched_title: false,
                    matched_messages: 0,
                    snippet,
                    latest_run_status: parse_optional_run_status(latest_status)?,
                })
            })
            .collect()
    }

    /// Local history search ordered by most recent activity.
    ///
    /// An empty query lists all sessions by recent activity. A non-empty query
    /// matches the title and message bodies with a literal substring (SQL
    /// `LIKE` wildcards in the query are escaped).
    pub fn search_sessions(&self, query: &str) -> Result<Vec<SessionSearchHit>, StoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.history_hits(&[]);
        }
        let conn = self.lock_conn();
        let pattern = format!("%{}%", escape_like(trimmed));
        let mut stmt = conn
            .prepare(
                r#"
                SELECT s.id, s.title, s.scroll_anchor, s.created_at, s.updated_at, s.workspace_root,
                       CASE WHEN s.title LIKE ?1 ESCAPE '\' THEN 1 ELSE 0 END,
                       (SELECT COUNT(*) FROM messages m
                         WHERE m.session_id = s.id
                           AND m.content LIKE ?1 ESCAPE '\'),
                       (SELECT m.content FROM messages m
                         WHERE m.session_id = s.id
                           AND m.content LIKE ?1 ESCAPE '\'
                         ORDER BY m.seq DESC LIMIT 1),
                       (SELECT r.status FROM runs r
                         WHERE r.session_id = s.id
                         ORDER BY r.created_at DESC, r.id DESC LIMIT 1)
                FROM sessions s
                WHERE s.title LIKE ?1 ESCAPE '\'
                   OR EXISTS (
                       SELECT 1 FROM messages m
                        WHERE m.session_id = s.id
                          AND m.content LIKE ?1 ESCAPE '\'
                   )
                ORDER BY s.updated_at DESC, s.id DESC
                "#,
            )
            .map_err(|source| db_err("prepare history search", source))?;
        let rows = stmt
            .query_map([&pattern], |row| {
                Ok((
                    read_session_raw(row)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })
            .map_err(|source| db_err("query history search", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect history search", source))?;
        rows.into_iter()
            .map(
                |(session, title_match, message_count, snippet, latest_status)| {
                    let matched_messages =
                        u64::try_from(message_count).map_err(|_| StoreError::CorruptRow {
                            table: "messages",
                            detail: format!("negative message match count {message_count}"),
                        })?;
                    Ok(SessionSearchHit {
                        session: parse_session_raw(session)?,
                        matched_title: title_match != 0,
                        matched_messages,
                        snippet,
                        latest_run_status: parse_optional_run_status(latest_status)?,
                    })
                },
            )
            .collect()
    }

    // ---- crash recovery -----------------------------------------------------

    /// Run startup recovery with the current UTC time.
    pub fn recover_after_crash(&self) -> Result<RecoveryReport, StoreError> {
        self.recover_after_crash_at(Utc::now())
    }

    /// Startup recovery:
    /// - active (`running` / `waiting_approval`) runs become `unverified`;
    /// - `dispatched` tool calls without a receipt become `unknown`;
    /// - queues with recovered work or leftover queued messages are paused;
    /// - no run is replayed or re-dispatched.
    pub fn recover_after_crash_at(&self, now: DateTime<Utc>) -> Result<RecoveryReport, StoreError> {
        let now_text = format_ts(now);
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|source| db_err("begin recovery transaction", source))?;

        let active_runs: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, session_id FROM runs
                     WHERE status IN (?1, ?2) ORDER BY id ASC",
                )
                .map_err(|source| db_err("prepare recovery runs", source))?;
            stmt.query_map(
                params![
                    run_status_to_str(RunStatus::Running),
                    run_status_to_str(RunStatus::WaitingApproval)
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|source| db_err("query recovery runs", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect recovery runs", source))?
        };

        let mut unverified_run_ids = Vec::with_capacity(active_runs.len());
        let mut paused_sessions = BTreeSet::new();
        let unverified_status = run_status_to_str(RunStatus::Unverified);
        for (run_id, session_id) in active_runs {
            tx.execute(
                "UPDATE runs
                 SET status = ?1,
                     error_message = COALESCE(?2, error_message),
                     updated_at = ?3
                 WHERE id = ?4",
                params![
                    unverified_status,
                    Some("interrupted before completion; result unverified"),
                    &now_text,
                    &run_id
                ],
            )
            .map_err(|source| db_err("mark run unverified", source))?;
            unverified_run_ids.push(run_id);
            paused_sessions.insert(session_id);
        }

        let dispatched_calls: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT tool_call_id, session_id FROM tool_calls
                     WHERE phase = ?1 ORDER BY tool_call_id ASC",
                )
                .map_err(|source| db_err("prepare recovery tool calls", source))?;
            stmt.query_map([tool_phase_to_str(ToolPhase::Dispatched)], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|source| db_err("query recovery tool calls", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| db_err("collect recovery tool calls", source))?
        };

        let mut unknown_tool_call_ids = Vec::with_capacity(dispatched_calls.len());
        let unknown_phase = tool_phase_to_str(ToolPhase::Unknown);
        for (tool_call_id, session_id) in dispatched_calls {
            tx.execute(
                "UPDATE tool_calls SET phase = ?1, updated_at = ?2 WHERE tool_call_id = ?3",
                params![unknown_phase, &now_text, &tool_call_id],
            )
            .map_err(|source| db_err("mark tool call unknown", source))?;
            unknown_tool_call_ids.push(tool_call_id);
            paused_sessions.insert(session_id);
        }

        let queued_sessions: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT DISTINCT session_id FROM queued_messages ORDER BY session_id ASC")
                .map_err(|source| db_err("prepare recovery queues", source))?;
            stmt.query_map([], |row| row.get::<_, String>(0))
                .map_err(|source| db_err("query recovery queues", source))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|source| db_err("collect recovery queues", source))?
        };
        paused_sessions.extend(queued_sessions);

        let mut newly_paused_sessions = Vec::new();
        for session_id in &paused_sessions {
            let key = queue_paused_key(session_id);
            let already_paused =
                read_app_state(&tx, &key)?.is_some_and(|value| value == "true" || value == "1");
            write_app_state(&tx, &key, Some("true"))?;
            tx.execute(
                "UPDATE queued_messages SET paused = 1 WHERE session_id = ?1",
                [session_id],
            )
            .map_err(|source| db_err("pause recovered queue rows", source))?;
            if !already_paused {
                newly_paused_sessions.push(session_id.clone());
            }
        }

        tx.commit()
            .map_err(|source| db_err("commit recovery", source))?;
        self.reset_history_tracker();

        Ok(RecoveryReport {
            unverified_run_ids,
            unknown_tool_call_ids,
            paused_sessions: newly_paused_sessions,
        })
    }

    // ---- secure clearing ----------------------------------------------------

    /// Remove all local conversation data and physically compact the database.
    ///
    /// Deletes run inside a transaction with `secure_delete` enabled; the
    /// database is then checkpointed and `VACUUM`ed so freed pages do not keep
    /// plaintext history.
    pub fn clear_history(&self) -> Result<ClearSummary, StoreError> {
        let mut conn = self.lock_conn();
        let summary = {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|source| db_err("begin clear history transaction", source))?;
            let summary = ClearSummary {
                sessions: count_rows(&tx, "sessions")?,
                messages: count_rows(&tx, "messages")?,
                drafts: count_rows(&tx, "drafts")?,
                runs: count_rows(&tx, "runs")?,
                queued_messages: count_rows(&tx, "queued_messages")?,
                tool_calls: count_rows(&tx, "tool_calls")?,
            };
            tx.execute_batch(
                "DELETE FROM tool_calls;
                 DELETE FROM queued_messages;
                 DELETE FROM draft_attachments;
                 DELETE FROM message_attachments;
                 DELETE FROM drafts;
                 DELETE FROM runs;
                 DELETE FROM messages;
                 DELETE FROM sessions;
                 DELETE FROM app_state;",
            )
            .map_err(|source| db_err("delete history rows", source))?;
            tx.commit()
                .map_err(|source| db_err("commit clear history", source))?;
            self.reset_history_tracker();
            summary
        };
        vacuum_locked(&conn, self.is_memory)?;
        Ok(summary)
    }

    /// Compact the database file with `VACUUM`.
    pub fn vacuum(&self) -> Result<(), StoreError> {
        let conn = self.lock_conn();
        vacuum_locked(&conn, self.is_memory)
    }
}

// ---- connection setup -------------------------------------------------------

fn configure_connection(conn: &Connection, is_memory: bool) -> Result<(), StoreError> {
    if !is_memory {
        let mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .map_err(|source| db_err("enable WAL", source))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::InvalidData(format!(
                "SQLite refused WAL journal mode (got {mode})"
            )));
        }
    }
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|source| db_err("set busy timeout", source))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|source| db_err("enable foreign_keys", source))?;
    conn.pragma_update(None, "secure_delete", "ON")
        .map_err(|source| db_err("enable secure_delete", source))?;

    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .map_err(|source| db_err("verify foreign_keys", source))?;
    if foreign_keys != 1 {
        return Err(StoreError::InvalidData(
            "failed to enable foreign_keys pragma".into(),
        ));
    }
    let secure_delete: i64 = conn
        .query_row("PRAGMA secure_delete", [], |row| row.get(0))
        .map_err(|source| db_err("verify secure_delete", source))?;
    if secure_delete != 1 {
        return Err(StoreError::InvalidData(
            "failed to enable secure_delete pragma".into(),
        ));
    }
    Ok(())
}

fn vacuum_locked(conn: &Connection, is_memory: bool) -> Result<(), StoreError> {
    if !is_memory {
        checkpoint_wal(conn)?;
    }
    conn.execute_batch("VACUUM")
        .map_err(|source| db_err("vacuum database", source))?;
    if !is_memory {
        checkpoint_wal(conn)?;
    }
    Ok(())
}

fn checkpoint_wal(conn: &Connection) -> Result<(), StoreError> {
    let _: (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|source| db_err("checkpoint WAL", source))?;
    Ok(())
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn db_err(operation: &'static str, source: rusqlite::Error) -> StoreError {
    StoreError::Sqlite { operation, source }
}

// ---- shared query helpers ---------------------------------------------------

fn format_ts(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(value: &str, table: &'static str, column: &str) -> Result<DateTime<Utc>, StoreError> {
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .map_err(|error| StoreError::CorruptRow {
            table,
            detail: format!("invalid timestamp in {column}: {error}"),
        })
}

fn read_app_state(conn: &Connection, key: &str) -> Result<Option<String>, StoreError> {
    conn.query_row("SELECT value FROM app_state WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .optional()
    .map_err(|source| db_err("read app state", source))
}

fn write_app_state(conn: &Connection, key: &str, value: Option<&str>) -> Result<(), StoreError> {
    match value {
        Some(value) => conn
            .execute(
                "INSERT INTO app_state(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|source| db_err("write app state", source))?,
        None => conn
            .execute("DELETE FROM app_state WHERE key = ?1", [key])
            .map_err(|source| db_err("delete app state", source))?,
    };
    Ok(())
}

fn ensure_session_exists(conn: &Connection, session_id: &str) -> Result<(), StoreError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sessions WHERE id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| db_err("check session exists", source))?;
    if found.is_some() {
        Ok(())
    } else {
        Err(StoreError::SessionNotFound(session_id.to_string()))
    }
}

fn set_active_session_in(conn: &Connection, session_id: Option<&str>) -> Result<(), StoreError> {
    match session_id {
        Some(session_id) => {
            ensure_session_exists(conn, session_id)?;
            write_app_state(conn, ACTIVE_SESSION_KEY, Some(session_id))
        }
        None => write_app_state(conn, ACTIVE_SESSION_KEY, None),
    }
}

fn touch_session(conn: &Connection, session_id: &str, at: DateTime<Utc>) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE sessions
         SET updated_at = CASE WHEN updated_at < ?1 THEN ?1 ELSE updated_at END
         WHERE id = ?2",
        params![format_ts(at), session_id],
    )
    .map_err(|source| db_err("touch session activity", source))?;
    Ok(())
}

fn upsert_draft(
    conn: &Connection,
    session_id: &str,
    content: &str,
    next_number: u32,
    updated_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO drafts(session_id, content, updated_at, next_number)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(session_id) DO UPDATE SET
            content = excluded.content,
            updated_at = excluded.updated_at,
            next_number = excluded.next_number",
        params![
            session_id,
            content,
            format_ts(updated_at),
            i64::from(next_number)
        ],
    )
    .map_err(|source| db_err("upsert draft", source))?;
    Ok(())
}

fn replace_draft_attachments(
    conn: &Connection,
    session_id: &str,
    attachments: &[ImageAttachment],
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM draft_attachments WHERE session_id = ?1",
        [session_id],
    )
    .map_err(|source| db_err("clear draft attachments", source))?;
    for (position, attachment) in attachments.iter().enumerate() {
        let (ref_start, ref_end) = reference_columns(attachment.reference);
        conn.execute(
            "INSERT INTO draft_attachments(
                session_id, attachment_id, position, number, mime_type,
                width, height, ref_start, ref_end, bytes, file_source
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                session_id,
                &attachment.id,
                position as i64,
                i64::from(attachment.number),
                &attachment.mime_type,
                i64::from(attachment.width),
                i64::from(attachment.height),
                ref_start,
                ref_end,
                attachment.bytes.as_slice(),
                attachment
                    .source
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|error| StoreError::CorruptRow {
                        table: "attachments",
                        detail: error.to_string()
                    })?,
            ],
        )
        .map_err(|source| db_err("insert draft attachment", source))?;
    }
    Ok(())
}

fn insert_message_attachments(
    conn: &Connection,
    message_id: &str,
    attachments: &[ImageAttachment],
) -> Result<(), StoreError> {
    for (position, attachment) in attachments.iter().enumerate() {
        let (ref_start, ref_end) = reference_columns(attachment.reference);
        conn.execute(
            "INSERT INTO message_attachments(
                message_id, attachment_id, position, number, mime_type,
                width, height, ref_start, ref_end, bytes, file_source
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                message_id,
                &attachment.id,
                position as i64,
                i64::from(attachment.number),
                &attachment.mime_type,
                i64::from(attachment.width),
                i64::from(attachment.height),
                ref_start,
                ref_end,
                attachment.bytes.as_slice(),
                attachment
                    .source
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|error| StoreError::CorruptRow {
                        table: "attachments",
                        detail: error.to_string()
                    })?,
            ],
        )
        .map_err(|source| db_err("insert message attachment", source))?;
    }
    Ok(())
}

fn reference_columns(reference: Option<ImageReference>) -> (Option<i64>, Option<i64>) {
    match reference {
        Some(reference) => (Some(reference.start as i64), Some(reference.end as i64)),
        None => (None, None),
    }
}

fn read_attachment_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ImageAttachment> {
    read_attachment_row_at(row, 0)
}

fn load_draft_attachments(
    conn: &Connection,
    session_id: &str,
) -> Result<Vec<ImageAttachment>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT attachment_id, number, mime_type, width, height,
                    ref_start, ref_end, bytes, file_source
             FROM draft_attachments WHERE session_id = ?1 ORDER BY position ASC",
        )
        .map_err(|source| db_err("prepare draft attachments", source))?;
    let rows = stmt
        .query_map([session_id], read_attachment_row)
        .map_err(|source| db_err("query draft attachments", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| db_err("collect draft attachments", source))?;
    Ok(rows)
}

fn load_message_attachments(
    conn: &Connection,
    session_id: &str,
) -> Result<HashMap<String, Vec<ImageAttachment>>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT a.message_id,
                    a.attachment_id, a.number, a.mime_type, a.width, a.height,
                    a.ref_start, a.ref_end, a.bytes, a.file_source
             FROM message_attachments a
             JOIN messages m ON m.id = a.message_id
             WHERE m.session_id = ?1
             ORDER BY m.seq ASC, a.position ASC",
        )
        .map_err(|source| db_err("prepare message attachments", source))?;
    let rows = stmt
        .query_map([session_id], |row| {
            let message_id: String = row.get(0)?;
            let attachment = read_attachment_row_at(row, 1)?;
            Ok((message_id, attachment))
        })
        .map_err(|source| db_err("query message attachments", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| db_err("collect message attachments", source))?;
    let mut grouped: HashMap<String, Vec<ImageAttachment>> = HashMap::new();
    for (message_id, attachment) in rows {
        grouped.entry(message_id).or_default().push(attachment);
    }
    Ok(grouped)
}

fn read_attachment_row_at(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<ImageAttachment> {
    let number: i64 = row.get(offset + 1)?;
    let width: i64 = row.get(offset + 3)?;
    let height: i64 = row.get(offset + 4)?;
    let ref_start: Option<i64> = row.get(offset + 5)?;
    let ref_end: Option<i64> = row.get(offset + 6)?;
    Ok(ImageAttachment {
        source: row
            .get::<_, Option<String>>(offset + 8)?
            .map(|json| {
                serde_json::from_str(&json).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        offset + 8,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?,
        id: row.get(offset)?,
        number: u32::try_from(number).unwrap_or(0),
        mime_type: row.get(offset + 2)?,
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
        bytes: row.get(offset + 7)?,
        reference: match (ref_start, ref_end) {
            (Some(start), Some(end)) => Some(ImageReference {
                start: usize::try_from(start).unwrap_or(0),
                end: usize::try_from(end).unwrap_or(0),
            }),
            _ => None,
        },
    })
}

fn count_rows(conn: &Connection, table: &'static str) -> Result<u64, StoreError> {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let count: i64 = conn
        .query_row(&sql, [], |row| row.get(0))
        .map_err(|source| db_err("count history rows", source))?;
    u64::try_from(count).map_err(|_| StoreError::CorruptRow {
        table: "history",
        detail: format!("negative row count {count}"),
    })
}

fn queue_paused_key(session_id: &str) -> String {
    format!("{QUEUE_PAUSED_KEY_PREFIX}{session_id}")
}

fn escape_like(query: &str) -> String {
    let mut escaped = String::with_capacity(query.len());
    for ch in query.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '%' => escaped.push_str("\\%"),
            '_' => escaped.push_str("\\_"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn policy_to_json(decision: &ToolPolicyDecision) -> Result<String, StoreError> {
    serde_json::to_string(decision).map_err(|source| {
        StoreError::InvalidData(format!("failed to encode policy decision: {source}"))
    })
}

fn policy_from_json(raw: Option<String>) -> Result<Option<ToolPolicyDecision>, StoreError> {
    raw.map(|value| {
        serde_json::from_str(&value).map_err(|source| StoreError::CorruptRow {
            table: "tool_calls",
            detail: format!("invalid policy_decision JSON: {source}"),
        })
    })
    .transpose()
}

fn role_to_str(role: MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    }
}

fn role_from_str(value: &str) -> Result<MessageRole, StoreError> {
    match value {
        "system" => Ok(MessageRole::System),
        "user" => Ok(MessageRole::User),
        "assistant" => Ok(MessageRole::Assistant),
        "tool" => Ok(MessageRole::Tool),
        other => Err(StoreError::CorruptRow {
            table: "messages",
            detail: format!("unknown role {other:?}"),
        }),
    }
}

fn run_status_to_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Running => "running",
        RunStatus::WaitingApproval => "waiting_approval",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Unverified => "unverified",
    }
}

fn run_status_from_str(value: &str) -> Result<RunStatus, StoreError> {
    match value {
        "running" => Ok(RunStatus::Running),
        "waiting_approval" => Ok(RunStatus::WaitingApproval),
        "succeeded" => Ok(RunStatus::Succeeded),
        "failed" => Ok(RunStatus::Failed),
        "cancelled" => Ok(RunStatus::Cancelled),
        "unverified" => Ok(RunStatus::Unverified),
        other => Err(StoreError::CorruptRow {
            table: "runs",
            detail: format!("unknown run status {other:?}"),
        }),
    }
}

fn parse_optional_run_status(value: Option<String>) -> Result<Option<RunStatus>, StoreError> {
    value.map(|raw| run_status_from_str(&raw)).transpose()
}

fn tool_phase_to_str(phase: ToolPhase) -> &'static str {
    match phase {
        ToolPhase::NotDispatched => "not_dispatched",
        ToolPhase::WaitingApproval => "waiting_approval",
        ToolPhase::Dispatched => "dispatched",
        ToolPhase::Completed => "completed",
        ToolPhase::Denied => "denied",
        ToolPhase::Failed => "failed",
        ToolPhase::Unknown => "unknown",
    }
}

fn tool_phase_from_str(value: &str) -> Result<ToolPhase, StoreError> {
    match value {
        "not_dispatched" => Ok(ToolPhase::NotDispatched),
        "waiting_approval" => Ok(ToolPhase::WaitingApproval),
        "dispatched" => Ok(ToolPhase::Dispatched),
        "completed" => Ok(ToolPhase::Completed),
        "denied" => Ok(ToolPhase::Denied),
        "failed" => Ok(ToolPhase::Failed),
        "unknown" => Ok(ToolPhase::Unknown),
        other => Err(StoreError::CorruptRow {
            table: "tool_calls",
            detail: format!("unknown tool phase {other:?}"),
        }),
    }
}

// ---- row raw structs and parsers -------------------------------------------

struct SessionRaw {
    id: String,
    title: String,
    scroll_anchor: Option<String>,
    created_at: String,
    updated_at: String,
    workspace_root: Option<String>,
}

fn read_session_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRaw> {
    Ok(SessionRaw {
        id: row.get(0)?,
        title: row.get(1)?,
        scroll_anchor: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        workspace_root: row.get(5)?,
    })
}

fn parse_session_raw(raw: SessionRaw) -> Result<SessionInfo, StoreError> {
    Ok(SessionInfo {
        id: raw.id,
        title: raw.title,
        scroll_anchor: raw.scroll_anchor,
        created_at: parse_ts(&raw.created_at, "sessions", "created_at")?,
        updated_at: parse_ts(&raw.updated_at, "sessions", "updated_at")?,
        workspace_root: raw
            .workspace_root
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty()),
    })
}

struct MessageRaw {
    id: String,
    session_id: String,
    role: String,
    content: String,
    sources_json: String,
    format_version: i64,
    provider_metadata_json: Option<String>,
    created_at: String,
}

fn read_message_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRaw> {
    Ok(MessageRaw {
        id: row.get(0)?,
        session_id: row.get(1)?,
        role: row.get(2)?,
        content: row.get(3)?,
        sources_json: row.get(4)?,
        format_version: row.get(5)?,
        provider_metadata_json: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn parse_message_raw(raw: MessageRaw) -> Result<ChatMessage, StoreError> {
    let role = role_from_str(&raw.role)?;
    let sources: Vec<SourceLink> =
        serde_json::from_str(&raw.sources_json).map_err(|source| StoreError::CorruptRow {
            table: "messages",
            detail: format!("invalid sources_json: {source}"),
        })?;
    let provider_metadata = raw
        .provider_metadata_json
        .map(|value| {
            serde_json::from_str::<serde_json::Value>(&value).map_err(|source| {
                StoreError::CorruptRow {
                    table: "messages",
                    detail: format!("invalid provider_metadata_json: {source}"),
                }
            })
        })
        .transpose()?;
    let format_version = u32::try_from(raw.format_version).map_err(|_| StoreError::CorruptRow {
        table: "messages",
        detail: format!("invalid format_version {}", raw.format_version),
    })?;
    Ok(ChatMessage {
        id: raw.id,
        session_id: raw.session_id,
        role,
        content: raw.content,
        sources,
        format_version,
        provider_metadata,
        created_at: parse_ts(&raw.created_at, "messages", "created_at")?,
        attachments: Vec::new(),
    })
}

struct RunRaw {
    id: String,
    session_id: String,
    status: String,
    last_seq: i64,
    error_message: Option<String>,
    created_at: String,
    updated_at: String,
}

fn read_run_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRaw> {
    Ok(RunRaw {
        id: row.get(0)?,
        session_id: row.get(1)?,
        status: row.get(2)?,
        last_seq: row.get(3)?,
        error_message: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn parse_run_raw(raw: RunRaw) -> Result<RunState, StoreError> {
    let status = run_status_from_str(&raw.status)?;
    let last_seq = u64::try_from(raw.last_seq).map_err(|_| StoreError::CorruptRow {
        table: "runs",
        detail: format!("invalid last_seq {}", raw.last_seq),
    })?;
    Ok(RunState {
        id: raw.id,
        session_id: raw.session_id,
        status,
        last_seq,
        error_message: raw.error_message,
        created_at: parse_ts(&raw.created_at, "runs", "created_at")?,
        updated_at: parse_ts(&raw.updated_at, "runs", "updated_at")?,
    })
}

struct QueuedRaw {
    id: String,
    session_id: String,
    position: i64,
    content: String,
    created_at: String,
}

fn read_queued_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueuedRaw> {
    Ok(QueuedRaw {
        id: row.get(0)?,
        session_id: row.get(1)?,
        position: row.get(2)?,
        content: row.get(3)?,
        created_at: row.get(4)?,
    })
}

fn parse_queued_raw(raw: QueuedRaw) -> Result<QueuedMessage, StoreError> {
    let position = u64::try_from(raw.position).map_err(|_| StoreError::CorruptRow {
        table: "queued_messages",
        detail: format!("invalid queue position {}", raw.position),
    })?;
    Ok(QueuedMessage {
        id: raw.id,
        session_id: raw.session_id,
        position,
        content: raw.content,
        created_at: parse_ts(&raw.created_at, "queued_messages", "created_at")?,
    })
}

struct ToolCallRaw {
    tool_call_id: String,
    run_id: String,
    session_id: String,
    server_name: String,
    tool_name: String,
    redacted_args: String,
    policy_decision: Option<String>,
    phase: String,
    verifiable: i64,
    summary: Option<String>,
    error: Option<String>,
    created_at: String,
    updated_at: String,
}

fn read_tool_call_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<ToolCallRaw> {
    Ok(ToolCallRaw {
        tool_call_id: row.get(0)?,
        run_id: row.get(1)?,
        session_id: row.get(2)?,
        server_name: row.get(3)?,
        tool_name: row.get(4)?,
        redacted_args: row.get(5)?,
        policy_decision: row.get(6)?,
        phase: row.get(7)?,
        verifiable: row.get(8)?,
        summary: row.get(9)?,
        error: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn parse_tool_call_raw(raw: ToolCallRaw) -> Result<ToolCallRecord, StoreError> {
    let phase = tool_phase_from_str(&raw.phase)?;
    let verifiable = match raw.verifiable {
        0 => false,
        1 => true,
        other => {
            return Err(StoreError::CorruptRow {
                table: "tool_calls",
                detail: format!("invalid verifiable flag {other}"),
            });
        }
    };
    Ok(ToolCallRecord {
        tool_call_id: raw.tool_call_id,
        run_id: raw.run_id,
        session_id: raw.session_id,
        server_name: raw.server_name,
        tool_name: raw.tool_name,
        redacted_args: raw.redacted_args,
        policy_decision: policy_from_json(raw.policy_decision)?,
        phase,
        verifiable,
        summary: raw.summary,
        error: raw.error,
        created_at: parse_ts(&raw.created_at, "tool_calls", "created_at")?,
        updated_at: parse_ts(&raw.updated_at, "tool_calls", "updated_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::ToolReceipt;
    use serde_json::json;
    use std::fs;
    use uuid::Uuid;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("metis-store-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn ts(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn user_message(
        session_id: &str,
        id: &str,
        content: &str,
        created_at: DateTime<Utc>,
    ) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            session_id: session_id.to_string(),
            role: MessageRole::User,
            content: content.to_string(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at,
            attachments: Vec::new(),
        }
    }

    fn assistant_message(
        session_id: &str,
        id: &str,
        content: &str,
        created_at: DateTime<Utc>,
    ) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            session_id: session_id.to_string(),
            role: MessageRole::Assistant,
            content: content.to_string(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at,
            attachments: Vec::new(),
        }
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }

    #[test]
    fn file_store_enables_wal_foreign_keys_secure_delete_and_schema() {
        let dir = TempDir::new();
        let path = dir.path.join("data").join("metis.db");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert_eq!(store.path(), Some(path.as_path()));
        assert!(!store.is_in_memory());

        let conn = store.lock_conn();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);
        let secure_delete: i64 = conn
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .unwrap();
        assert_eq!(secure_delete, 1);

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
            )
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            names,
            vec![
                "app_state",
                "draft_attachments",
                "drafts",
                "message_attachments",
                "messages",
                "queued_messages",
                "runs",
                "sessions",
                "tool_calls"
            ]
        );
        drop(stmt);
        drop(conn);

        let memory = Store::open_in_memory().unwrap();
        assert!(memory.is_in_memory());
        assert!(memory.path().is_none());
        assert_eq!(memory.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
    }

    #[test]
    fn foreign_keys_and_session_checks_are_enforced() {
        let store = Store::open_in_memory().unwrap();
        assert!(matches!(
            store.save_draft("missing", "draft"),
            Err(StoreError::SessionNotFound(_))
        ));
        assert!(matches!(
            store.append_message(&user_message("missing", "m1", "hi", Utc::now())),
            Err(StoreError::SessionNotFound(_))
        ));

        let conn = store.lock_conn();
        let error = conn
            .execute(
                "INSERT INTO drafts(session_id, content, updated_at)
                 VALUES ('missing', 'x', '2026-12-30T00:00:00Z')",
                [],
            )
            .unwrap_err();
        assert!(
            error.to_string().to_lowercase().contains("foreign key"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn switch_active_session_is_atomic() {
        let store = Store::open_in_memory().unwrap();
        let a = store.create_session("A").unwrap();
        let b = store.create_session("B").unwrap();
        store.save_draft(&a.id, "old draft").unwrap();
        store.set_active_session_id(Some(&a.id)).unwrap();
        assert_eq!(
            store.get_active_session_id().unwrap().as_deref(),
            Some(a.id.as_str())
        );

        store
            .switch_active_session(&b.id, Some((&a.id, "new draft")))
            .unwrap();
        assert_eq!(
            store.get_draft(&a.id).unwrap().unwrap().content,
            "new draft"
        );
        assert_eq!(
            store.get_active_session_id().unwrap().as_deref(),
            Some(b.id.as_str())
        );
        assert_eq!(
            store.get_session(&a.id).unwrap().unwrap().scroll_anchor,
            None
        );
        store.set_scroll_anchor(&a.id, Some("anchor-7")).unwrap();
        assert_eq!(
            store
                .get_session(&a.id)
                .unwrap()
                .unwrap()
                .scroll_anchor
                .as_deref(),
            Some("anchor-7")
        );

        // Missing target: neither draft nor active session changes.
        let error = store
            .switch_active_session("missing", Some((&a.id, "must roll back")))
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound(_)));
        assert_eq!(
            store.get_draft(&a.id).unwrap().unwrap().content,
            "new draft"
        );
        assert_eq!(
            store.get_active_session_id().unwrap().as_deref(),
            Some(b.id.as_str())
        );

        // Missing outgoing session: the active-session update also rolls back.
        let error = store
            .switch_active_session(&a.id, Some(("missing", "draft")))
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound(_)));
        assert_eq!(
            store.get_active_session_id().unwrap().as_deref(),
            Some(b.id.as_str())
        );

        // Switching without a draft only updates the active session.
        store.switch_active_session(&a.id, None).unwrap();
        assert_eq!(
            store.get_active_session_id().unwrap().as_deref(),
            Some(a.id.as_str())
        );
        assert_eq!(
            store.get_draft(&a.id).unwrap().unwrap().content,
            "new draft"
        );
    }

    #[test]
    fn commit_message_clears_draft_atomically_and_append_preserves_it() {
        let store = Store::open_in_memory().unwrap();
        let a = store.create_session("A").unwrap();
        let b = store.create_session("B").unwrap();

        store.save_draft(&a.id, "compose me").unwrap();
        let first = user_message(&a.id, "m1", "first", ts("2026-12-30T10:00:00Z"));
        assert_eq!(store.commit_message(&first).unwrap(), 1);
        assert!(store.get_draft(&a.id).unwrap().is_none());
        assert_eq!(store.list_messages(&a.id).unwrap(), vec![first.clone()]);

        // Non-user appends do not clear the composer draft.
        store.save_draft(&a.id, "in progress").unwrap();
        let assistant = ChatMessage {
            id: "m2".into(),
            session_id: a.id.clone(),
            role: MessageRole::Assistant,
            content: "answer".into(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at: ts("2026-12-30T10:01:00Z"),
            attachments: Vec::new(),
        };
        assert_eq!(store.append_message(&assistant).unwrap(), 2);
        assert_eq!(
            store.get_draft(&a.id).unwrap().unwrap().content,
            "in progress"
        );

        // A failed message commit rolls back the draft deletion.
        let duplicate = user_message(&a.id, "m1", "duplicate id", ts("2026-12-30T10:02:00Z"));
        let error = store.commit_message(&duplicate).unwrap_err();
        assert!(matches!(error, StoreError::Sqlite { .. }));
        assert_eq!(
            store.get_draft(&a.id).unwrap().unwrap().content,
            "in progress"
        );
        assert_eq!(store.list_messages(&a.id).unwrap().len(), 2);

        // Committing in another session only clears that session's draft.
        store.save_draft(&b.id, "b draft").unwrap();
        let b_msg = user_message(&b.id, "m3", "b first", ts("2026-12-30T10:03:00Z"));
        assert_eq!(store.commit_message(&b_msg).unwrap(), 1);
        assert!(store.get_draft(&b.id).unwrap().is_none());
        assert_eq!(
            store.get_draft(&a.id).unwrap().unwrap().content,
            "in progress"
        );
        assert_eq!(store.list_messages(&b.id).unwrap().len(), 1);
    }

    #[test]
    fn truncate_for_regenerate_removes_tail_assistant_turn_and_residual_state() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("regen-tail").unwrap();
        let t0 = ts("2026-12-30T10:00:00Z");
        let user = user_message(&session.id, "u1", "question", t0);
        store.commit_message(&user).unwrap();
        let mut assistant = assistant_message(
            &session.id,
            "assistant-r1",
            "old answer",
            ts("2026-12-30T10:01:00Z"),
        );
        assistant.provider_metadata = Some(json!({"run_id": "r1"}));
        store.append_message(&assistant).unwrap();
        let notice = ChatMessage {
            id: "notice-1".into(),
            session_id: session.id.clone(),
            role: MessageRole::System,
            content: "本轮失败（模型）：boom".into(),
            sources: Vec::new(),
            format_version: 1,
            provider_metadata: None,
            created_at: ts("2026-12-30T10:02:00Z"),
            attachments: Vec::new(),
        };
        store.append_message(&notice).unwrap();
        let mut run = RunState::with_id("r1", &session.id, t0);
        run.status = RunStatus::Failed;
        store.upsert_run(&run).unwrap();

        let before = store.get_session(&session.id).unwrap().unwrap();
        let truncated = store
            .truncate_for_regenerate(&session.id, "assistant-r1")
            .unwrap();
        assert_eq!(truncated.target_user_message, user);
        assert_eq!(truncated.remaining_messages, vec![user.clone()]);
        assert_eq!(truncated.deleted_count, 2);
        assert_eq!(store.list_messages(&session.id).unwrap(), vec![user]);
        assert!(store.get_run("r1").unwrap().is_none());
        let after = store.get_session(&session.id).unwrap().unwrap();
        assert!(after.updated_at >= before.updated_at);
    }

    #[test]
    fn truncate_for_regenerate_removes_middle_turn_and_all_trailing_turns() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("regen-middle").unwrap();
        let mut expected = Vec::new();
        for index in 0..3u64 {
            let t = ts("2026-12-30T10:00:00Z") + chrono::Duration::minutes(index as i64 * 2);
            let user = user_message(
                &session.id,
                &format!("u{}", index + 1),
                &format!("question {}", index + 1),
                t,
            );
            store.commit_message(&user).unwrap();
            let assistant = assistant_message(
                &session.id,
                &format!("a{}", index + 1),
                &format!("answer {}", index + 1),
                t + chrono::Duration::seconds(30),
            );
            store.append_message(&assistant).unwrap();
            expected.push(user);
            expected.push(assistant);
        }

        // Truncating the second turn drops it and every trailing turn.
        let truncated = store.truncate_for_regenerate(&session.id, "a2").unwrap();
        assert_eq!(truncated.target_user_message, expected[2]);
        assert_eq!(truncated.remaining_messages, expected[..3].to_vec());
        assert_eq!(truncated.deleted_count, 3);
        assert_eq!(store.list_messages(&session.id).unwrap(), expected[..3]);

        // Truncating the first turn drops the remaining second prompt too.
        let truncated = store.truncate_for_regenerate(&session.id, "a1").unwrap();
        assert_eq!(truncated.target_user_message, expected[0]);
        assert_eq!(truncated.remaining_messages, expected[..1].to_vec());
        assert_eq!(truncated.deleted_count, 2);
        assert_eq!(store.list_messages(&session.id).unwrap(), expected[..1]);
    }

    #[test]
    fn truncate_for_regenerate_rejects_invalid_targets_without_modifying_database() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("regen-errors").unwrap();
        let user = user_message(&session.id, "u1", "question", ts("2026-12-30T10:00:00Z"));
        let assistant = assistant_message(&session.id, "a1", "answer", ts("2026-12-30T10:01:00Z"));
        store.commit_message(&user).unwrap();
        store.append_message(&assistant).unwrap();
        let messages_before = store.list_messages(&session.id).unwrap();
        let session_before = store.get_session(&session.id).unwrap().unwrap();

        // Non-assistant target.
        let error = store
            .truncate_for_regenerate(&session.id, "u1")
            .unwrap_err();
        assert!(matches!(error, StoreError::InvalidData(_)));
        // Missing message.
        let error = store
            .truncate_for_regenerate(&session.id, "missing")
            .unwrap_err();
        assert!(matches!(error, StoreError::InvalidData(_)));
        // Missing session.
        let error = store
            .truncate_for_regenerate("missing-session", "a1")
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound(_)));

        // Assistant message without any preceding user message.
        let orphan = store.create_session("regen-orphan").unwrap();
        let orphan_assistant =
            assistant_message(&orphan.id, "a-orphan", "answer", ts("2026-12-30T10:00:00Z"));
        store.append_message(&orphan_assistant).unwrap();
        let error = store
            .truncate_for_regenerate(&orphan.id, "a-orphan")
            .unwrap_err();
        assert!(matches!(error, StoreError::InvalidData(_)));
        assert_eq!(
            store.list_messages(&orphan.id).unwrap(),
            vec![orphan_assistant]
        );

        // A message id from another session is treated as missing.
        let error = store.truncate_for_regenerate(&orphan.id, "a1").unwrap_err();
        assert!(matches!(error, StoreError::InvalidData(_)));

        assert_eq!(store.list_messages(&session.id).unwrap(), messages_before);
        assert_eq!(
            store.get_session(&session.id).unwrap().unwrap(),
            session_before
        );
    }

    #[test]
    fn edit_user_message_updates_content_attachments_and_truncates_tail_and_runs() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("edit-multi").unwrap();
        let t0 = ts("2026-12-30T10:00:00Z");
        let make_att = |id: &str, number: u32, reference: Option<(usize, usize)>| ImageAttachment {
            source: None,
            id: id.to_string(),
            number,
            mime_type: "image/png".to_string(),
            width: 64,
            height: 48,
            bytes: vec![0x89, b'P', b'N', b'G'],
            reference: reference.map(|(start, end)| ImageReference { start, end }),
        };

        let mut first_user = user_message(&session.id, "u1", "原始提问", t0);
        let old_att = make_att("att-old", 1, Some((0, 4)));
        first_user.content = "看图提问".to_string();
        first_user.attachments = vec![old_att];
        store.commit_message(&first_user).unwrap();
        let mut a1 = assistant_message(&session.id, "assistant-r1", "回答一", t0);
        a1.provider_metadata = Some(json!({"run_id": "r1"}));
        store.append_message(&a1).unwrap();

        let mut second_user = user_message(&session.id, "u2", "第二轮提问", t0);
        second_user.attachments = vec![make_att("att-trailing", 2, None)];
        store.commit_message(&second_user).unwrap();
        let mut a2 = assistant_message(&session.id, "assistant-r2", "回答二", t0);
        a2.provider_metadata = Some(json!({"run_id": "r2"}));
        store.append_message(&a2).unwrap();

        let run1 = RunState::with_id("r1", &session.id, t0);
        let run2 = RunState::with_id("r2", &session.id, t0);
        store.upsert_run(&run1).unwrap();
        store.upsert_run(&run2).unwrap();

        let new_att = make_att("att-new", 3, Some((7, 15)));
        let result = store
            .edit_user_message_and_truncate(
                &session.id,
                "u1",
                "看图 #图片3 修订后",
                std::slice::from_ref(&new_att),
            )
            .unwrap();

        assert_eq!(result.previous_content, "看图提问");
        assert_eq!(result.deleted_count, 3);
        assert_eq!(result.target_user_message.id, "u1");
        assert_eq!(result.target_user_message.content, "看图 #图片3 修订后");
        assert_eq!(
            result.target_user_message.attachments,
            vec![new_att.clone()]
        );
        assert_eq!(result.remaining_messages.len(), 1);
        assert_eq!(result.remaining_messages[0].id, "u1");

        let persisted = store.list_messages(&session.id).unwrap();
        assert_eq!(persisted, result.remaining_messages);
        assert_eq!(persisted[0].attachments, vec![new_att]);
        assert!(store.get_run("r1").unwrap().is_none());
        assert!(store.get_run("r2").unwrap().is_none());
        assert!(store.list_runs(&session.id).unwrap().is_empty());
    }

    #[test]
    fn edit_user_message_rejects_invalid_targets_without_modifying_database() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("edit-errors").unwrap();
        let user = user_message(&session.id, "u1", "question", ts("2026-12-30T10:00:00Z"));
        let assistant = assistant_message(&session.id, "a1", "answer", ts("2026-12-30T10:01:00Z"));
        store.commit_message(&user).unwrap();
        store.append_message(&assistant).unwrap();
        let messages_before = store.list_messages(&session.id).unwrap();
        let session_before = store.get_session(&session.id).unwrap().unwrap();

        for target in ["a1", "missing"] {
            let error = store
                .edit_user_message_and_truncate(&session.id, target, "changed", &[])
                .unwrap_err();
            assert!(matches!(error, StoreError::InvalidData(_)));
        }
        let error = store
            .edit_user_message_and_truncate("missing-session", "u1", "changed", &[])
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound(_)));

        assert_eq!(store.list_messages(&session.id).unwrap(), messages_before);
        assert_eq!(
            store.get_session(&session.id).unwrap().unwrap(),
            session_before
        );
    }

    #[test]
    fn message_round_trip_preserves_metadata_and_reports_corrupt_rows() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("messages").unwrap();
        let message = ChatMessage {
            id: "m1".into(),
            session_id: session.id.clone(),
            role: MessageRole::Assistant,
            content: "answer with sources".into(),
            sources: vec![SourceLink {
                title: "Rust".into(),
                url: "https://example.invalid/rust".into(),
                snippet: Some("systems language".into()),
                provider: Some("magpie".into()),
            }],
            format_version: 2,
            provider_metadata: Some(json!({"provider": "test", "finish_reason": "stop"})),
            created_at: ts("2026-12-30T10:00:00.123456789Z"),
            attachments: Vec::new(),
        };
        store.append_message(&message).unwrap();
        assert_eq!(store.list_messages(&session.id).unwrap(), vec![message]);

        let conn = store.lock_conn();
        conn.execute(
            "INSERT INTO messages(
                id, session_id, seq, role, content, sources_json,
                format_version, provider_metadata_json, created_at
             ) VALUES ('bad', ?1, 99, 'bogus-role', 'x', '[]', 1, NULL, 'not-a-date')",
            [&session.id],
        )
        .unwrap();
        drop(conn);

        let error = store.list_messages(&session.id).unwrap_err();
        assert!(matches!(
            error,
            StoreError::CorruptRow {
                table: "messages",
                ..
            }
        ));
    }

    #[test]
    fn run_and_tool_call_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("runs").unwrap();
        let t0 = ts("2026-12-30T10:00:00Z");
        let t1 = ts("2026-12-30T10:05:00Z");

        let mut run = RunState::with_id("r1", &session.id, t0);
        run.last_seq = 3;
        store.upsert_run(&run).unwrap();
        assert_eq!(store.get_run("r1").unwrap().unwrap(), run);

        run.status = RunStatus::Failed;
        run.error_message = Some("provider error".into());
        run.last_seq = 5;
        run.updated_at = t1;
        store.upsert_run(&run).unwrap();
        assert_eq!(store.get_run("r1").unwrap().unwrap(), run);
        assert_eq!(store.list_runs(&session.id).unwrap(), vec![run.clone()]);

        let invalid_run = RunState::with_id("r2", "missing", t0);
        assert!(matches!(
            store.upsert_run(&invalid_run),
            Err(StoreError::SessionNotFound(_))
        ));

        let mut call = ToolCallRecord::from_request(
            &session.id,
            "r1",
            "t1",
            "magpie",
            "web_search",
            "{\"q\":\"rust\"}",
            t0,
        );
        call.apply_policy(ToolPolicyDecision::Allow, t0).unwrap();
        call.mark_dispatched(t0).unwrap();
        store.upsert_tool_call(&call).unwrap();
        assert_eq!(store.get_tool_call("t1").unwrap().unwrap(), call);

        let receipt = ToolReceipt {
            tool_call_id: "t1".into(),
            server_name: "magpie".into(),
            tool_name: "web_search".into(),
            phase: ToolPhase::Completed,
            verifiable: true,
            summary: Some("2 results".into()),
            error: None,
        };
        call.apply_receipt(&receipt, t1).unwrap();
        store.upsert_tool_call(&call).unwrap();
        let loaded = store.get_tool_call("t1").unwrap().unwrap();
        assert_eq!(loaded, call);
        assert_eq!(loaded.policy_decision, Some(ToolPolicyDecision::Allow));
        assert_eq!(store.list_tool_calls_for_run("r1").unwrap(), vec![call]);

        let invalid_call =
            ToolCallRecord::from_request(&session.id, "missing-run", "t2", "s", "t", "{}", t0);
        assert!(matches!(
            store.upsert_tool_call(&invalid_call),
            Err(StoreError::InvalidData(_))
        ));
    }

    #[test]
    fn queued_message_persistence_and_pause_state() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("queue").unwrap();
        let t0 = ts("2026-12-30T10:00:00Z");
        let q1 = QueuedMessage {
            id: "q1".into(),
            session_id: session.id.clone(),
            position: 0,
            content: "first".into(),
            created_at: t0,
        };
        let q2 = QueuedMessage {
            id: "q2".into(),
            session_id: session.id.clone(),
            position: 1,
            content: "second".into(),
            created_at: t0,
        };
        store.insert_queued_message(&q2, false).unwrap();
        store.insert_queued_message(&q1, false).unwrap();
        assert_eq!(
            store.list_queued_messages(&session.id).unwrap(),
            vec![q1.clone(), q2.clone()]
        );

        store
            .update_queued_message_content("q1", "first edited")
            .unwrap();
        assert_eq!(
            store.list_queued_messages(&session.id).unwrap()[0].content,
            "first edited"
        );
        assert!(matches!(
            store.update_queued_message_content("missing", "x"),
            Err(StoreError::NotFound(_))
        ));

        assert!(!store.queue_is_paused(&session.id).unwrap());
        store.set_queue_paused(&session.id, true).unwrap();
        assert!(store.queue_is_paused(&session.id).unwrap());
        {
            let conn = store.lock_conn();
            let paused_rows: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM queued_messages
                     WHERE session_id = ?1 AND paused = 1",
                    [&session.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(paused_rows, 2);
        }
        store.set_queue_paused(&session.id, false).unwrap();
        assert!(!store.queue_is_paused(&session.id).unwrap());

        store.delete_queued_message("q2").unwrap();
        assert!(matches!(
            store.delete_queued_message("q2"),
            Err(StoreError::NotFound(_))
        ));
        assert_eq!(store.list_queued_messages(&session.id).unwrap().len(), 1);

        let orphan = QueuedMessage {
            id: "q3".into(),
            session_id: "missing".into(),
            position: 0,
            content: "x".into(),
            created_at: t0,
        };
        assert!(matches!(
            store.insert_queued_message(&orphan, false),
            Err(StoreError::SessionNotFound(_))
        ));
        assert!(matches!(
            store.set_queue_paused("missing", true),
            Err(StoreError::SessionNotFound(_))
        ));
    }

    #[test]
    fn crash_recovery_marks_unverified_unknown_and_pauses_without_replay() {
        let store = Store::open_in_memory().unwrap();
        let a = store.create_session("A").unwrap();
        let b = store.create_session("B").unwrap();
        let c = store.create_session("C").unwrap();
        let t0 = ts("2026-12-30T10:00:00Z");
        let t1 = ts("2026-12-30T11:00:00Z");
        let now = ts("2026-12-30T12:00:00Z");

        let mut running = RunState::with_id("r-running", &a.id, t0);
        running.last_seq = 4;
        store.upsert_run(&running).unwrap();
        let mut waiting = RunState::with_id("r-waiting", &b.id, t0);
        waiting.status = RunStatus::WaitingApproval;
        store.upsert_run(&waiting).unwrap();
        let mut done = RunState::with_id("r-done", &a.id, t0);
        done.status = RunStatus::Succeeded;
        done.updated_at = t1;
        store.upsert_run(&done).unwrap();

        let mut dispatched = ToolCallRecord::from_request(
            &a.id,
            "r-running",
            "t-disp",
            "magpie",
            "web_search",
            "{}",
            t0,
        );
        dispatched
            .apply_policy(ToolPolicyDecision::Allow, t0)
            .unwrap();
        dispatched.mark_dispatched(t0).unwrap();
        store.upsert_tool_call(&dispatched).unwrap();

        let mut completed = ToolCallRecord::from_request(
            &a.id,
            "r-running",
            "t-done",
            "magpie",
            "web_fetch",
            "{}",
            t0,
        );
        completed
            .apply_policy(ToolPolicyDecision::Allow, t0)
            .unwrap();
        completed.mark_dispatched(t0).unwrap();
        completed
            .apply_receipt(
                &ToolReceipt {
                    tool_call_id: "t-done".into(),
                    server_name: "magpie".into(),
                    tool_name: "web_fetch".into(),
                    phase: ToolPhase::Completed,
                    verifiable: true,
                    summary: Some("ok".into()),
                    error: None,
                },
                t1,
            )
            .unwrap();
        store.upsert_tool_call(&completed).unwrap();

        store
            .insert_queued_message(
                &QueuedMessage {
                    id: "qa".into(),
                    session_id: a.id.clone(),
                    position: 0,
                    content: "queued for A".into(),
                    created_at: t0,
                },
                false,
            )
            .unwrap();
        store
            .insert_queued_message(
                &QueuedMessage {
                    id: "qc".into(),
                    session_id: c.id.clone(),
                    position: 0,
                    content: "queued for C".into(),
                    created_at: t0,
                },
                false,
            )
            .unwrap();

        let report = store.recover_after_crash_at(now).unwrap();
        assert_eq!(
            report.unverified_run_ids,
            vec!["r-running".to_string(), "r-waiting".to_string()]
        );
        assert_eq!(report.unknown_tool_call_ids, vec!["t-disp".to_string()]);
        let mut expected_paused = vec![a.id.clone(), b.id.clone(), c.id.clone()];
        expected_paused.sort();
        assert_eq!(report.paused_sessions, expected_paused);
        assert!(report.has_changes());

        let loaded_running = store.get_run("r-running").unwrap().unwrap();
        assert_eq!(loaded_running.status, RunStatus::Unverified);
        assert_eq!(loaded_running.last_seq, 4);
        assert_eq!(loaded_running.updated_at, now);
        assert!(
            loaded_running
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("unverified"))
        );
        let loaded_waiting = store.get_run("r-waiting").unwrap().unwrap();
        assert_eq!(loaded_waiting.status, RunStatus::Unverified);
        let loaded_done = store.get_run("r-done").unwrap().unwrap();
        assert_eq!(loaded_done.status, RunStatus::Succeeded);
        assert_eq!(loaded_done.updated_at, t1);

        let loaded_dispatched = store.get_tool_call("t-disp").unwrap().unwrap();
        assert_eq!(loaded_dispatched.phase, ToolPhase::Unknown);
        assert_eq!(loaded_dispatched.updated_at, now);
        let loaded_completed = store.get_tool_call("t-done").unwrap().unwrap();
        assert_eq!(loaded_completed.phase, ToolPhase::Completed);
        assert_eq!(loaded_completed.updated_at, t1);

        // Queued messages survive untouched but their queues are paused.
        assert_eq!(store.list_queued_messages(&a.id).unwrap().len(), 1);
        assert_eq!(store.list_queued_messages(&c.id).unwrap().len(), 1);
        for session in [&a, &b, &c] {
            assert!(store.queue_is_paused(&session.id).unwrap());
        }

        // Nothing was replayed or re-dispatched.
        assert_eq!(store.list_runs(&a.id).unwrap().len(), 2);
        assert_eq!(store.list_runs(&b.id).unwrap().len(), 1);
        assert_eq!(store.list_runs(&c.id).unwrap().len(), 0);
        assert_eq!(store.list_tool_calls_for_run("r-running").unwrap().len(), 2);
        assert_eq!(store.list_queued_messages(&a.id).unwrap().len(), 1);

        // Recovery is idempotent: already-recovered state reports no new changes.
        let second = store
            .recover_after_crash_at(ts("2026-12-30T13:00:00Z"))
            .unwrap();
        assert!(!second.has_changes());
        assert!(second.unverified_run_ids.is_empty());
        assert!(second.unknown_tool_call_ids.is_empty());
        assert!(second.paused_sessions.is_empty());
    }

    #[test]
    fn startup_queues_match_single_session_reads_including_legacy_flags() {
        let store = Store::open_in_memory().unwrap();
        for id in ["empty", "paused", "legacy", "override", "mixed"] {
            store
                .insert_session(&SessionInfo::with_id(id, id, Utc::now()))
                .unwrap();
        }
        store.set_queue_paused("paused", true).unwrap();
        for session in ["legacy", "override", "mixed"] {
            for position in [9, 2, 4] {
                store
                    .insert_queued_message(
                        &QueuedMessage {
                            id: format!("{session}-{position}"),
                            session_id: session.into(),
                            position,
                            content: format!("text-{position}"),
                            created_at: Utc::now(),
                        },
                        position == 4,
                    )
                    .unwrap();
            }
        }
        store
            .set_app_state(&queue_paused_key("override"), Some("false"))
            .unwrap();
        store
            .set_app_state(&queue_paused_key("mixed"), Some("1"))
            .unwrap();
        let mut restored = store.load_queues().unwrap();
        assert!(!restored.contains_key("empty"));
        for id in ["paused", "legacy", "override", "mixed"] {
            let (state, items) = restored.remove(id).unwrap();
            assert_eq!(items, store.list_queued_messages(id).unwrap());
            assert_eq!(
                state == QueueState::Paused,
                store.queue_is_paused(id).unwrap()
            );
        }
        assert!(restored.is_empty());
    }

    #[test]
    fn snapshot_changes_are_coalesced_and_reset_after_bulk_writes_and_clear() {
        let store = Store::open_in_memory().unwrap();
        let id = store.create_session("first").unwrap().id;
        let other = store.create_session("other").unwrap().id;
        assert!(store.take_history_changes().unwrap().is_none());
        store
            .switch_active_session(&other, Some((&id, "draft")))
            .unwrap();
        store.update_session_title(&id, "edited").unwrap();
        let changes = store.take_history_changes().unwrap().unwrap();
        assert_eq!(changes.len(), 1);
        assert!(!changes[&id].messages && !changes[&id].runs);
        assert!(store.update_message("absent", "oops", &[]).is_err());
        store.set_scroll_anchor(&id, Some("20")).unwrap();
        assert!(store.take_history_changes().unwrap().unwrap().is_empty());

        let now = Utc::now();
        store
            .commit_message(&user_message(&id, "u", "test", now))
            .unwrap();
        store
            .append_message(&assistant_message(&id, "a", "echo", now))
            .unwrap();
        store
            .upsert_run(&RunState::with_id("run", &id, now))
            .unwrap();
        let changes = store.take_history_changes().unwrap().unwrap();
        assert!(changes[&id].messages && changes[&id].runs);
        store.update_message("a", "echo2", &[]).unwrap();
        let changes = store.take_history_changes().unwrap().unwrap();
        assert!(changes[&id].messages && !changes[&id].runs);
        store.truncate_for_regenerate(&id, "a").unwrap();
        let changes = store.take_history_changes().unwrap().unwrap();
        assert!(changes[&id].messages && changes[&id].runs);

        for _ in 0..40 {
            store.create_session("bulk").unwrap();
        }
        assert!(store.take_history_changes().unwrap().is_none());
        store.clear_history().unwrap();
        assert!(store.take_history_changes().unwrap().is_none());
    }

    #[test]
    fn history_search_orders_by_recent_activity_and_matches_title_and_body() {
        let store = Store::open_in_memory().unwrap();
        let t1 = ts("2026-12-30T09:00:00Z");
        let t2 = ts("2026-12-30T10:00:00Z");
        let t3 = ts("2026-12-30T11:00:00Z");
        let t4 = ts("2026-12-30T12:00:00Z");

        store
            .insert_session(&SessionInfo::with_id("s1", "FOF 论文综述", t1))
            .unwrap();
        store
            .insert_session(&SessionInfo::with_id("s2", "日常问答", t2))
            .unwrap();
        store
            .insert_session(&SessionInfo::with_id("s3", "FOF notes", t1))
            .unwrap();

        store
            .commit_message(&user_message(
                "s1",
                "m1",
                "FOF 绩效评价 performance review",
                t3,
            ))
            .unwrap();
        store
            .append_message(&user_message("s3", "m3", "unrelated footer", t2))
            .unwrap();
        store
            .append_message(&user_message(
                "s2",
                "m2",
                "contains 100% and a_b marker",
                t4,
            ))
            .unwrap();

        let mut run = RunState::with_id("r1", "s1", t3);
        run.status = RunStatus::Failed;
        store.upsert_run(&run).unwrap();

        let hits = store.search_sessions("fof").unwrap();
        let ids: Vec<&str> = hits.iter().map(|hit| hit.session.id.as_str()).collect();
        assert_eq!(ids, vec!["s1", "s3"]);
        assert!(hits[0].matched_title);
        assert_eq!(hits[0].matched_messages, 1);
        assert!(
            hits[0]
                .snippet
                .as_deref()
                .is_some_and(|snippet| snippet.contains("performance"))
        );
        assert_eq!(hits[0].latest_run_status, Some(RunStatus::Failed));
        assert!(hits[1].matched_title);
        assert_eq!(hits[1].matched_messages, 0);
        assert!(hits[1].snippet.is_none());
        assert!(hits[1].latest_run_status.is_none());

        let body_hits = store.search_sessions("performance").unwrap();
        assert_eq!(body_hits.len(), 1);
        assert_eq!(body_hits[0].session.id, "s1");
        assert!(!body_hits[0].matched_title);
        assert_eq!(body_hits[0].matched_messages, 1);

        // LIKE wildcards are treated literally.
        let percent_hits = store.search_sessions("100%").unwrap();
        assert_eq!(percent_hits.len(), 1);
        assert_eq!(percent_hits[0].session.id, "s2");
        let underscore_hits = store.search_sessions("a_b").unwrap();
        assert_eq!(underscore_hits.len(), 1);
        assert_eq!(underscore_hits[0].session.id, "s2");
        let wildcard_only = store.search_sessions("%").unwrap();
        assert_eq!(wildcard_only.len(), 1);
        assert_eq!(wildcard_only[0].session.id, "s2");
        assert!(store.search_sessions("100_").unwrap().is_empty());
        assert!(store.search_sessions("no-such-term").unwrap().is_empty());

        let all = store.search_sessions("   ").unwrap();
        let all_ids: Vec<&str> = all.iter().map(|hit| hit.session.id.as_str()).collect();
        assert_eq!(all_ids, vec!["s2", "s1", "s3"]);
        assert!(
            all.iter()
                .all(|hit| !hit.matched_title && hit.matched_messages == 0)
        );
        assert!(
            all[0]
                .snippet
                .as_deref()
                .is_some_and(|s| s.contains("100%"))
        );
        assert!(
            all[1]
                .snippet
                .as_deref()
                .is_some_and(|s| s.contains("performance"))
        );
        assert_eq!(all[2].snippet.as_deref(), Some("unrelated footer"));
    }

    #[test]
    fn draft_presence_uses_rust_trim_semantics_and_skips_missing_sessions() {
        let store = Store::open_in_memory().unwrap();
        let t = ts("2026-12-30T09:00:00Z");
        let visible = SessionInfo::with_id("visible", "visible", t);
        let unicode_ws = SessionInfo::with_id("unicode-ws", "unicode-ws", t);
        let spaces = SessionInfo::with_id("spaces", "spaces", t);
        let missing = SessionInfo::with_id("missing", "missing", t);
        for session in [&visible, &unicode_ws, &spaces, &missing] {
            store.insert_session(session).unwrap();
        }
        store.save_draft(&visible.id, "  real draft \n").unwrap();
        // Rust `trim` treats Unicode whitespace as blank; SQLite `trim` would not.
        store
            .save_draft(&unicode_ws.id, "\u{3000}\t\u{00a0}\r\n")
            .unwrap();
        store.save_draft(&spaces.id, "   ").unwrap();

        let presence = store
            .draft_presence(&[
                visible.id.clone(),
                unicode_ws.id.clone(),
                spaces.id.clone(),
                missing.id.clone(),
            ])
            .unwrap();
        assert_eq!(presence.get(&visible.id), Some(&true));
        assert_eq!(presence.get(&unicode_ws.id), Some(&false));
        assert_eq!(presence.get(&spaces.id), Some(&false));
        assert!(!presence.contains_key(&missing.id));
        assert!(store.draft_presence(&[]).unwrap().is_empty());
    }

    #[test]
    fn draft_presence_handles_large_session_id_batches() {
        let store = Store::open_in_memory().unwrap();
        let t = ts("2026-12-30T09:00:00Z");
        let mut ids = Vec::with_capacity(503);
        for index in 0..503 {
            let session = SessionInfo::with_id(format!("s-{index:03}"), "batch", t);
            store.insert_session(&session).unwrap();
            if index == 0 || index == 502 {
                store.save_draft(&session.id, "draft").unwrap();
            } else if index % 2 == 0 {
                store.save_draft(&session.id, " \t").unwrap();
            }
            ids.push(session.id);
        }
        let presence = store.draft_presence(&ids).unwrap();
        assert_eq!(presence.values().filter(|has| **has).count(), 2);
        assert_eq!(presence.get("s-000"), Some(&true));
        assert_eq!(presence.get("s-502"), Some(&true));
        assert_eq!(presence.get("s-001"), None);
        assert_eq!(presence.get("s-002"), Some(&false));
    }

    #[test]
    fn clear_history_vacuums_and_removes_plaintext() {
        let dir = TempDir::new();
        let path = dir.path.join("metis.db");
        let marker = "TOP-SECRET-MARKER-9f3a7c1e-DO-NOT-LEAK";

        {
            let store = Store::open(&path).unwrap();
            let session = store.create_session("Secret title").unwrap();
            store
                .commit_message(&user_message(
                    &session.id,
                    "m1",
                    &format!("secret content {marker} with padding padding padding"),
                    Utc::now(),
                ))
                .unwrap();
            store
                .save_draft(&session.id, &format!("draft {marker}"))
                .unwrap();
            store.set_active_session_id(Some(&session.id)).unwrap();
            store
                .upsert_run(&RunState::with_id("r1", &session.id, Utc::now()))
                .unwrap();
            store
                .upsert_tool_call(&ToolCallRecord::from_request(
                    &session.id,
                    "r1",
                    "t1",
                    "magpie",
                    "web_search",
                    format!("{{\"q\":\"{marker}\"}}"),
                    Utc::now(),
                ))
                .unwrap();
            store
                .insert_queued_message(
                    &QueuedMessage {
                        id: "q1".into(),
                        session_id: session.id.clone(),
                        position: 0,
                        content: format!("queued {marker}"),
                        created_at: Utc::now(),
                    },
                    true,
                )
                .unwrap();

            let summary = store.clear_history().unwrap();
            assert_eq!(
                summary,
                ClearSummary {
                    sessions: 1,
                    messages: 1,
                    drafts: 1,
                    runs: 1,
                    queued_messages: 1,
                    tool_calls: 1,
                }
            );
            assert!(store.list_sessions().unwrap().is_empty());
            assert!(store.get_active_session_id().unwrap().is_none());
            assert!(store.get_draft(&session.id).unwrap().is_none());
            assert!(store.list_messages(&session.id).unwrap().is_empty());
            assert!(store.list_queued_messages(&session.id).unwrap().is_empty());
            assert!(store.get_run("r1").unwrap().is_none());
            assert!(store.get_tool_call("t1").unwrap().is_none());
            assert!(!store.queue_is_paused(&session.id).unwrap());
        }

        let db_bytes = fs::read(&path).unwrap();
        assert!(!contains_bytes(&db_bytes, marker.as_bytes()));
        for suffix in ["-wal", "-shm"] {
            let sidecar = sidecar_path(&path, suffix);
            if sidecar.exists() {
                let bytes = fs::read(&sidecar).unwrap();
                assert!(
                    !contains_bytes(&bytes, marker.as_bytes()),
                    "marker survived in {suffix}"
                );
            }
        }
    }

    #[test]
    fn corrupt_empty_and_future_databases_are_rejected_without_replacement() {
        let dir = TempDir::new();

        let corrupt_path = dir.path.join("corrupt.db");
        let garbage =
            b"this is definitely not a sqlite database file, just garbage bytes repeated repeated";
        fs::write(&corrupt_path, garbage).unwrap();
        assert!(Store::open(&corrupt_path).is_err());
        assert!(Store::open(&corrupt_path).is_err());
        assert_eq!(fs::read(&corrupt_path).unwrap(), garbage);

        let empty_path = dir.path.join("empty.db");
        fs::write(&empty_path, b"").unwrap();
        let error = Store::open(&empty_path).unwrap_err();
        assert!(matches!(error, StoreError::InvalidData(_)));
        assert_eq!(fs::metadata(&empty_path).unwrap().len(), 0);

        let future_path = dir.path.join("future.db");
        {
            let conn = rusqlite::Connection::open(&future_path).unwrap();
            conn.execute_batch("CREATE TABLE sentinel (id INTEGER); PRAGMA user_version = 99;")
                .unwrap();
        }
        let error = Store::open(&future_path).unwrap_err();
        assert!(matches!(
            error,
            StoreError::UnsupportedSchemaVersion {
                found: 99,
                latest: LATEST_SCHEMA_VERSION
            }
        ));
        let conn = rusqlite::Connection::open(&future_path).unwrap();
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(user_version, 99);
        let sentinel: i64 = conn
            .query_row("SELECT COUNT(*) FROM sentinel", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sentinel, 0);
    }

    fn sample_image_attachment(
        id: &str,
        number: u32,
        reference: Option<(usize, usize)>,
    ) -> ImageAttachment {
        ImageAttachment {
            source: None,
            id: id.to_string(),
            number,
            mime_type: "image/png".to_string(),
            width: 64,
            height: 48,
            bytes: vec![0x89, b'P', b'N', b'G', number as u8, 0x42],
            reference: reference.map(|(start, end)| ImageReference { start, end }),
        }
    }

    #[test]
    fn draft_attachments_round_trip_replace_and_presence() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("images").unwrap();
        let content = "请对比 #图片1 和 #图片3";
        let first = content.find("#图片1").unwrap();
        let third = content.find("#图片3").unwrap();
        let attachments = vec![
            sample_image_attachment("a1", 1, Some((first, first + "#图片1".len()))),
            sample_image_attachment("a3", 3, Some((third, third + "#图片3".len()))),
        ];
        store
            .save_draft_with_attachments(&session.id, content, &attachments, 4)
            .unwrap();
        let draft = store.get_draft(&session.id).unwrap().unwrap();
        assert_eq!(draft.content, content);
        assert_eq!(draft.attachments, attachments);
        assert_eq!(draft.next_number, 4);

        let presence = store
            .draft_presence(std::slice::from_ref(&session.id))
            .unwrap();
        assert_eq!(presence.get(&session.id), Some(&true));

        // Only-image draft (content empty, attachment without reference).
        let only_image = vec![sample_image_attachment("a5", 5, None)];
        let saved = store
            .save_draft_with_attachments(&session.id, "", &only_image, 6)
            .unwrap();
        assert!(saved.content.is_empty());
        assert_eq!(saved.next_number, 6);
        let draft = store.get_draft(&session.id).unwrap().unwrap();
        assert_eq!(draft.attachments, only_image);
        assert_eq!(draft.attachments[0].reference, None);
        let presence = store
            .draft_presence(std::slice::from_ref(&session.id))
            .unwrap();
        assert_eq!(presence.get(&session.id), Some(&true));

        // Replacing with plain text removes stale attachment rows.
        store.save_draft(&session.id, "纯文本").unwrap();
        let draft = store.get_draft(&session.id).unwrap().unwrap();
        assert!(draft.attachments.is_empty());
        let conn = store.lock_conn();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM draft_attachments", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn message_attachments_round_trip_regenerate_truncate_and_clear() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session("msg-images").unwrap();
        let content = "#图片1 #图片3";
        let first = content.find("#图片1").unwrap();
        let third = content.find("#图片3").unwrap();
        let attachments = vec![
            sample_image_attachment("m1", 1, Some((first, first + "#图片1".len()))),
            sample_image_attachment("m3", 3, Some((third, third + "#图片3".len()))),
        ];
        let mut user = user_message(&session.id, "u1", content, ts("2026-12-30T10:00:00Z"));
        user.attachments = attachments.clone();
        store.commit_message(&user).unwrap();
        let assistant = assistant_message(
            &session.id,
            "assistant-r1",
            "answer",
            ts("2026-12-30T10:01:00Z"),
        );
        store.append_message(&assistant).unwrap();
        let listed = store.list_messages(&session.id).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].attachments, attachments);
        assert!(listed[1].attachments.is_empty());

        // Old sessions without attachments still list cleanly.
        let legacy = store.create_session("legacy").unwrap();
        let legacy_msg = user_message(&legacy.id, "l1", "plain", ts("2026-12-30T10:02:00Z"));
        store.commit_message(&legacy_msg).unwrap();
        assert!(
            store.list_messages(&legacy.id).unwrap()[0]
                .attachments
                .is_empty()
        );

        // Regenerating keeps the target user message's images and returns them.
        let truncated = store
            .truncate_for_regenerate(&session.id, "assistant-r1")
            .unwrap();
        assert_eq!(truncated.target_user_message.attachments, attachments);
        let remaining = store.list_messages(&session.id).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].attachments, attachments);

        store.clear_history().unwrap();
        let conn = store.lock_conn();
        let message_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM message_attachments", [], |row| {
                row.get(0)
            })
            .unwrap();
        let draft_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM draft_attachments", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!((message_rows, draft_rows), (0, 0));
    }

    #[test]
    fn v1_database_migrates_to_v3_preserving_existing_history_and_default_workspace() {
        let dir = TempDir::new();
        let path = dir.path.join("v1.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(crate::store::migrations::INITIAL_SCHEMA)
                .unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 1;
                 INSERT INTO sessions(id, title, created_at, updated_at)
                 VALUES ('s1', '旧会话', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO messages(id, session_id, seq, role, content, created_at)
                 VALUES ('m1', 's1', 1, 'user', '旧消息', '2026-01-01T00:00:00Z');
                 INSERT INTO drafts(session_id, content, updated_at)
                 VALUES ('s1', '旧草稿', '2026-01-01T00:00:00Z');",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let messages = store.list_messages("s1").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "旧消息");
        assert!(messages[0].attachments.is_empty());
        let draft = store.get_draft("s1").unwrap().unwrap();
        assert_eq!(draft.content, "旧草稿");
        assert!(draft.attachments.is_empty());
        assert_eq!(draft.next_number, 0);
        let session = store.get_session("s1").unwrap().unwrap();
        assert_eq!(
            session.workspace_root, None,
            "legacy sessions deserialize to the default workspace (NULL)"
        );
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].workspace_root, None);
        let hits = store.search_sessions("").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session.workspace_root, None);
    }

    #[test]
    fn session_workspace_root_persists_updates_and_survives_reopen() {
        let dir = TempDir::new();
        let path = dir.path.join("data").join("metis.db");
        let custom = dir.path.join("projects").join("alpha");
        let other = dir.path.join("projects").join("beta");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let session_id;
        {
            let store = Store::open(&path).unwrap();
            let mut session = SessionInfo::new("工作区持久化", ts("2026-01-01T00:00:00Z"));
            session.workspace_root = Some(custom.clone());
            session_id = session.id.clone();
            store.insert_session(&session).unwrap();
            assert_eq!(
                store
                    .get_session(&session_id)
                    .unwrap()
                    .unwrap()
                    .workspace_root,
                Some(custom.clone())
            );
            let listed = store.list_sessions().unwrap();
            assert_eq!(listed[0].workspace_root, Some(custom.clone()));
            assert_eq!(
                store.history_hits(&[]).unwrap()[0].session.workspace_root,
                Some(custom.clone())
            );
            store
                .append_message(&user_message(
                    &session_id,
                    "m-ws",
                    "工作区搜索词",
                    ts("2026-01-01T00:01:00Z"),
                ))
                .unwrap();
            let hits = store.search_sessions("工作区搜索词").unwrap();
            assert_eq!(hits[0].session.workspace_root, Some(custom.clone()));

            store
                .update_session_workspace(&session_id, Some(&other))
                .unwrap();
            assert_eq!(
                store
                    .get_session(&session_id)
                    .unwrap()
                    .unwrap()
                    .workspace_root,
                Some(other.clone())
            );
            store.update_session_workspace(&session_id, None).unwrap();
            assert_eq!(
                store
                    .get_session(&session_id)
                    .unwrap()
                    .unwrap()
                    .workspace_root,
                None
            );
            store
                .update_session_workspace(&session_id, Some(&custom))
                .unwrap();
            assert!(matches!(
                store.update_session_workspace("missing", Some(&custom)),
                Err(StoreError::SessionNotFound(_))
            ));
        }
        let reopened = Store::open(&path).unwrap();
        assert_eq!(
            reopened
                .get_session(&session_id)
                .unwrap()
                .unwrap()
                .workspace_root,
            Some(custom)
        );
    }
}
