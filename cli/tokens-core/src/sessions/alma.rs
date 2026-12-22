//! Alma desktop & server session usage parser.
//!
//! Alma (<https://alma.now/>) persists all chat threads and per-call token usage
//! in a single WAL-mode SQLite database named `chat_threads.db` under its user
//! data directory:
//! - macOS: `~/Library/Application Support/alma/chat_threads.db`
//! - Windows: `%APPDATA%\alma\chat_threads.db`
//! - Linux desktop: `$XDG_CONFIG_HOME/alma/chat_threads.db` (`~/.config/alma/chat_threads.db`)
//! - Linux `alma-server`: `$ALMA_DATA_DIR/chat_threads.db` or `$XDG_DATA_HOME/alma/chat_threads.db`
//!
//! Usage is recorded in two separate tables:
//! - `usage_records`: primary assistant replies linked to `chat_threads`
//! - `aux_usage_records`: auxiliary LLM calls (`subagent`, `tool`, title/memory)
//!
//! Both tables store inclusive counts: `input_tokens` includes
//! `cached_input_tokens` and `cache_write_input_tokens`, while `output_tokens`
//! includes `reasoning_tokens`. We split them into disjoint buckets with
//! [`split_inclusive_usage`].
//!
//! Only metadata and token-usage tables are queried; message text, prompts,
//! tool inputs/outputs, and provider API keys are never selected.

use super::utils::{
    file_modified_timestamp_ms_opt, open_readonly_sqlite, parse_timestamp_str, resolved_provider,
    split_inclusive_usage, sqlite_for_each_row_on,
};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tracing::warn;

const CLIENT_ID: &str = "alma";

#[derive(Debug, Default)]
struct ThreadMetadata {
    title: Option<String>,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
}

#[derive(Debug, Default)]
struct ProviderMetadata {
    provider_type: Option<String>,
    name: Option<String>,
}

fn non_blank(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

/// Strip Alma's `<provider_id>:` (or `plugin:<plugin>:<provider>:`) prefix
/// from a stored model identifier, returning the underlying model name and any
/// embedded provider hint.
fn parse_alma_model(raw_model: &str, raw_provider_id: Option<&str>) -> (String, Option<String>) {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }

    let explicit_provider = raw_provider_id.map(str::trim).filter(|s| !s.is_empty());
    let prefix = explicit_provider.or_else(|| trimmed.split_once(':').map(|(head, _)| head));

    let Some(prefix) = prefix else {
        return (trimmed.to_string(), None);
    };

    let Some(rest) = trimmed
        .strip_prefix(prefix)
        .and_then(|tail| tail.strip_prefix(':'))
    else {
        return (trimmed.to_string(), None);
    };

    if prefix.eq_ignore_ascii_case("plugin") {
        // `plugin:<plugin>:<provider>:<model>`
        let mut parts = rest.splitn(3, ':');
        let _plugin = parts.next();
        let plugin_provider = parts.next().map(str::trim).filter(|s| !s.is_empty());
        if let Some(model) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
            return (model.to_string(), plugin_provider.map(str::to_string));
        }
    }

    let rest = rest.trim();
    if rest.is_empty() {
        (trimmed.to_string(), None)
    } else {
        (rest.to_string(), Some(prefix.to_string()))
    }
}

fn resolve_alma_provider(
    raw_provider_id: Option<&str>,
    model_provider_hint: Option<&str>,
    model_id: &str,
    providers: &HashMap<String, ProviderMetadata>,
) -> String {
    let provider_id = raw_provider_id.map(str::trim).filter(|s| !s.is_empty());

    // Look up the `providers` table when present: Alma allows custom provider
    // IDs (e.g. UUIDs or presets) whose `type` column carries the actual vendor
    // (such as `anthropic`, `openai`, `google`, `openrouter`).
    if let Some(pid) = provider_id {
        if let Some(meta) = providers.get(pid) {
            if let Some(provider_type) = meta.provider_type.as_deref() {
                let lower = provider_type.to_ascii_lowercase();
                if !matches!(
                    lower.as_str(),
                    "custom" | "openai-compatible" | "openai_compatible" | "acp" | "plugin"
                ) {
                    return resolved_provider(Some(provider_type.to_string()), model_id, CLIENT_ID);
                }
            }
            if let Some(name) = meta.name.as_deref() {
                if !name.eq_ignore_ascii_case("custom") {
                    return resolved_provider(Some(name.to_string()), model_id, CLIENT_ID);
                }
            }
        }
    }

    let candidate = provider_id
        .filter(|pid| !pid.eq_ignore_ascii_case("plugin") && !pid.eq_ignore_ascii_case("custom"))
        .or(model_provider_hint)
        .map(str::to_string);

    resolved_provider(candidate, model_id, CLIENT_ID)
}

