//! MiniMax Code session parser.
//!
//! Supports both:
//! 1. Headless CLI streams captured via `tokens headless mcode`
//!    (`mcode exec --output-format stream-json` JSONL files under
//!    `<headless_root>/mcode/*.jsonl`), where assistant `message` events carry
//!    per-call usage and the trailing `exec.result` supplies model identity.
//! 2. Local desktop/runtime SQLite databases
//!    (`~/.minimax/v2/sqlite/runtime-state.sqlite`), where per-call usage is
//!    persisted in `local_runtime_token_usage`.
//!
//! When a turn carries a non-empty `turn_id`, the SQLite parser emits the same
//! `mcode:{session_id}:{turn_id}:{index}:{in}:{out}:{cache_read}:{cache_write}`
//! dedup key format as the headless stream parser so overlapping captures are
//! never double-counted.

use super::utils::{
    file_modified_timestamp_ms, lossy_lines, open_readonly_sqlite, resolved_provider,
    sqlite_for_each_row_on,
};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use crate::{provider_identity, TokenBreakdown};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashMap;
use std::io::BufReader;
use std::path::Path;
use tracing::warn;

const CUSTOM_PROVIDER_PREFIX: &str = "custom_provider:";

const SQLITE_USAGE_WITH_WORKSPACE_QUERY: &str = r#"
    SELECT
        u.id,
        u.session_id,
        u.agent_name,
        u.turn_id,
        u.model,
        u.ts,
        u.input_tokens,
        u.output_tokens,
        u.reasoning_tokens,
        u.cache_read_tokens,
        u.cache_write_tokens,
        u.cost_usd,
        COALESCE(
            NULLIF(TRIM(s.project_workspace_dir), ''),
            NULLIF(TRIM(s.workspace_dir), '')
        ) AS workspace_dir,
        COALESCE(s.is_default_workspace, 0) AS is_default_workspace
    FROM local_runtime_token_usage u
    LEFT JOIN local_runtime_sessions s ON s.session_id = u.session_id
    WHERE u.model IS NOT NULL
      AND TRIM(u.model) != ''
    ORDER BY u.session_id ASC, u.turn_id ASC, u.ts ASC, u.id ASC
"#;

const SQLITE_USAGE_FALLBACK_QUERY: &str = r#"
    SELECT
        id,
        session_id,
        agent_name,
        turn_id,
        model,
        ts,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cost_usd,
        NULL AS workspace_dir,
        0 AS is_default_workspace
    FROM local_runtime_token_usage
    WHERE model IS NOT NULL
      AND TRIM(model) != ''
    ORDER BY session_id ASC, turn_id ASC, ts ASC, id ASC
"#;

#[derive(Debug)]
struct PendingUsage {
    timestamp: i64,
    tokens: TokenBreakdown,
}

#[derive(Debug)]
struct SqliteUsageRow {
    id: i64,
    session_id: String,
    agent_name: Option<String>,
    turn_id: Option<String>,
    model: String,
    ts: i64,
    input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    cost_usd: Option<f64>,
    workspace_dir: Option<String>,
    is_default_workspace: i64,
}

pub(crate) struct McodeSqliteScan {
    pub messages: Vec<UnifiedMessage>,
    /// False when the SQLite store could not be opened or iteration ended
    /// prematurely, so callers keep the prefix for this run without caching it.
    pub complete: bool,
}

