//! New API's PostgreSQL consume log.
//!
//! [New API](https://github.com/QuantumNous/new-api) (the maintained tree of
//! calciumion/new-api) stores one billed request per row in `public.logs`.
//! `type = 2` is a consume log (`LogTypeConsume` in `model/log.go`). `created_at`
//! is Unix seconds. `prompt_tokens` and `completion_tokens` are columns.
//! Cache counts live in the JSON `other` column: `cache_tokens` is cache read,
//! and `cache_write_tokens` is the normalized cache-creation total (the 5-minute
//! plus 1-hour split when those fields exist, otherwise `cache_creation_tokens`).
//!
//! `service/text_quota.go` logs `summary.PromptTokens`, which is the upstream
//! `usage.PromptTokens`. For the OpenAI semantic that total already includes
//! cached tokens, and `cache_tokens` is not larger than `prompt_tokens`. Input
//! is `prompt_tokens` minus that cache read, and minus cache creation when the
//! remainder covers it. OpenAI cache-write figures can overlap the cached prefix
//! and exceed `prompt_tokens`; the overflow is not extra input. For the
//! Anthropic semantic (`other.usage_semantic == "anthropic"`, or `other.claude`
//! when the semantic is absent) `prompt_tokens` is fresh input only, so cache
//! stays beside it. A missing semantic with `cache_tokens` larger than
//! `prompt_tokens` is the same exclusive shape (older Claude rows).
//!
//! `quota_data` is an hourly rollup of these same consume rows, written only
//! when data export is enabled. Reading it as well would count each request
//! twice and drop the prompt/completion split, so this parser does not.
//!
//! `quota` is the gateway's internal billing unit. The currency size
//! (`QuotaPerUnit`) and group ratios are deployment settings, so cost is left
//! for the shared model catalog instead of treating quota as dollars.
//!
//! The database is on a server. Scanning is opt-in: set `TOKENS_NEW_API_CONFIG`
//! to an absolute JSON file with a required positive `user_id` (the gateway
//! account, not the PostgreSQL login). There is no all-users mode.
//! Submission stays opt-in too, because gateway
//! traffic can duplicate a client Tokens already counts.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::UnifiedMessage;
use crate::{provider_identity, ClientId, TokenBreakdown};

const CONFIG_ENV: &str = "TOKENS_NEW_API_CONFIG";
const PSQL_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ROW_BYTES: usize = 1024 * 1024;
const MAX_LEDGER_BYTES: usize = 256 * 1024 * 1024;
const MAX_LEDGER_ROWS: usize = 1_000_000;
/// Consume logs only. `2` is `LogTypeConsume`; other `logs.type` values are
/// top-ups, errors, refunds, and admin events with no usage to count.
/// The placeholder is replaced only with a validated positive i64, never
/// interpolated configuration text. `--command` does not expand psql variables.
const LEDGER_QUERY: &str = r#"
SELECT CASE WHEN octet_length(row_to_json(usage_row)::text) < {max_row_bytes}
            THEN row_to_json(usage_row)::text
            ELSE '{"oversized_row":true}' END
FROM (
    SELECT id, user_id, created_at, nullif(btrim(model_name), '') AS model_name,
           prompt_tokens, completion_tokens, nullif(btrim(token_name), '') AS token_name,
           other
    FROM public.logs
    WHERE type = 2 AND user_id = {user_id}
    ORDER BY id
) AS usage_row;
"#;

const SSL_MODES: &[&str] = &[
    "disable",
    "allow",
    "prefer",
    "require",
    "verify-ca",
    "verify-full",
];

#[derive(Deserialize)]
struct NewApiConfig {
    user_id: i64,
    database: DatabaseConfig,
}

#[derive(Deserialize)]
struct DatabaseConfig {
    host: String,
    port: u16,
    user: String,
    dbname: String,
    password: Option<String>,
    sslmode: Option<String>,
}