fn table_columns(db_path: &Path, conn: &Connection, table: &str) -> HashSet<String> {
    let mut columns = HashSet::new();
    let sql = format!("PRAGMA table_info({table})");
    sqlite_for_each_row_on(conn, db_path, &sql, None, &mut |row| {
        if let Ok(name) = row.get::<_, String>(1) {
            columns.insert(name);
        }
        Ok(())
    });
    columns
}

fn optional_col(columns: &HashSet<String>, col: &'static str) -> &'static str {
    if columns.contains(col) {
        col
    } else {
        "NULL"
    }
}

fn load_providers(db_path: &Path, conn: &Connection) -> HashMap<String, ProviderMetadata> {
    let cols = table_columns(db_path, conn, "providers");
    if !cols.contains("id") {
        return HashMap::new();
    }
    let type_col = optional_col(&cols, "type");
    let name_col = optional_col(&cols, "name");
    let sql = format!("SELECT id, {type_col}, {name_col} FROM providers");

    let mut providers = HashMap::new();
    sqlite_for_each_row_on(conn, db_path, &sql, None, &mut |row| {
        let id: String = row.get(0)?;
        if id.trim().is_empty() {
            return Ok(());
        }
        providers.insert(
            id,
            ProviderMetadata {
                provider_type: non_blank(row.get(1)?),
                name: non_blank(row.get(2)?),
            },
        );
        Ok(())
    });
    providers
}

fn load_thread_metadata(db_path: &Path, conn: &Connection) -> HashMap<String, ThreadMetadata> {
    let thread_cols = table_columns(db_path, conn, "chat_threads");
    if !thread_cols.contains("id") {
        return HashMap::new();
    }

    let workspace_cols = table_columns(db_path, conn, "workspaces");
    let has_workspace_join = thread_cols.contains("workspace_id")
        && workspace_cols.contains("id")
        && workspace_cols.contains("path");

    let title_expr = if thread_cols.contains("title") {
        "t.title"
    } else {
        "NULL"
    };
    let (workspace_expr, join_clause) = if has_workspace_join {
        ("w.path", "LEFT JOIN workspaces w ON w.id = t.workspace_id")
    } else {
        ("NULL", "")
    };

    let sql =
        format!("SELECT t.id, {title_expr}, {workspace_expr} FROM chat_threads t {join_clause}");
    let mut threads = HashMap::new();
    sqlite_for_each_row_on(conn, db_path, &sql, None, &mut |row| {
        let id: String = row.get(0)?;
        if id.trim().is_empty() {
            return Ok(());
        }
        let title = non_blank(row.get(1)?).filter(|t| t != "New Chat");
        let workspace_key = non_blank(row.get(2)?).and_then(|p| normalize_workspace_key(&p));
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

        threads.insert(
            id,
            ThreadMetadata {
                title,
                workspace_key,
                workspace_label,
            },
        );
        Ok(())
    });
    threads
}

fn parse_record_timestamp(
    timestamp: Option<&str>,
    created_at: Option<&str>,
    date: Option<&str>,
    fallback_ms: i64,
) -> i64 {
    for candidate in [timestamp, created_at].into_iter().flatten() {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            if let Some(ms) = parse_timestamp_str(trimmed) {
                return ms;
            }
        }
    }

    if let Some(date_str) = date.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(naive_date) = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
            if let Some(dt) = naive_date.and_hms_opt(0, 0, 0) {
                return dt.and_utc().timestamp_millis();
            }
        }
    }

    fallback_ms
}

struct AlmaDbContext<'a> {
    db_path: &'a Path,
    conn: &'a Connection,
    providers: HashMap<String, ProviderMetadata>,
    threads: HashMap<String, ThreadMetadata>,
    fallback_timestamp_ms: i64,
}

struct UsageTableSpec {
    table: &'static str,
    dedup_prefix: &'static str,
    has_purpose: bool,
}