/// Parse one Tokens-captured MiniMax Code JSONL stream.
///
/// A partial stream without a model-bearing `exec.result` is deliberately
/// ignored. The token counts are still present in that case, but attributing
/// them to a guessed model could attach the wrong price.
pub fn parse_mcode_file(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let mut pending_by_turn: HashMap<String, Vec<PendingUsage>> = HashMap::new();
    let mut messages = Vec::new();

    // `lines().map_while(Result::ok)` ends the iteration at the first line that
    // is not valid UTF-8 rather than skipping it (#1031). That is worse here
    // than in most parsers: usage is buffered in `pending_by_turn` and only
    // flushed when the trailing `exec.result` is seen, so one stray byte
    // anywhere before it drops the whole capture to zero messages instead of
    // truncating a tail. `lossy_lines` keeps a bad byte local to its own line
    // and strips a leading BOM.
    for line in lossy_lines(BufReader::new(file)) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        match value.get("type").and_then(Value::as_str) {
            Some("message") => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let Some(turn_id) = message
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|turn| !turn.is_empty())
                else {
                    continue;
                };
                let Some(usage) = message.get("usage") else {
                    continue;
                };
                let tokens = tokens_from_usage(usage);
                if tokens.total() == 0 {
                    continue;
                }
                let timestamp = normalize_timestamp(
                    message
                        .get("timestamp")
                        .and_then(Value::as_i64)
                        .unwrap_or(fallback_timestamp),
                );
                if timestamp <= 0 {
                    continue;
                }
                pending_by_turn
                    .entry(turn_id.to_string())
                    .or_default()
                    .push(PendingUsage { timestamp, tokens });
            }
            Some("exec.result") => {
                let Some(turn_id) = value
                    .get("turnId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|turn| !turn.is_empty())
                else {
                    continue;
                };
                let Some(session_id) = value
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|session| !session.is_empty())
                else {
                    continue;
                };
                let Some(model) = value.get("model") else {
                    continue;
                };
                let Some(provider_id) = model
                    .get("providerId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|provider| !provider.is_empty())
                else {
                    continue;
                };
                let Some(model_id) = model
                    .get("modelId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                else {
                    continue;
                };
                let Some(pending) = pending_by_turn.remove(turn_id) else {
                    continue;
                };

                for (index, usage) in pending.into_iter().enumerate() {
                    let dedup_key = mcode_turn_dedup_key(session_id, turn_id, index, &usage.tokens);
                    let mut message = UnifiedMessage::new_with_dedup(
                        "mcode",
                        model_id,
                        provider_id,
                        session_id,
                        usage.timestamp,
                        usage.tokens,
                        0.0,
                        Some(dedup_key),
                    );
                    message.agent = Some("headless".to_string());
                    message.is_turn_start = index == 0;
                    messages.push(message);
                }
            }
            _ => {}
        }
    }

    messages
}

/// Parse per-call token usage from a MiniMax Code local runtime SQLite database
/// (`~/.minimax/v2/sqlite/runtime-state.sqlite`).
pub fn parse_mcode_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    scan_mcode_sqlite(db_path).messages
}

pub(crate) fn scan_mcode_sqlite(db_path: &Path) -> McodeSqliteScan {
    let conn = match open_readonly_sqlite(db_path) {
        Ok(conn) => conn,
        Err(err) => {
            if db_path.exists() {
                warn!(
                    db_path = %db_path.display(),
                    error = %err,
                    "Failed to open MiniMax Code runtime database"
                );
            }
            return McodeSqliteScan {
                messages: Vec::new(),
                complete: false,
            };
        }
    };

    if !has_usage_table(db_path, &conn) {
        return McodeSqliteScan {
            messages: Vec::new(),
            complete: true,
        };
    }

    let mut rows = Vec::new();
    let mut scan = sqlite_for_each_row_on(
        &conn,
        db_path,
        SQLITE_USAGE_WITH_WORKSPACE_QUERY,
        None,
        &mut |row| {
            rows.push(decode_sqlite_usage_row(row)?);
            Ok(())
        },
    );
    if !scan.prepared() {
        rows.clear();
        scan = sqlite_for_each_row_on(
            &conn,
            db_path,
            SQLITE_USAGE_FALLBACK_QUERY,
            Some("MiniMax Code usage"),
            &mut |row| {
                rows.push(decode_sqlite_usage_row(row)?);
                Ok(())
            },
        );
    }

    let mut turn_counts: HashMap<(String, String), usize> = HashMap::new();
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(message) = sqlite_row_to_message(row, &mut turn_counts) {
            messages.push(message);
        }
    }

    McodeSqliteScan {
        messages,
        complete: scan.completed(),
    }
}