#[derive(Deserialize)]
struct UsageRow {
    id: i64,
    user_id: i64,
    created_at: i64,
    model_name: Option<String>,
    prompt_tokens: i64,
    completion_tokens: i64,
    token_name: Option<String>,
    other: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UsageSemantic {
    /// `prompt_tokens` includes cache reads, and cache creation when it fits.
    OpenAi,
    /// `prompt_tokens` is fresh input. Cache is stored only in `other`.
    Anthropic,
}

struct CacheCounts {
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
    semantic: UsageSemantic,
}

struct Accounted {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cache_write_1h: i64,
}

fn json_token_count(value: &Value, key: &str) -> Result<i64, ()> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(number)) => {
            if let Some(count) = number.as_i64() {
                if count < 0 {
                    return Err(());
                }
                return Ok(count);
            }
            if let Some(count) = number.as_u64() {
                return i64::try_from(count).map_err(|_| ());
            }
            let Some(count) = number.as_f64() else {
                return Err(());
            };
            if count.is_finite() && count >= 0.0 && count.fract() == 0.0 && count <= i64::MAX as f64
            {
                Ok(count as i64)
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

fn cache_counts(other: Option<&str>) -> Result<CacheCounts, ()> {
    let Some(raw) = other.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(CacheCounts {
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            semantic: UsageSemantic::OpenAi,
        });
    };
    let value: Value = serde_json::from_str(raw).map_err(|_| ())?;
    if !value.is_object() {
        return Err(());
    }

    let cache_read = json_token_count(&value, "cache_tokens")?;
    let explicit_write = json_token_count(&value, "cache_write_tokens")?;
    let creation = json_token_count(&value, "cache_creation_tokens")?;
    let five_minute = json_token_count(&value, "cache_creation_tokens_5m")?;
    let one_hour = json_token_count(&value, "cache_creation_tokens_1h")?;
    // `cache_write_tokens` already includes the 5m/1h split. Adding
    // `cache_creation_tokens` or the split again would count those writes twice.
    let cache_write = if explicit_write > 0 {
        explicit_write
    } else if creation > 0 {
        creation
    } else {
        five_minute.checked_add(one_hour).ok_or(())?
    };
    let cache_write_1h = one_hour.min(cache_write);
    let semantic = match value.get("usage_semantic").and_then(Value::as_str) {
        Some("anthropic") => UsageSemantic::Anthropic,
        Some("openai") => UsageSemantic::OpenAi,
        _ if value.get("claude").and_then(Value::as_bool) == Some(true) => UsageSemantic::Anthropic,
        _ => UsageSemantic::OpenAi,
    };

    Ok(CacheCounts {
        cache_read,
        cache_write,
        cache_write_1h,
        semantic,
    })
}

fn account_tokens(
    prompt_tokens: i64,
    completion_tokens: i64,
    cache: CacheCounts,
) -> Result<Accounted, ()> {
    if prompt_tokens < 0 || completion_tokens < 0 {
        return Err(());
    }
    let (input, cache_read, cache_write) = match cache.semantic {
        UsageSemantic::Anthropic => (prompt_tokens, cache.cache_read, cache.cache_write),
        UsageSemantic::OpenAi if cache.cache_read > prompt_tokens => {
            // Inclusive OpenAI rows cannot have more cache reads than
            // `prompt_tokens`. This is an older exclusive Claude row that
            // never stored `usage_semantic`.
            (prompt_tokens, cache.cache_read, cache.cache_write)
        }
        UsageSemantic::OpenAi => {
            let fresh = prompt_tokens - cache.cache_read;
            if cache.cache_write <= fresh {
                (
                    fresh - cache.cache_write,
                    cache.cache_read,
                    cache.cache_write,
                )
            } else if cache.cache_read == 0 {
                // The write is larger than `prompt_tokens`, so the prompt is
                // the overlapping part of that write rather than a second copy.
                (0, 0, cache.cache_write)
            } else {
                // The overflow overlaps the cached prefix. Count only the
                // portion that was inside `prompt_tokens`.
                (0, cache.cache_read, fresh)
            }
        }
    };

    Ok(Accounted {
        input,
        output: completion_tokens,
        cache_read,
        cache_write,
        cache_write_1h: cache.cache_write_1h.min(cache_write),
    })
}

impl UsageRow {
    fn into_message(self) -> Result<Option<UnifiedMessage>, String> {
        let cache = cache_counts(self.other.as_deref())
            .map_err(|_| format!("inconsistent token counts in New API log {}", self.id))?;
        let accounted = account_tokens(self.prompt_tokens, self.completion_tokens, cache)
            .map_err(|_| format!("inconsistent token counts in New API log {}", self.id))?;
        if accounted.input == 0
            && accounted.output == 0
            && accounted.cache_read == 0
            && accounted.cache_write == 0
        {
            return Ok(None);
        }
        let Some(timestamp) = self
            .created_at
            .checked_mul(1000)
            .filter(|timestamp| *timestamp > 0)
        else {
            return Err(format!("invalid timestamp in New API log {}", self.id));
        };

        let model_id = self
            .model_name
            .filter(|model| !model.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let provider_id = provider_identity::inferred_provider_from_model(&model_id)
            .unwrap_or(ClientId::NewApi.as_str())
            .to_string();
        let session_id = self.token_name.unwrap_or_default();

        let tokens = TokenBreakdown {
            input: accounted.input,
            output: accounted.output,
            cache_read: accounted.cache_read,
            cache_write: accounted.cache_write,
            reasoning: 0,
        };
        let mut message = UnifiedMessage::new_with_dedup(
            ClientId::NewApi.as_str(),
            model_id,
            provider_id,
            session_id,
            timestamp,
            tokens,
            0.0,
            Some(format!("new-api:{}", self.id)),
        );
        message.cache_write_1h = accounted.cache_write_1h;
        Ok(Some(message))
    }
}

fn parse_ledger_stream(
    mut reader: impl BufRead,
    user_id: i64,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut messages = Vec::new();
    let mut line = Vec::new();
    let mut total_bytes = 0;
    let mut rows = 0;
    loop {
        line.clear();
        // `read_line`/`lines` alone would allocate an unbounded buffer before
        // a newline. Cap the read itself, not just its eventual result.
        let read = reader
            .by_ref()
            .take((MAX_ROW_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
            .map_err(|error| format!("cannot read the New API usage ledger ({})", error.kind()))?;
        if read == 0 {
            return Ok(messages);
        }
        total_bytes += read;
        rows += 1;
        if read > MAX_ROW_BYTES || total_bytes > MAX_LEDGER_BYTES || rows > MAX_LEDGER_ROWS {
            return Err("the New API usage ledger exceeds the safe scan limits".into());
        }
        let text = std::str::from_utf8(&line)
            .map_err(|_| "the New API usage ledger did not return UTF-8".to_string())?;
        if text.trim().is_empty() {
            continue;
        }
        let row: UsageRow = serde_json::from_str(text)
            .map_err(|_| "invalid JSON row from the New API usage ledger".to_string())?;
        // Defense in depth: a broken query or unexpected executable cannot
        // turn the scoped scan into an all-users submission.
        if row.user_id != user_id {
            return Err("the New API usage ledger returned a different user_id".into());
        }
        if let Some(message) = row.into_message()? {
            messages.push(message);
        }
    }
}

#[cfg(test)]
fn parse_ledger(text: &str) -> Result<Vec<UnifiedMessage>, String> {
    parse_ledger_stream(std::io::Cursor::new(text), 7)
}

fn run_psql_with_timeout(
    command: &mut Command,
    timeout: Duration,
    user_id: i64,
) -> Result<Vec<UnifiedMessage>, String> {
    // Kill the entire psql process group on Unix so a wrapper/descendant
    // holding stdout open cannot defeat the deadline or leak a blocked reader.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            format!(
                "cannot start psql for the New API usage ledger ({})",
                error.kind()
            )
        })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "cannot capture psql stdout for the New API usage ledger".to_string())?;
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        // Only parsed messages survive each row. Raw JSON, including `other`,
        // is discarded immediately. Total input and row caps bound the result.
        let result = parse_ledger_stream(BufReader::new(stdout), user_id);
        let _ = sender.send(result);
    });

    let deadline = Instant::now() + timeout;
    let result = (|| {
        let mut messages = None;
        loop {
            if Instant::now() >= deadline {
                return Err(format!(
                    "psql timed out after {}s while reading the New API usage ledger",
                    timeout.as_secs()
                ));
            }
            let status = child.try_wait().map_err(|error| {
                format!(
                    "cannot wait for psql while reading the New API usage ledger ({})",
                    error.kind()
                )
            })?;
            if let Some(status) = status {
                if !status.success() {
                    return Err(format!(
                        "psql could not read the New API usage ledger ({status})"
                    ));
                }
            }
            if messages.is_some() {
                if status.is_some() {
                    return Ok(messages.take().unwrap());
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            match receiver.recv_timeout(wait) {
                Ok(result) => messages = Some(result?),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("psql stdout reader thread stopped unexpectedly".into());
                }
            }
        }
    })();
    if result.is_err() {
        #[cfg(unix)]
        // SAFETY: the child was started in its own process group; the negative
        // pid targets only that group, not the caller's process group.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    // Do not unconditionally join: EOF itself is covered by the deadline,
    // even if a wrapper on a non-Unix platform keeps the pipe open.
    result
}

fn field(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        None
    } else {
        Some(trimmed)
    }
}