fn parse_usage_table(
    ctx: &AlmaDbContext<'_>,
    spec: UsageTableSpec,
    messages: &mut Vec<UnifiedMessage>,
) {
    let table = spec.table;
    let dedup_prefix = spec.dedup_prefix;
    let has_purpose = spec.has_purpose;
    let db_path = ctx.db_path;
    let conn = ctx.conn;
    let providers = &ctx.providers;
    let threads = &ctx.threads;
    let fallback_timestamp_ms = ctx.fallback_timestamp_ms;
    let cols = table_columns(db_path, conn, table);
    if cols.is_empty() || !cols.contains("id") {
        return;
    }

    let thread_id_col = optional_col(&cols, "thread_id");
    let model_col = optional_col(&cols, "model");
    let provider_id_col = optional_col(&cols, "provider_id");
    let input_col = optional_col(&cols, "input_tokens");
    let output_col = optional_col(&cols, "output_tokens");
    let cached_col = optional_col(&cols, "cached_input_tokens");
    let cache_write_col = optional_col(&cols, "cache_write_input_tokens");
    let reasoning_col = optional_col(&cols, "reasoning_tokens");
    let timestamp_col = optional_col(&cols, "timestamp");
    let created_at_col = optional_col(&cols, "created_at");
    let date_col = optional_col(&cols, "date");
    let purpose_col = if has_purpose {
        optional_col(&cols, "purpose")
    } else {
        "NULL"
    };

    let sql = format!(
        "SELECT id, {thread_id_col}, {model_col}, {provider_id_col},          {input_col}, {output_col}, {cached_col}, {cache_write_col}, {reasoning_col},          {timestamp_col}, {created_at_col}, {date_col}, {purpose_col}          FROM {table}"
    );

    sqlite_for_each_row_on(conn, db_path, &sql, Some(table), &mut |row| {
        let Some(row_id) = non_blank(row.get::<_, Option<String>>(0)?) else {
            return Ok(());
        };
        let Some(raw_model) = non_blank(row.get::<_, Option<String>>(2)?) else {
            return Ok(());
        };

        let raw_provider_id = non_blank(row.get::<_, Option<String>>(3)?);
        let (model_id, model_provider_hint) =
            parse_alma_model(&raw_model, raw_provider_id.as_deref());
        if model_id.is_empty() {
            return Ok(());
        }

        let input_tokens = row.get::<_, Option<i64>>(4)?.unwrap_or(0);
        let output_tokens = row.get::<_, Option<i64>>(5)?.unwrap_or(0);
        let cached_input_tokens = row.get::<_, Option<i64>>(6)?.unwrap_or(0);
        let cache_write_input_tokens = row.get::<_, Option<i64>>(7)?.unwrap_or(0);
        let reasoning_tokens = row.get::<_, Option<i64>>(8)?.unwrap_or(0);

        let tokens = split_inclusive_usage(
            input_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            reasoning_tokens,
        );
        if tokens.total() <= 0 {
            return Ok(());
        }

        let timestamp_str = non_blank(row.get::<_, Option<String>>(9)?);
        let created_at_str = non_blank(row.get::<_, Option<String>>(10)?);
        let date_str = non_blank(row.get::<_, Option<String>>(11)?);
        let timestamp = parse_record_timestamp(
            timestamp_str.as_deref(),
            created_at_str.as_deref(),
            date_str.as_deref(),
            fallback_timestamp_ms,
        );

        let provider_id = resolve_alma_provider(
            raw_provider_id.as_deref(),
            model_provider_hint.as_deref(),
            &model_id,
            providers,
        );

        let thread_id = non_blank(row.get::<_, Option<String>>(1)?);
        let purpose = non_blank(row.get::<_, Option<String>>(12)?);

        let session_id = match (&thread_id, &purpose) {
            (Some(tid), _) => tid.clone(),
            (None, Some(purpose)) => format!("aux:{purpose}"),
            (None, None) => format!("{dedup_prefix}:{row_id}"),
        };

        let mut msg = UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            model_id,
            provider_id,
            session_id,
            timestamp,
            tokens,
            0.0,
            Some(format!("alma:{dedup_prefix}:{row_id}")),
        );

        if let Some(tid) = thread_id.as_deref() {
            if let Some(meta) = threads.get(tid) {
                msg.session_title = meta.title.clone();
                msg.workspace_key = meta.workspace_key.clone();
                msg.workspace_label = meta.workspace_label.clone();
            }
        }

        if let Some(purpose) = purpose {
            msg.agent = Some(format!("aux:{purpose}"));
        }

        messages.push(msg);
        Ok(())
    });
}