fn has_usage_table(db_path: &Path, conn: &Connection) -> bool {
    match conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'local_runtime_token_usage'",
        [],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(_) => true,
        Err(rusqlite::Error::QueryReturnedNoRows) => false,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                error = %err,
                "Failed to probe MiniMax Code local_runtime_token_usage table"
            );
            false
        }
    }
}

fn decode_sqlite_usage_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SqliteUsageRow> {
    Ok(SqliteUsageRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        agent_name: row.get(2)?,
        turn_id: row.get(3)?,
        model: row.get(4)?,
        ts: row.get(5)?,
        input_tokens: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
        output_tokens: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
        reasoning_tokens: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
        cache_read_tokens: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
        cache_write_tokens: row.get::<_, Option<i64>>(10)?.unwrap_or(0),
        cost_usd: row.get(11)?,
        workspace_dir: row.get(12)?,
        is_default_workspace: row.get::<_, Option<i64>>(13)?.unwrap_or(0),
    })
}

fn sqlite_row_to_message(
    row: SqliteUsageRow,
    turn_counts: &mut HashMap<(String, String), usize>,
) -> Option<UnifiedMessage> {
    let session_id = row.session_id.trim();
    if session_id.is_empty() {
        return None;
    }

    let tokens = TokenBreakdown {
        input: row.input_tokens.max(0),
        output: row.output_tokens.max(0),
        cache_read: row.cache_read_tokens.max(0),
        cache_write: row.cache_write_tokens.max(0),
        reasoning: row.reasoning_tokens.max(0),
    };
    if tokens.total() == 0 {
        return None;
    }

    let timestamp = normalize_timestamp(row.ts);
    if timestamp <= 0 {
        return None;
    }

    let (provider_id, model_id) = resolve_sqlite_model_and_provider(&row.model)?;

    let turn_id = row
        .turn_id
        .as_deref()
        .map(str::trim)
        .filter(|turn| !turn.is_empty());

    let (dedup_key, is_turn_start) = match turn_id {
        Some(turn_id) => {
            let count = turn_counts
                .entry((session_id.to_string(), turn_id.to_string()))
                .or_insert(0);
            let index = *count;
            *count += 1;
            (
                mcode_turn_dedup_key(session_id, turn_id, index, &tokens),
                index == 0,
            )
        }
        None => (format!("mcode:sqlite:{session_id}:{}", row.id), false),
    };

    let reported_cost = row.cost_usd.filter(|cost| cost.is_finite() && *cost > 0.0);
    let mut message = UnifiedMessage::new_with_dedup(
        "mcode",
        model_id,
        provider_id,
        session_id,
        timestamp,
        tokens,
        reported_cost.unwrap_or(0.0),
        Some(dedup_key),
    );
    if reported_cost.is_some() {
        message.mark_provider_reported_cost();
    }
    message.agent = row
        .agent_name
        .as_deref()
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
        .map(str::to_string);
    message.is_turn_start = is_turn_start;

    if row.is_default_workspace == 0 {
        if let Some(workspace_key) = row
            .workspace_dir
            .as_deref()
            .and_then(normalize_workspace_key)
        {
            let workspace_label = workspace_label_from_key(&workspace_key);
            message.set_workspace(Some(workspace_key), workspace_label);
        }
    }

    Some(message)
}