fn read_ledger(config_path: &Path) -> Result<Vec<UnifiedMessage>, String> {
    if !config_path.is_absolute() {
        return Err(format!(
            "{CONFIG_ENV} must point to an absolute config.json path"
        ));
    }
    let text = std::fs::read_to_string(config_path)
        .map_err(|error| format!("cannot read the New API configuration ({})", error.kind()))?;
    let config: NewApiConfig = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| "cannot decode the New API database configuration".to_string())?;
    if config.user_id <= 0 {
        return Err("the New API configuration needs a positive integer user_id".into());
    }
    let query = LEDGER_QUERY
        .replace("{user_id}", &config.user_id.to_string())
        .replace("{max_row_bytes}", &MAX_ROW_BYTES.to_string());
    let db = config.database;
    let Some(host) = field(&db.host) else {
        return Err("the New API database configuration needs host, port, user and dbname".into());
    };
    let Some(user) = field(&db.user) else {
        return Err("the New API database configuration needs host, port, user and dbname".into());
    };
    let Some(dbname) = field(&db.dbname) else {
        return Err("the New API database configuration needs host, port, user and dbname".into());
    };
    if db.port == 0 {
        return Err("the New API database configuration needs host, port, user and dbname".into());
    }
    let sslmode = match db.sslmode.as_deref() {
        None => None,
        Some(mode) => {
            let mode = mode.trim();
            if !SSL_MODES.contains(&mode) {
                return Err(
                    "the New API database sslmode must be disable, allow, prefer, require, verify-ca, or verify-full"
                        .into(),
                );
            }
            Some(mode.to_string())
        }
    };
    let password = match db.password.as_deref() {
        Some(password) => match field(password) {
            Some(password) => Some(password.to_string()),
            None if password.trim().is_empty() => None,
            None => {
                return Err("the New API database password contains unsupported characters".into());
            }
        },
        None => None,
    };

    let psql_name = if cfg!(windows) { "psql.exe" } else { "psql" };
    let bundled = config_path
        .with_file_name("pgsql")
        .join("bin")
        .join(psql_name);
    let psql = if bundled.is_file() {
        bundled
    } else {
        PathBuf::from(psql_name)
    };
    let mut command = Command::new(psql);
    command
        .args(["-X", "-w", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1"])
        // psql/libpq otherwise buffers the entire result before printing it.
        // The SQL size guard bounds each fetched row as well; an oversized
        // row becomes a deliberately invalid UsageRow, failing the whole scan.
        .args(["-v", "FETCH_COUNT=100"])
        .args(["--command", &query])
        .env_remove("PGHOSTADDR")
        .env_remove("PGSERVICE")
        .env_remove("PGPASSWORD")
        .env_remove("PGSSLMODE")
        .env("PGHOST", host)
        .env("PGPORT", db.port.to_string())
        .env("PGUSER", user)
        .env("PGDATABASE", dbname)
        .env("PGCLIENTENCODING", "UTF8")
        .env("PGCONNECT_TIMEOUT", "5")
        .env(
            "PGOPTIONS",
            "-c default_transaction_read_only=on -c statement_timeout=15000",
        );
    if let Some(password) = password {
        command.env("PGPASSWORD", password);
    }
    if let Some(sslmode) = sslmode {
        command.env("PGSSLMODE", sslmode);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    run_psql_with_timeout(&mut command, PSQL_TIMEOUT, config.user_id)
}

pub(crate) fn scan(use_env_roots: bool) -> Vec<UnifiedMessage> {
    if !use_env_roots {
        return Vec::new();
    }
    let Some(config_path) = std::env::var_os(CONFIG_ENV).filter(|value| !value.is_empty()) else {
        return Vec::new();
    };
    match read_ledger(Path::new(&config_path)) {
        Ok(messages) => messages,
        Err(error) => {
            tracing::warn!("Cannot scan New API usage: {error}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        id: i64,
        prompt: i64,
        completion: i64,
        other: &str,
        model: &str,
        token_name: &str,
    ) -> String {
        serde_json::json!({
            "id": id,
            "user_id": 7,
            "created_at": 1_796_578_200_i64,
            "model_name": model,
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "token_name": token_name,
            "other": other,
        })
        .to_string()
    }

    #[test]
    fn ledger_query_reads_consume_logs_and_not_the_hourly_rollup() {
        assert!(LEDGER_QUERY.contains("FROM public.logs"));
        assert!(LEDGER_QUERY.contains("WHERE type = 2 AND user_id = {user_id}"));
        assert!(
            LEDGER_QUERY.contains("octet_length(row_to_json(usage_row)::text) < {max_row_bytes}")
        );
        assert!(!LEDGER_QUERY.contains("quota_data"));
        assert!(!LEDGER_QUERY.contains("username"));
        assert!(!LEDGER_QUERY.contains("content"));
        assert!(!LEDGER_QUERY.to_lowercase().contains(" password"));
    }

    #[test]
    fn subtracts_cache_reads_included_in_openai_prompt_tokens() {
        let other = r#"{"cache_tokens":70,"cache_write_tokens":10,"cache_creation_tokens":10,"usage_semantic":"openai"}"#;
        let messages = parse_ledger(&row(42, 100, 12, other, "gpt-4o", "editor")).unwrap();
        let msg = &messages[0];
        assert_eq!(msg.client, "new-api");
        assert_eq!(msg.provider_id, "openai");
        assert_eq!(msg.model_id, "gpt-4o");
        assert_eq!(msg.timestamp, 1_796_578_200_000);
        assert_eq!(msg.tokens.input, 20);
        assert_eq!(msg.tokens.output, 12);
        assert_eq!(msg.tokens.cache_read, 70);
        assert_eq!(msg.tokens.cache_write, 10);
        assert_eq!(msg.tokens.total(), 112);
        assert_eq!(msg.dedup_key.as_deref(), Some("new-api:42"));
        assert_eq!(msg.session_id, "editor");
        assert_eq!(msg.cost, 0.0);
    }

    #[test]
    fn keeps_anthropic_cache_beside_fresh_prompt_tokens() {
        let other = r#"{"usage_semantic":"anthropic","claude":true,"cache_tokens":589733,"cache_creation_tokens":1088,"cache_write_tokens":1088,"cache_creation_tokens_5m":1000,"cache_creation_tokens_1h":88}"#;
        let messages = parse_ledger(&row(7, 2, 5, other, "claude-sonnet-4-5", "")).unwrap();
        let msg = &messages[0];
        assert_eq!(msg.provider_id, "anthropic");
        assert_eq!(msg.tokens.input, 2);
        assert_eq!(msg.tokens.cache_read, 589_733);
        assert_eq!(msg.tokens.cache_write, 1088);
        assert_eq!(msg.cache_write_1h, 88);
        assert_eq!(msg.tokens.output, 5);
        assert_eq!(msg.session_id, "");
        assert_eq!(msg.tokens.total(), 2 + 5 + 589_733 + 1088);
    }

    #[test]
    fn treats_a_claude_flag_without_usage_semantic_as_fresh_input() {
        let other = r#"{"claude":true,"cache_tokens":70,"cache_creation_tokens":10}"#;
        let messages = parse_ledger(&row(3, 100, 4, other, "claude-haiku-4-5", "api")).unwrap();
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].tokens.cache_read, 70);
        assert_eq!(messages[0].tokens.cache_write, 10);
    }

    #[test]
    fn treats_cache_reads_above_prompt_tokens_as_exclusive_input() {
        let other = r#"{"cache_tokens":589733,"cache_write_tokens":1088}"#;
        let messages = parse_ledger(&row(4, 2, 1, other, "claude-opus-4-5", "api")).unwrap();
        assert_eq!(messages[0].tokens.input, 2);
        assert_eq!(messages[0].tokens.cache_read, 589_733);
        assert_eq!(messages[0].tokens.cache_write, 1088);
    }

    #[test]
    fn clamps_overlapping_openai_cache_writes_to_the_prompt_total() {
        let other = r#"{"usage_semantic":"openai","cache_tokens":80,"cache_write_tokens":80}"#;
        let messages = parse_ledger(&row(5, 100, 3, other, "gpt-4o", "api")).unwrap();
        assert_eq!(messages[0].tokens.input, 0);
        assert_eq!(messages[0].tokens.cache_read, 80);
        assert_eq!(messages[0].tokens.cache_write, 20);
        assert_eq!(messages[0].tokens.total(), 103);
    }

    #[test]
    fn splits_fitting_cache_creation_out_of_prompt_tokens() {
        let other =
            r#"{"cache_tokens":0,"cache_creation_tokens_5m":6,"cache_creation_tokens_1h":4}"#;
        let messages = parse_ledger(&row(6, 10, 1, other, "gpt-4o", "api")).unwrap();
        assert_eq!(messages[0].tokens.input, 0);
        assert_eq!(messages[0].tokens.cache_write, 10);
        assert_eq!(messages[0].cache_write_1h, 4);
        assert_eq!(messages[0].tokens.total(), 11);
    }

    #[test]
    fn keeps_cache_writes_larger_than_prompt_tokens_when_nothing_was_read() {
        let other = r#"{"cache_tokens":0,"cache_write_tokens":50}"#;
        let messages = parse_ledger(&row(11, 10, 1, other, "gpt-4o", "api")).unwrap();
        assert_eq!(messages[0].tokens.input, 0);
        assert_eq!(messages[0].tokens.cache_read, 0);
        assert_eq!(messages[0].tokens.cache_write, 50);
        assert_eq!(messages[0].tokens.total(), 51);
    }

    #[test]
    fn falls_back_to_new_api_provider_when_the_model_is_unknown() {
        let line = r#"{"id":8,"user_id":7,"created_at":1796578200,"model_name":null,"prompt_tokens":50,"completion_tokens":10,"token_name":null,"other":null}"#;
        let messages = parse_ledger(line).unwrap();
        assert_eq!(messages[0].model_id, "unknown");
        assert_eq!(messages[0].provider_id, "new-api");
        assert_eq!(messages[0].tokens.input, 50);
        assert_eq!(messages[0].session_id, "");
    }

    #[test]
    fn skips_consume_rows_with_no_tokens() {
        let messages =
            parse_ledger(&row(9, 0, 0, r#"{"cache_tokens":0}"#, "gpt-4o", "api")).unwrap();
        assert!(messages.is_empty());
    }

    #[test]
    fn rejects_an_inconsistent_ledger_instead_of_returning_partial_totals() {
        let negative = row(1, -10, 2, "", "gpt-4o", "api");
        assert!(parse_ledger(&negative).is_err());

        let bad_other = row(2, 10, 2, "not-json", "gpt-4o", "api");
        assert!(parse_ledger(&bad_other).is_err());

        let negative_cache = row(3, 10, 2, r#"{"cache_tokens":-1}"#, "gpt-4o", "api");
        assert!(parse_ledger(&negative_cache).is_err());

        let huge = row(
            4,
            10,
            2,
            r#"{"cache_creation_tokens_5m":9223372036854775807,"cache_creation_tokens_1h":1}"#,
            "gpt-4o",
            "api",
        );
        assert!(parse_ledger(&huge).is_err());

        let bad_time = r#"{"id":5,"user_id":7,"created_at":0,"model_name":"gpt-4o","prompt_tokens":10,"completion_tokens":1,"token_name":"api","other":""}"#;
        assert!(parse_ledger(bad_time).is_err());
    }

    #[test]
    fn rejects_relative_and_incomplete_config_files() {
        assert!(read_ledger(Path::new("relative/config.json")).is_err());

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"user_id":7,"database":{"host":" ","port":5432,"user":"newapi","dbname":"newapi","password":"fixture-password-value"}}"#,
        )
        .unwrap();
        let error = read_ledger(&config_path).unwrap_err();
        assert!(!error.contains("fixture-password-value"));

        std::fs::write(
            &config_path,
            r#"{"user_id":7,"database":{"host":"127.0.0.1","port":5432,"user":"newapi","dbname":"newapi","sslmode":"require;sslcert=/tmp/x"}}"#,
        )
        .unwrap();
        let error = read_ledger(&config_path).unwrap_err();
        assert!(error.contains("sslmode"));
        assert!(!error.contains("sslcert"));
    }

    #[test]
    fn requires_an_explicit_positive_integer_account_before_starting_psql() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        for user_id in [
            None,
            Some("null"),
            Some("0"),
            Some("-1"),
            Some("1.5"),
            Some("\"7\""),
            Some("\"7 OR 1=1\""),
        ] {
            let account = user_id
                .map(|id| format!("\"user_id\":{id},"))
                .unwrap_or_default();
            std::fs::write(
                &config_path,
                format!(r#"{{{account}"database":{{"host":"127.0.0.1","port":5432,"user":"newapi","dbname":"newapi"}}}}"#),
            ).unwrap();
            let error = read_ledger(&config_path).unwrap_err();
            assert!(error.contains("configuration"), "{error}");
            assert!(
                !error.contains("psql"),
                "must reject config before starting a process"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn configured_scan_passes_a_scoped_query_and_bounded_fetch_to_psql() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"user_id":7,"database":{"host":"127.0.0.1","port":5432,"user":"newapi","dbname":"newapi"}}"#,
        ).unwrap();
        let psql_dir = dir.path().join("pgsql/bin");
        std::fs::create_dir_all(&psql_dir).unwrap();
        let psql = psql_dir.join("psql");
        std::fs::write(
            &psql,
            format!(
                r#"#!/bin/sh
found_query=0
found_fetch=0
for arg in "$@"; do
    case "$arg" in
        *"< 1048576"*"WHERE type = 2 AND user_id = 7"*) found_query=1 ;;
        "FETCH_COUNT=100") found_fetch=1 ;;
    esac
done
[ "$found_query" = 1 ] && [ "$found_fetch" = 1 ] || exit 3
printf '%s\n' '{}'
"#,
                row(1, 10, 2, "", "gpt-4o", "api")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&psql, std::fs::Permissions::from_mode(0o700)).unwrap();
        let messages = read_ledger(&config_path).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 12);
    }

    #[test]
    fn rejects_other_users_and_malformed_suffixes_without_partial_results() {
        let good = row(1, 10, 2, "", "gpt-4o", "api");
        let mut other_user: Value = serde_json::from_str(&good).unwrap();
        other_user["user_id"] = 8.into();
        let error = parse_ledger(&format!("{good}\n{other_user}\n")).unwrap_err();
        assert!(error.contains("different user_id"));
        other_user.as_object_mut().unwrap().remove("user_id");
        assert!(parse_ledger(&format!("{good}\n{other_user}\n")).is_err());
        for suffix in ["not-json", "{\"id\":2", &row(2, -1, 2, "", "gpt-4o", "api")] {
            assert!(parse_ledger(&format!("{good}\n{suffix}\n")).is_err());
        }
    }

    #[test]
    fn bounds_rows_even_without_a_newline_and_bounds_the_row_count() {
        let oversized = std::io::repeat(b' ').take((MAX_ROW_BYTES + 1) as u64);
        assert!(parse_ledger_stream(BufReader::new(oversized), 7)
            .unwrap_err()
            .contains("limits"));
        let too_many_rows = std::io::repeat(b'\n').take((MAX_LEDGER_ROWS + 1) as u64);
        assert!(parse_ledger_stream(BufReader::new(too_many_rows), 7)
            .unwrap_err()
            .contains("limits"));
    }

    #[test]
    fn bounds_total_output_without_buffering_the_whole_ledger() {
        struct BlankRows;
        impl Read for BlankRows {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(b' ');
                if let Some(last) = buf.last_mut() {
                    *last = b'\n';
                }
                Ok(buf.len())
            }
        }
        assert!(parse_ledger_stream(BufReader::new(BlankRows), 7)
            .unwrap_err()
            .contains("limits"));
    }

    #[test]
    fn streams_across_small_buffers_and_rejects_read_errors_and_invalid_utf8() {
        let good = row(1, 10, 2, "", "gpt-4o", "api");
        let reader = BufReader::with_capacity(3, std::io::Cursor::new(format!("{good}\n{good}\n")));
        assert_eq!(parse_ledger_stream(reader, 7).unwrap().len(), 2);

        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::ConnectionReset.into())
            }
        }
        let reader = std::io::Cursor::new(format!("{good}\n")).chain(Broken);
        assert!(parse_ledger_stream(BufReader::new(reader), 7).is_err());
        let bytes = format!("{good}\n")
            .into_bytes()
            .into_iter()
            .chain([0xff, b'\n'])
            .collect::<Vec<_>>();
        assert!(parse_ledger_stream(std::io::Cursor::new(bytes), 7)
            .unwrap_err()
            .contains("UTF-8"));
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_requires_success_and_complete_output_before_returning_messages() {
        let good = row(1, 10, 2, "", "gpt-4o", "api");
        for (suffix, succeeds) in [
            ("", true),
            ("exit 3", false),
            ("printf 'broken\\n'", false),
            ("printf '\\377\\n'", false),
        ] {
            let mut command = Command::new("sh");
            command
                .args(["-c", &format!("printf '%s\\n' \"$ROW\"; {suffix}")])
                .env("ROW", &good);
            let result = run_psql_with_timeout(&mut command, Duration::from_secs(2), 7);
            assert_eq!(result.is_ok(), succeeds, "{suffix}");
            if let Ok(messages) = result {
                assert_eq!(messages.len(), 1);
                assert_eq!(messages[0].tokens.total(), 12);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn deadline_covers_open_stdout_closed_stdout_and_descendants() {
        let good = row(1, 10, 2, "", "gpt-4o", "api");
        for script in ["sleep 30", "exec 1>&-; sleep 30", "sleep 30 & exit 0"] {
            let mut command = Command::new("sh");
            command
                .args(["-c", &format!("printf '%s\\n' \"$ROW\"; {script}")])
                .env("ROW", &good);
            let started = Instant::now();
            let error =
                run_psql_with_timeout(&mut command, Duration::from_millis(150), 7).unwrap_err();
            assert!(error.contains("timed out"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(2), "{script}");
        }
    }

    #[test]
    fn scan_respects_use_env_roots_false() {
        assert!(scan(false).is_empty());
    }
}
