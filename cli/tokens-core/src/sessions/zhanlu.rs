//! Zhanlu (湛卢) session parser
//!
//! Parses messages from:
//! - SQLite database (all channels): `~/.local/share/zhanlu/zhanlu.db`, or
//!   `zhanlu-<channel>.db` for non-release channels.
//!
//! Zhanlu is an OpenCode fork: its database is OpenCode's SQLite schema
//! (v1 `message` + v2 `session_message` tables), so the parse itself lives in
//! [`super::opencode_schema`]; this module only declares the client identity
//! through `OpenCodeSchemaConfig::zhanlu`. There is no legacy JSON store.

use super::opencode_schema::{
    parse_opencode_schema_sqlite, rescan_opencode_schema_sqlite, scan_opencode_schema_sqlite,
    OpenCodeIncrementalState, OpenCodeSchemaConfig, OpenCodeSchemaScan,
};
use super::UnifiedMessage;
use std::path::Path;

/// Parse every assistant message in a Zhanlu SQLite database.
pub fn parse_zhanlu_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    parse_opencode_schema_sqlite(db_path, OpenCodeSchemaConfig::zhanlu())
}

/// Full scan that also records where a later scan can resume from.
pub(crate) fn scan_zhanlu_sqlite(db_path: &Path) -> OpenCodeSchemaScan {
    scan_opencode_schema_sqlite(db_path, OpenCodeSchemaConfig::zhanlu())
}

/// Resume from `cached_state`, reading only the rows that changed. `None`
/// means the caller has to fall back to [`scan_zhanlu_sqlite`].
pub(crate) fn rescan_zhanlu_sqlite(
    db_path: &Path,
    cached_state: &OpenCodeIncrementalState,
    cached_messages: Vec<UnifiedMessage>,
) -> Option<OpenCodeSchemaScan> {
    rescan_opencode_schema_sqlite(
        db_path,
        OpenCodeSchemaConfig::zhanlu(),
        cached_state,
        cached_messages,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use tempfile::TempDir;

    fn create_zhanlu_sqlite_db(db_path: &Path) -> Connection {
        let conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL
            );
            CREATE TABLE session (
                id TEXT PRIMARY KEY,
                directory TEXT NOT NULL,
                title TEXT
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_parse_zhanlu_sqlite_reads_assistant_rows_as_zhanlu_client() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("zhanlu.db");
        let conn = create_zhanlu_sqlite_db(&db_path);
        conn.execute(
            "INSERT INTO session (id, directory, title) VALUES (?1, ?2, ?3)",
            params!["ses-1", "/Users/me/project", "Zhanlu session"],
        )
        .unwrap();
        let data_json = r#"{
            "id": "msg-embedded-1",
            "sessionID": "ses-1",
            "role": "assistant",
            "modelID": "moma/glm-5.3",
            "providerID": "zhanlu",
            "cost": 0.25,
            "agent": "build",
            "tokens": {
                "input": 1000,
                "output": 200,
                "reasoning": 40,
                "cache": {"read": 500, "write": 100}
            },
            "time": {"created": 1790000000123.0, "completed": 1790000001000.0}
        }"#;
        conn.execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params!["msg-1", "ses-1", data_json],
        )
        .unwrap();
        drop(conn);

        let messages = parse_zhanlu_sqlite(&db_path);
        assert_eq!(messages.len(), 1);

        let msg = &messages[0];
        assert_eq!(msg.client, "zhanlu");
        assert_eq!(msg.session_id, "ses-1");
        assert_eq!(msg.model_id, "moma/glm-5.3");
        assert_eq!(msg.provider_id, "zhanlu");
        assert_eq!(msg.timestamp, 1_790_000_000_123);
        assert_eq!(msg.tokens.input, 1000);
        assert_eq!(msg.tokens.output, 200);
        assert_eq!(msg.tokens.reasoning, 40);
        assert_eq!(msg.tokens.cache_read, 500);
        assert_eq!(msg.tokens.cache_write, 100);
        assert_eq!(msg.cost, 0.25);
        assert_eq!(msg.agent.as_deref(), Some("Build"));
        assert_eq!(msg.dedup_key.as_deref(), Some("msg-embedded-1"));
    }

    #[test]
    fn test_parse_zhanlu_sqlite_skips_non_assistant_rows() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("zhanlu.db");
        let conn = create_zhanlu_sqlite_db(&db_path);
        conn.execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-user",
                "ses-1",
                r#"{
                    "role": "user",
                    "modelID": "moma/glm-5.3",
                    "providerID": "zhanlu",
                    "tokens": {"input": 10, "output": 0, "cache": {"read": 0, "write": 0}}
                }"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-assistant",
                "ses-1",
                r#"{
                    "role": "assistant",
                    "modelID": "moma/kimi-k3.1-pro",
                    "providerID": "zhanlu",
                    "cost": 0.5,
                    "tokens": {"input": 200, "output": 20, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                    "time": {"created": 1790000001000}
                }"#
            ],
        )
        .unwrap();
        drop(conn);

        let messages = parse_zhanlu_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "moma/kimi-k3.1-pro");
        assert_eq!(messages[0].client, "zhanlu");
    }

    #[test]
    fn test_parse_zhanlu_sqlite_returns_empty_for_missing_db() {
        let messages = parse_zhanlu_sqlite(Path::new("/nonexistent/zhanlu.db"));
        assert!(messages.is_empty());
    }
}