/// Normalize a model string from `local_runtime_token_usage.model` into
/// `(provider_id, model_id)`.
///
/// MiniMax Code records bare model names (`MiniMax-M2.5`), `provider/model`
/// pairs (`minimax/MiniMax-M2.5`, `anthropic/claude-sonnet-4-5`), and custom
/// provider specs such as `custom_provider:<gateway>/<route>~<model>`.
fn resolve_sqlite_model_and_provider(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (is_custom_provider, spec) = match trimmed.strip_prefix(CUSTOM_PROVIDER_PREFIX) {
        Some(rest) => (true, rest.trim()),
        None => (false, trimmed),
    };
    if spec.is_empty() {
        return None;
    }

    let (raw_provider, raw_model) = match spec.split_once('/') {
        Some((provider, model)) => (Some(provider.trim()), model.trim()),
        None => (None, spec),
    };

    let model_id = strip_gateway_route_prefix(raw_model);
    if model_id.is_empty() {
        return None;
    }

    let provider_id = if is_custom_provider {
        // Custom provider slugs often name a local proxy or gateway rather than
        // the upstream model family; prefer model-based inference when known.
        provider_identity::inferred_provider_from_model(model_id)
            .map(str::to_string)
            .unwrap_or_else(|| {
                resolved_provider(raw_provider.map(str::to_string), model_id, "minimax")
            })
    } else {
        resolved_provider(raw_provider.map(str::to_string), model_id, "minimax")
    };

    Some((provider_id, model_id.to_string()))
}

fn strip_gateway_route_prefix(model: &str) -> &str {
    match model.rsplit_once('~') {
        Some((_, suffix)) if !suffix.trim().is_empty() => suffix.trim(),
        _ => model.trim(),
    }
}

fn mcode_turn_dedup_key(
    session_id: &str,
    turn_id: &str,
    index: usize,
    tokens: &TokenBreakdown,
) -> String {
    format!(
        "mcode:{session_id}:{turn_id}:{index}:{}:{}:{}:{}",
        tokens.input, tokens.output, tokens.cache_read, tokens.cache_write
    )
}

fn tokens_from_usage(usage: &Value) -> TokenBreakdown {
    TokenBreakdown {
        input: int_field(usage, "inputTokens"),
        output: int_field(usage, "outputTokens"),
        cache_read: int_field(usage, "cacheReadTokens"),
        cache_write: int_field(usage, "cacheWriteTokens"),
        reasoning: 0,
    }
}

fn int_field(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0).max(0)
}