/// Parse Alma's `chat_threads.db` SQLite database into unified messages.
///
/// Opens the database read-only (compatible with WAL mode while Alma is
/// running) and reads both `usage_records` and `aux_usage_records`.
pub fn parse_alma_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    let conn = match open_readonly_sqlite(db_path) {
        Ok(conn) => conn,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                error = %err,
                "Failed to open Alma database"
            );
            return Vec::new();
        }
    };

    let ctx = AlmaDbContext {
        db_path,
        conn: &conn,
        providers: load_providers(db_path, &conn),
        threads: load_thread_metadata(db_path, &conn),
        fallback_timestamp_ms: file_modified_timestamp_ms_opt(db_path).unwrap_or(0),
    };
    let mut messages = Vec::new();

    parse_usage_table(
        &ctx,
        UsageTableSpec {
            table: "usage_records",
            dedup_prefix: "usage",
            has_purpose: false,
        },
        &mut messages,
    );
    parse_usage_table(
        &ctx,
        UsageTableSpec {
            table: "aux_usage_records",
            dedup_prefix: "aux",
            has_purpose: true,
        },
        &mut messages,
    );

    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_db() -> (TempDir, std::path::PathBuf, Connection) {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("chat_threads.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE providers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                type TEXT NOT NULL
            );
            CREATE TABLE workspaces (
                id TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                name TEXT NOT NULL
            );
            CREATE TABLE chat_threads (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace_id TEXT
            );
            CREATE TABLE usage_records (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                model TEXT,
                provider_id TEXT,
                date TEXT NOT NULL,
                input_tokens INTEGER DEFAULT 0,
                output_tokens INTEGER DEFAULT 0,
                cached_input_tokens INTEGER DEFAULT 0,
                cache_write_input_tokens INTEGER DEFAULT 0,
                reasoning_tokens INTEGER DEFAULT 0,
                total_tokens INTEGER DEFAULT 0,
                timestamp TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE aux_usage_records (
                id TEXT PRIMARY KEY,
                purpose TEXT NOT NULL,
                model TEXT,
                provider_id TEXT,
                thread_id TEXT,
                date TEXT NOT NULL,
                input_tokens INTEGER DEFAULT 0,
                output_tokens INTEGER DEFAULT 0,
                cached_input_tokens INTEGER DEFAULT 0,
                cache_write_input_tokens INTEGER DEFAULT 0,
                reasoning_tokens INTEGER DEFAULT 0,
                total_tokens INTEGER DEFAULT 0,
                timestamp TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            "#,
        )
        .unwrap();
        (dir, db_path, conn)
    }

    #[test]
    fn test_parse_alma_model_strips_provider_and_plugin_prefixes() {
        assert_eq!(
            parse_alma_model("anthropic:claude-sonnet-4-5", Some("anthropic")),
            (
                "claude-sonnet-4-5".to_string(),
                Some("anthropic".to_string())
            )
        );
        assert_eq!(
            parse_alma_model(
                "magpie:remote-magpie/auto/deepseek-v4.1-flash",
                Some("magpie")
            ),
            (
                "remote-magpie/auto/deepseek-v4.1-flash".to_string(),
                Some("magpie".to_string())
            )
        );
        assert_eq!(
            parse_alma_model("plugin:my-plugin:openai:gpt-5", Some("plugin")),
            ("gpt-5".to_string(), Some("openai".to_string()))
        );
        assert_eq!(parse_alma_model("gpt-5", None), ("gpt-5".to_string(), None));
    }

    #[test]
    fn test_parse_alma_sqlite_reads_usage_and_aux_tables_with_inclusive_split() {
        let (_dir, db_path, conn) = create_test_db();

        conn.execute(
            "INSERT INTO providers (id, name, type) VALUES (?1, ?2, ?3)",
            ["p-ant", "My Anthropic", "anthropic"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO providers (id, name, type) VALUES (?1, ?2, ?3)",
            ["magpie", "Magpie", "custom"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspaces (id, path, name) VALUES (?1, ?2, ?3)",
            ["ws-1", "/Users/dev/repos/tokens", "tokens"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_threads (id, title, workspace_id) VALUES (?1, ?2, ?3)",
            ["thread-1", "Build Alma parser", "ws-1"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO usage_records (id, message_id, thread_id, model, provider_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                "u-1",
                "m-1",
                "thread-1",
                "p-ant:claude-sonnet-4-5",
                "p-ant",
                "2026-12-21",
                10000_i64,
                500_i64,
                7000_i64,
                1000_i64,
                150_i64,
                10500_i64,
                "2026-12-21T10:00:00.000Z",
                "2026-12-21T10:00:01.000Z",
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO aux_usage_records (id, purpose, model, provider_id, thread_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            rusqlite::params![
                "a-1",
                "tool",
                "magpie:remote-magpie/auto/deepseek-v4.1-flash",
                "magpie",
                "",
                "2026-12-21",
                2000_i64,
                300_i64,
                1500_i64,
                0_i64,
                100_i64,
                2300_i64,
                "2026-12-21T10:05:00.000Z",
                "2026-12-21T10:05:00.000Z",
            ],
        )
        .unwrap();
        // Zero-token row should be skipped.
        conn.execute(
            "INSERT INTO usage_records (id, message_id, thread_id, model, provider_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0, 0, 0, ?7, ?7)",
            rusqlite::params![
                "u-zero",
                "m-zero",
                "thread-1",
                "p-ant:claude-sonnet-4-5",
                "p-ant",
                "2026-12-21",
                "2026-12-21T10:06:00.000Z",
            ],
        )
        .unwrap();
        drop(conn);

        let messages = parse_alma_sqlite(&db_path);
        assert_eq!(messages.len(), 2);

        let main = &messages[0];
        assert_eq!(main.client, "alma");
        assert_eq!(main.model_id, "claude-sonnet-4-5");
        assert_eq!(main.provider_id, "anthropic");
        assert_eq!(main.session_id, "thread-1");
        assert_eq!(main.session_title.as_deref(), Some("Build Alma parser"));
        assert_eq!(main.workspace_label.as_deref(), Some("tokens"));
        assert_eq!(main.dedup_key.as_deref(), Some("alma:usage:u-1"));
        assert_eq!(main.tokens.input, 2000);
        assert_eq!(main.tokens.cache_read, 7000);
        assert_eq!(main.tokens.cache_write, 1000);
        assert_eq!(main.tokens.output, 350);
        assert_eq!(main.tokens.reasoning, 150);
        assert_eq!(main.tokens.total(), 10500);

        let aux = &messages[1];
        assert_eq!(aux.client, "alma");
        assert_eq!(aux.model_id, "remote-magpie/auto/deepseek-v4.1-flash");
        assert_eq!(aux.provider_id, "magpie");
        assert_eq!(aux.session_id, "aux:tool");
        assert_eq!(aux.agent.as_deref(), Some("aux:tool"));
        assert_eq!(aux.dedup_key.as_deref(), Some("alma:aux:a-1"));
        assert_eq!(aux.tokens.input, 500);
        assert_eq!(aux.tokens.cache_read, 1500);
        assert_eq!(aux.tokens.cache_write, 0);
        assert_eq!(aux.tokens.output, 200);
        assert_eq!(aux.tokens.reasoning, 100);
        assert_eq!(aux.tokens.total(), 2300);
    }

    #[test]
    fn test_parse_alma_sqlite_handles_missing_aux_table_and_clamps_overflow() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("chat_threads.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE usage_records (
                id TEXT PRIMARY KEY,
                thread_id TEXT,
                model TEXT,
                provider_id TEXT,
                date TEXT NOT NULL,
                input_tokens INTEGER DEFAULT 0,
                output_tokens INTEGER DEFAULT 0,
                cached_input_tokens INTEGER DEFAULT 0,
                cache_write_input_tokens INTEGER DEFAULT 0,
                reasoning_tokens INTEGER DEFAULT 0,
                timestamp TEXT NOT NULL
            );
            INSERT INTO usage_records
                (id, thread_id, model, provider_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, timestamp)
            VALUES
                ('u-clamp', 't-1', 'openai:gpt-5', 'openai', '2026-12-20', 100, 50, 150, 20, 80, '2026-12-20T08:00:00Z');
            "#,
        )
        .unwrap();
        drop(conn);

        let messages = parse_alma_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.tokens.input, 0);
        assert_eq!(msg.tokens.cache_read, 100);
        assert_eq!(msg.tokens.cache_write, 0);
        assert_eq!(msg.tokens.output, 0);
        assert_eq!(msg.tokens.reasoning, 50);
        assert_eq!(msg.tokens.total(), 150);
    }

    #[test]
    fn test_parse_alma_sqlite_reads_wal_mode_database() {
        let (_dir, db_path, conn) = create_test_db();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute(
            "INSERT INTO usage_records (id, message_id, thread_id, model, provider_id, date, input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens, total_tokens, timestamp, created_at)
             VALUES ('u-wal', 'm-wal', 't-wal', 'openai:gpt-5', 'openai', '2026-12-21', 400, 100, 0, 0, 0, 500, '2026-12-21T12:00:00Z', '2026-12-21T12:00:00Z')",
            [],
        )
        .unwrap();
        // Keep the writer connection open to simulate a live running Alma instance.
        let messages = parse_alma_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 500);
        drop(conn);
    }
}
