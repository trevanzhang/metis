//! SQLite schema migrations driven by `PRAGMA user_version`.
//!
//! Every migration runs inside its own immediate transaction. A failed
//! migration is rolled back and reported as a structured error; an existing
//! database newer than this binary is rejected rather than downgraded.

use rusqlite::Connection;

use super::StoreError;

pub const LATEST_SCHEMA_VERSION: u32 = 4;

#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const INITIAL_SCHEMA: &str = r#"
CREATE TABLE app_state (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    scroll_anchor TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE messages (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    sources_json TEXT NOT NULL DEFAULT '[]',
    format_version INTEGER NOT NULL DEFAULT 1,
    provider_metadata_json TEXT,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, seq)
);
CREATE INDEX idx_messages_session_seq ON messages(session_id, seq);

CREATE TABLE drafts (
    session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE runs (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    status TEXT NOT NULL,
    last_seq INTEGER NOT NULL DEFAULT 0,
    error_message TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_runs_session_status ON runs(session_id, status);

CREATE TABLE queued_messages (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    content TEXT NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    UNIQUE(session_id, position)
);
CREATE INDEX idx_queued_messages_session_position
    ON queued_messages(session_id, position);

CREATE TABLE tool_calls (
    tool_call_id TEXT PRIMARY KEY NOT NULL,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    server_name TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    redacted_args TEXT NOT NULL,
    policy_decision TEXT,
    phase TEXT NOT NULL,
    verifiable INTEGER NOT NULL DEFAULT 0,
    summary TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX idx_tool_calls_run ON tool_calls(run_id);
"#;

/// Version 2: composer image attachments for messages and drafts. Existing
/// rows remain valid with zero attachments.
pub const IMAGE_ATTACHMENTS_SCHEMA: &str = r#"
ALTER TABLE drafts ADD COLUMN next_number INTEGER NOT NULL DEFAULT 0;

CREATE TABLE message_attachments (
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    attachment_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    number INTEGER NOT NULL,
    mime_type TEXT NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    ref_start INTEGER,
    ref_end INTEGER,
    bytes BLOB NOT NULL,
    PRIMARY KEY (message_id, attachment_id)
);
CREATE INDEX idx_message_attachments_message
    ON message_attachments(message_id, position);

CREATE TABLE draft_attachments (
    session_id TEXT NOT NULL REFERENCES drafts(session_id) ON DELETE CASCADE,
    attachment_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    number INTEGER NOT NULL,
    mime_type TEXT NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    ref_start INTEGER,
    ref_end INTEGER,
    bytes BLOB NOT NULL,
    PRIMARY KEY (session_id, attachment_id)
);
CREATE INDEX idx_draft_attachments_session
    ON draft_attachments(session_id, position);
"#;

/// Version 3: per-session workspace root. Existing rows keep `NULL`, which
/// resolves to the built-in default `~/.metis/workspace`.
pub const SESSION_WORKSPACE_SCHEMA: &str = r#"
ALTER TABLE sessions ADD COLUMN workspace_root TEXT;
"#;

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_schema",
        sql: INITIAL_SCHEMA,
    },
    Migration {
        version: 2,
        name: "image_attachments",
        sql: IMAGE_ATTACHMENTS_SCHEMA,
    },
    Migration {
        version: 3,
        name: "session_workspace",
        sql: SESSION_WORKSPACE_SCHEMA,
    },
    Migration {
        version: 4,
        name: "file_sources",
        sql: "ALTER TABLE message_attachments ADD COLUMN file_source TEXT;
              ALTER TABLE draft_attachments ADD COLUMN file_source TEXT;",
    },
];

pub fn current_version(conn: &Connection) -> Result<u32, StoreError> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|source| StoreError::Sqlite {
            operation: "read schema version",
            source,
        })?;
    u32::try_from(version).map_err(|_| StoreError::CorruptRow {
        table: "schema",
        detail: format!("negative user_version {version}"),
    })
}

/// Apply all migrations newer than the current `user_version`.
pub fn apply_migrations(conn: &mut Connection) -> Result<u32, StoreError> {
    let current = current_version(conn)?;
    if current > LATEST_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: current,
            latest: LATEST_SCHEMA_VERSION,
        });
    }

    let mut version = current;
    for migration in MIGRATIONS.iter().filter(|m| m.version > current) {
        let tx = conn.transaction().map_err(|source| StoreError::Migration {
            version: migration.version,
            name: migration.name,
            source,
        })?;
        tx.execute_batch(migration.sql)
            .map_err(|source| StoreError::Migration {
                version: migration.version,
                name: migration.name,
                source,
            })?;
        tx.pragma_update(None, "user_version", i64::from(migration.version))
            .map_err(|source| StoreError::Migration {
                version: migration.version,
                name: migration.name,
                source,
            })?;
        tx.commit().map_err(|source| StoreError::Migration {
            version: migration.version,
            name: migration.name,
            source,
        })?;
        version = migration.version;
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn applies_initial_schema_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(current_version(&conn).unwrap(), 0);
        assert_eq!(apply_migrations(&mut conn).unwrap(), 4);
        assert_eq!(current_version(&conn).unwrap(), 4);
        assert_eq!(apply_migrations(&mut conn).unwrap(), 4);
        assert_eq!(
            table_names(&conn),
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
    }

    #[test]
    fn rejects_newer_schema_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        let error = apply_migrations(&mut conn).unwrap_err();
        assert!(matches!(
            error,
            StoreError::UnsupportedSchemaVersion {
                found: 99,
                latest: LATEST_SCHEMA_VERSION
            }
        ));
    }
}