fn normalize_timestamp(timestamp: i64) -> i64 {
    if timestamp > 0 && timestamp < 10_000_000_000 {
        timestamp.saturating_mul(1_000)
    } else {
        timestamp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn an_undecodable_byte_does_not_discard_the_rest_of_the_capture() {
        // `lines().map_while(Result::ok)` would end the iteration here, and
        // because usage is only flushed when `exec.result` is reached, the
        // whole capture would come back empty rather than merely truncated.
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(
            br#"{"type":"message","message":{"turnId":"turn-1","role":"assistant","timestamp":1786800000000,"usage":{"inputTokens":11,"outputTokens":3}}}"#,
        )
        .unwrap();
        file.write_all(b"\n").unwrap();
        // A projected event carrying a raw non-UTF-8 byte, before the result.
        file.write_all(br#"{"type":"message","message":{"note":""#)
            .unwrap();
        file.write_all(&[0xff]).unwrap();
        file.write_all(br#""}}"#).unwrap();
        file.write_all(b"\n").unwrap();
        file.write_all(
            br#"{"schemaVersion":1,"type":"exec.result","sessionId":"session-1","turnId":"turn-1","status":"succeeded","model":{"providerId":"minimax","modelId":"MiniMax-M2.5"},"durationMs":10}"#,
        )
        .unwrap();
        file.write_all(b"\n").unwrap();
        file.flush().unwrap();

        let messages = parse_mcode_file(file.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "MiniMax-M2.5");
        assert_eq!(messages[0].tokens.input, 11);
        assert_eq!(messages[0].tokens.output, 3);
    }

    #[test]
    fn pairs_authoritative_usage_with_the_final_model_identity() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"type":"message","message":{{"turnId":"turn-1","role":"assistant","timestamp":1786800000000,"usage":{{"totalTokens":24165,"inputTokens":20468,"outputTokens":46,"cacheReadTokens":3651}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"message","message":{{"turnId":"turn-1","role":"assistant","timestamp":1786800001000,"usage":{{"inputTokens":-10,"outputTokens":5,"cacheWriteTokens":7}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"schemaVersion":1,"type":"exec.result","sessionId":"session-1","turnId":"turn-1","status":"succeeded","model":{{"providerId":"minimax","modelId":"MiniMax-M2.5","variant":"fast"}},"durationMs":10}}"#
        )
        .unwrap();

        let messages = parse_mcode_file(file.path());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].client, "mcode");
        assert_eq!(messages[0].provider_id, "minimax");
        assert_eq!(messages[0].model_id, "MiniMax-M2.5");
        assert_eq!(messages[0].session_id, "session-1");
        assert_eq!(messages[0].tokens.input, 20_468);
        assert_eq!(messages[0].tokens.output, 46);
        assert_eq!(messages[0].tokens.cache_read, 3_651);
        assert_eq!(messages[0].agent.as_deref(), Some("headless"));
        assert!(messages[0].is_turn_start);
        assert_eq!(messages[1].tokens.input, 0);
        assert_eq!(messages[1].tokens.output, 5);
        assert_eq!(messages[1].tokens.cache_write, 7);
        assert!(!messages[1].is_turn_start);
    }

    #[test]
    fn ignores_partial_or_unattributed_streams() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "not json").unwrap();
        writeln!(
            file,
            r#"{{"type":"message","message":{{"turnId":"turn-1","role":"assistant","usage":{{"inputTokens":10}}}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"schemaVersion":1,"type":"exec.result","sessionId":"session-1","turnId":"turn-1","status":"succeeded","durationMs":10}}"#
        )
        .unwrap();

        assert!(parse_mcode_file(file.path()).is_empty());
    }

    fn create_mcode_sqlite_db(path: &Path, include_sessions: bool) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE local_runtime_token_usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                agent_name TEXT NOT NULL,
                framework_type TEXT NOT NULL,
                turn_id TEXT,
                model TEXT,
                ts INTEGER NOT NULL,
                input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                reasoning_tokens INTEGER NOT NULL,
                cache_read_tokens INTEGER NOT NULL,
                cache_write_tokens INTEGER NOT NULL,
                cost_usd REAL,
                raw TEXT
            );
            "#,
        )
        .unwrap();
        if include_sessions {
            conn.execute_batch(
                r#"
                CREATE TABLE local_runtime_sessions (
                    session_id TEXT PRIMARY KEY,
                    record_json TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    workspace_dir TEXT,
                    project_workspace_dir TEXT,
                    is_default_workspace INTEGER NOT NULL DEFAULT 0
                );
                "#,
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn sqlite_missing_database_returns_incomplete_empty() {
        let dir = tempfile::tempdir().unwrap();
        let scan = scan_mcode_sqlite(&dir.path().join("missing.sqlite"));
        assert!(scan.messages.is_empty());
        assert!(!scan.complete);
    }

    #[test]
    fn sqlite_without_usage_table_returns_complete_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("empty.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(conn);

        let scan = scan_mcode_sqlite(&db_path);
        assert!(scan.messages.is_empty());
        assert!(scan.complete);
    }

    #[test]
    fn sqlite_parses_usage_workspace_cost_and_custom_provider_models() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("runtime-state.sqlite");
        let conn = create_mcode_sqlite_db(&db_path, true);

        conn.execute(
            "INSERT INTO local_runtime_sessions (session_id, record_json, updated_at_ms, workspace_dir, project_workspace_dir, is_default_workspace) VALUES (?1, '{}', 1796888878619, ?2, ?3, ?4)",
            rusqlite::params![
                "mvs_proj",
                "/Users/alice/my-app",
                "/Users/alice/my-app",
                0_i64
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_sessions (session_id, record_json, updated_at_ms, workspace_dir, project_workspace_dir, is_default_workspace) VALUES (?1, '{}', 1796888878619, ?2, ?3, ?4)",
            rusqlite::params![
                "mvs_default",
                "/Users/alice/.minimax/sessions/mvs_default/workspace",
                "/Users/alice/.minimax/sessions/mvs_default/workspace",
                1_i64
            ],
        )
        .unwrap();

        // Turn with two calls, custom_provider gateway route, zero cost_usd -> Unknown cost_source.
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES (?1, ?2, 'pi-agent', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                "mvs_proj",
                "mavis",
                "turn-1",
                "custom_provider:magpie/trae-cn~minimax-m4-max",
                1_796_888_879_620_i64,
                24_544_i64,
                324_i64,
                12_i64,
                5_416_i64,
                0_i64,
                0.0_f64
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES (?1, ?2, 'pi-agent', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                "mvs_proj",
                "mavis",
                "turn-1",
                "minimax/MiniMax-M2.5",
                1_796_888_886_i64, // epoch seconds -> normalized to ms
                -5_i64,
                536_i64,
                0_i64,
                1_000_i64,
                50_i64,
                0.12_f64
            ],
        )
        .unwrap();
        // Default sandbox workspace should not attach workspace_key/label; NULL turn_id uses sqlite id key.
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES (?1, ?2, 'pi-agent', NULL, ?3, ?4, ?5, ?6, 0, 0, 0, NULL)",
            rusqlite::params![
                "mvs_default",
                "mavis",
                "MiniMax-M2.7",
                1_796_888_900_000_i64,
                100_i64,
                20_i64
            ],
        )
        .unwrap();
        // Zero-token row must be skipped.
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES ('mvs_proj', 'mavis', 'pi-agent', 'turn-zero', 'MiniMax-M2.5', 1796888900000, 0, 0, 0, 0, 0, 0.0)",
            [],
        )
        .unwrap();
        drop(conn);

        let scan = scan_mcode_sqlite(&db_path);
        assert!(scan.complete);
        let messages = scan.messages;
        assert_eq!(messages.len(), 3);

        let first = &messages[0];
        assert_eq!(first.client, "mcode");
        assert_eq!(first.session_id, "mvs_default");
        assert_eq!(first.provider_id, "minimax");
        assert_eq!(first.model_id, "MiniMax-M2.7");
        assert_eq!(first.workspace_key, None);
        assert_eq!(first.workspace_label, None);
        assert!(!first.is_turn_start);
        assert_eq!(
            first.dedup_key.as_deref(),
            Some("mcode:sqlite:mvs_default:3")
        );

        // `mvs_proj` rows sorted by (ts ASC, id ASC): 1_796_888_886s < 1_796_888_879_620ms in raw integer order,
        // so row with ts=1_796_888_886 comes first.
        let second = &messages[1];
        assert_eq!(second.session_id, "mvs_proj");
        assert_eq!(second.provider_id, "minimax");
        assert_eq!(second.model_id, "MiniMax-M2.5");
        assert_eq!(second.timestamp, 1_796_888_886_000);
        assert_eq!(second.tokens.input, 0);
        assert_eq!(second.tokens.output, 536);
        assert_eq!(second.tokens.cache_read, 1_000);
        assert_eq!(second.tokens.cache_write, 50);
        assert!((second.cost - 0.12).abs() < 1e-9);
        assert_eq!(
            second.cost_source,
            super::super::CostSource::ProviderReported
        );
        assert_eq!(second.workspace_key.as_deref(), Some("/Users/alice/my-app"));
        assert_eq!(second.workspace_label.as_deref(), Some("my-app"));
        assert!(second.is_turn_start);

        let third = &messages[2];
        assert_eq!(third.session_id, "mvs_proj");
        assert_eq!(third.provider_id, "minimax");
        assert_eq!(third.model_id, "minimax-m4-max");
        assert_eq!(third.tokens.input, 24_544);
        assert_eq!(third.tokens.output, 324);
        assert_eq!(third.tokens.reasoning, 12);
        assert_eq!(third.tokens.cache_read, 5_416);
        assert_eq!(third.cost, 0.0);
        assert_eq!(third.cost_source, super::super::CostSource::Unknown);
        assert_eq!(third.agent.as_deref(), Some("mavis"));
        assert!(!third.is_turn_start);
    }

    #[test]
    fn sqlite_falls_back_when_sessions_table_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("runtime-state.sqlite");
        let conn = create_mcode_sqlite_db(&db_path, false);
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES ('ses-1', 'mavis', 'pi-agent', 'turn-1', 'anthropic/claude-sonnet-4-5', 1796888879620, 500, 120, 0, 0, 0, NULL)",
            [],
        )
        .unwrap();
        drop(conn);

        let scan = scan_mcode_sqlite(&db_path);
        assert!(scan.complete);
        assert_eq!(scan.messages.len(), 1);
        assert_eq!(scan.messages[0].provider_id, "anthropic");
        assert_eq!(scan.messages[0].model_id, "claude-sonnet-4-5");
        assert_eq!(scan.messages[0].workspace_key, None);
    }

    #[test]
    fn sqlite_dedup_key_matches_headless_stream_for_same_turn() {
        let mut jsonl = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            jsonl,
            r#"{{"type":"message","message":{{"turnId":"turn-42","role":"assistant","timestamp":1796888879620,"usage":{{"inputTokens":1000,"outputTokens":250,"cacheReadTokens":300,"cacheWriteTokens":40}}}}}}"#
        )
        .unwrap();
        writeln!(
            jsonl,
            r#"{{"schemaVersion":1,"type":"exec.result","sessionId":"mvs_shared","turnId":"turn-42","status":"succeeded","model":{{"providerId":"minimax","modelId":"MiniMax-M2.5"}},"durationMs":10}}"#
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("runtime-state.sqlite");
        let conn = create_mcode_sqlite_db(&db_path, false);
        conn.execute(
            "INSERT INTO local_runtime_token_usage (session_id, agent_name, framework_type, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, cost_usd) VALUES ('mvs_shared', 'mavis', 'pi-agent', 'turn-42', 'minimax/MiniMax-M2.5', 1796888879620, 1000, 250, 0, 300, 40, 0.0)",
            [],
        )
        .unwrap();
        drop(conn);

        let headless_msgs = parse_mcode_file(jsonl.path());
        let sqlite_msgs = parse_mcode_sqlite(&db_path);
        assert_eq!(headless_msgs.len(), 1);
        assert_eq!(sqlite_msgs.len(), 1);
        assert_eq!(headless_msgs[0].dedup_key, sqlite_msgs[0].dedup_key);
    }

    #[test]
    fn resolve_sqlite_model_and_provider_handles_standard_and_custom_specs() {
        assert_eq!(
            resolve_sqlite_model_and_provider("custom_provider:magpie/trae-cn~minimax-m4-max"),
            Some(("minimax".to_string(), "minimax-m4-max".to_string()))
        );
        assert_eq!(
            resolve_sqlite_model_and_provider("custom_provider:my-proxy/claude-sonnet-4-5"),
            Some(("anthropic".to_string(), "claude-sonnet-4-5".to_string()))
        );
        assert_eq!(
            resolve_sqlite_model_and_provider("custom_provider:acme/proprietary-v1"),
            Some(("acme".to_string(), "proprietary-v1".to_string()))
        );
        assert_eq!(
            resolve_sqlite_model_and_provider("minimax/MiniMax-M2.5"),
            Some(("minimax".to_string(), "MiniMax-M2.5".to_string()))
        );
        assert_eq!(
            resolve_sqlite_model_and_provider("MiniMax-M2.7"),
            Some(("minimax".to_string(), "MiniMax-M2.7".to_string()))
        );
        assert_eq!(resolve_sqlite_model_and_provider("   "), None);
    }
}
