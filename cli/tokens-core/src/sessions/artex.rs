//! ARTEX 0.3.15's PostgreSQL usage ledger.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::UnifiedMessage;
use crate::{provider_identity, ClientId, TokenBreakdown};

const CONFIG_ENV: &str = "TOKENS_ARTEX_CONFIG";
const PSQL_TIMEOUT: Duration = Duration::from_secs(20);
const LEDGER_QUERY: &str = r#"
SELECT row_to_json(usage_row)
FROM (
    SELECT id, floor(extract(epoch FROM ts) * 1000)::bigint AS timestamp,
           nullif(btrim(model), '') AS model, md5(nullif(task_id, '')) AS task_key,
           input_tokens, output_tokens, cache_read, cache_write
    FROM public.llm_usage
    WHERE input_tokens <> 0 OR output_tokens <> 0 OR cache_read <> 0 OR cache_write <> 0
    ORDER BY id
) AS usage_row;
"#;

#[derive(Deserialize)]
struct ArtexConfig {
    database: DatabaseConfig,
}

#[derive(Deserialize)]
struct DatabaseConfig {
    host: String,
    port: u16,
    user: String,
    dbname: String,
    password: Option<String>,
}

#[derive(Deserialize)]
struct UsageRow {
    id: i64,
    timestamp: i64,
    model: Option<String>,
    task_key: Option<String>,
    input_tokens: i64,
    output_tokens: i64,
    cache_read: i64,
    cache_write: i64,
}

impl UsageRow {
    fn into_message(self) -> Result<UnifiedMessage, String> {
        // Norma v0.4.3 records inclusive input for OpenAI Chat, Responses and
        // Anthropic. Tokens uses exclusive input and adds both cache buckets.
        if self.input_tokens < 0
            || self.output_tokens < 0
            || self.cache_read < 0
            || self.cache_write < 0
        {
            return Err(format!(
                "inconsistent token counts in ARTEX ledger row {}",
                self.id
            ));
        }
        let Some(input) = self
            .input_tokens
            .checked_sub(self.cache_read)
            .and_then(|remaining| remaining.checked_sub(self.cache_write))
            .filter(|&input| input >= 0)
        else {
            return Err(format!(
                "inconsistent token counts in ARTEX ledger row {}",
                self.id
            ));
        };
        if self.timestamp <= 0 {
            return Err(format!("invalid timestamp in ARTEX ledger row {}", self.id));
        }

        let model_id = self.model.unwrap_or_else(|| "unknown".to_string());
        let provider_id = provider_identity::inferred_provider_from_model(&model_id)
            .unwrap_or(ClientId::Artex.as_str())
            .to_string();

        let tokens = TokenBreakdown {
            input,
            output: self.output_tokens,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            reasoning: 0,
        };
        Ok(UnifiedMessage::new_with_dedup(
            ClientId::Artex.as_str(),
            model_id,
            provider_id,
            self.task_key
                .map_or_else(String::new, |key| format!("artex:{key}")),
            self.timestamp,
            tokens,
            0.0,
            Some(format!("artex:{}", self.id)),
        ))
    }
}

fn parse_ledger(text: &str) -> Result<Vec<UnifiedMessage>, String> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<UsageRow>(line)
                .map_err(|_| "invalid JSON row from the ARTEX usage ledger".to_string())?
                .into_message()
        })
        .collect()
}

fn run_psql_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<(ExitStatus, Vec<u8>), String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            format!(
                "cannot start psql for the ARTEX usage ledger ({})",
                error.kind()
            )
        })?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "cannot capture psql stdout for the ARTEX usage ledger".to_string())?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(format!(
                        "psql timed out after {}s while reading the ARTEX usage ledger",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!(
                    "cannot wait for psql while reading the ARTEX usage ledger ({})",
                    error.kind()
                ));
            }
        }
    };

    let stdout_bytes = reader
        .join()
        .map_err(|_| "psql stdout reader thread panicked".to_string())?
        .map_err(|error| {
            format!(
                "cannot read psql stdout for the ARTEX usage ledger ({})",
                error.kind()
            )
        })?;
    Ok((status, stdout_bytes))
}

fn read_ledger(config_path: &Path) -> Result<Vec<UnifiedMessage>, String> {
    if !config_path.is_absolute() {
        return Err(format!(
            "{CONFIG_ENV} must point to an absolute config.json path"
        ));
    }
    let text = std::fs::read_to_string(config_path)
        .map_err(|error| format!("cannot read the ARTEX configuration ({})", error.kind()))?;
    let config: ArtexConfig = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| "cannot decode the ARTEX database configuration".to_string())?;
    let db = config.database;
    if db.host.trim().is_empty()
        || db.user.trim().is_empty()
        || db.dbname.trim().is_empty()
        || db.port == 0
    {
        return Err("the ARTEX database configuration needs host, port, user and dbname".into());
    }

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
        .args(["--command", LEDGER_QUERY])
        .env_remove("PGHOSTADDR")
        .env_remove("PGSERVICE")
        .env("PGHOST", &db.host)
        .env("PGPORT", db.port.to_string())
        .env("PGUSER", &db.user)
        .env("PGDATABASE", &db.dbname)
        .env("PGCLIENTENCODING", "UTF8")
        .env("PGCONNECT_TIMEOUT", "5")
        .env(
            "PGOPTIONS",
            "-c default_transaction_read_only=on -c statement_timeout=15000",
        );
    if let Some(password) = db.password.filter(|password| !password.is_empty()) {
        command.env("PGPASSWORD", password);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let (status, stdout) = run_psql_with_timeout(&mut command, PSQL_TIMEOUT)?;
    if !status.success() {
        return Err(format!(
            "psql could not read the ARTEX usage ledger ({status})"
        ));
    }
    let text = std::str::from_utf8(&stdout)
        .map_err(|_| "the ARTEX usage ledger did not return UTF-8".to_string())?;
    parse_ledger(text)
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
            tracing::warn!("Cannot scan ARTEX usage: {error}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charges_each_cache_bucket_once_and_preserves_the_recorded_timestamp() {
        let row = r#"{"id":42,"timestamp":1796578200000,"model":"deepseek-v4-flash","task_key":"hash","input_tokens":100,"output_tokens":12,"cache_read":70,"cache_write":10}"#;
        let messages = parse_ledger(row).unwrap();
        let msg = &messages[0];
        assert_eq!(msg.client, "artex");
        assert_eq!(msg.provider_id, "deepseek");
        assert_eq!(msg.timestamp, 1796578200000);
        assert_eq!(msg.tokens.input, 20);
        assert_eq!(msg.tokens.total(), 112);
        assert_eq!(msg.dedup_key.as_deref(), Some("artex:42"));
        assert_eq!(msg.session_id, "artex:hash");
    }

    #[test]
    fn falls_back_to_artex_provider_when_model_is_unknown() {
        let row = r#"{"id":7,"timestamp":1796578200000,"model":null,"task_key":null,"input_tokens":50,"output_tokens":10,"cache_read":0,"cache_write":0}"#;
        let messages = parse_ledger(row).unwrap();
        assert_eq!(messages[0].model_id, "unknown");
        assert_eq!(messages[0].provider_id, "artex");
        assert_eq!(messages[0].session_id, "");
    }

    #[test]
    fn rejects_an_inconsistent_ledger_instead_of_returning_partial_totals() {
        let row = r#"{"id":42,"timestamp":1796578200000,"model":null,"task_key":null,"input_tokens":9,"output_tokens":2,"cache_read":10,"cache_write":0}"#;
        assert!(parse_ledger(row).is_err());
    }

    #[test]
    fn rejects_negative_and_overflowing_token_counts_without_panicking() {
        let negative_input = r#"{"id":1,"timestamp":1796578200000,"model":"gpt-5","task_key":null,"input_tokens":-10,"output_tokens":2,"cache_read":0,"cache_write":0}"#;
        assert!(parse_ledger(negative_input).is_err());

        let negative_cache = r#"{"id":2,"timestamp":1796578200000,"model":"gpt-5","task_key":null,"input_tokens":10,"output_tokens":2,"cache_read":-9223372036854775808,"cache_write":0}"#;
        assert!(parse_ledger(negative_cache).is_err());

        let huge_caches = r#"{"id":3,"timestamp":1796578200000,"model":"gpt-5","task_key":null,"input_tokens":10,"output_tokens":2,"cache_read":9223372036854775807,"cache_write":9223372036854775807}"#;
        assert!(parse_ledger(huge_caches).is_err());
    }

    #[test]
    fn rejects_relative_and_incomplete_config_files() {
        assert!(read_ledger(Path::new("relative/config.json")).is_err());

        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(
            &config_path,
            r#"{"database":{"host":" ","port":5432,"user":"artex","dbname":"artex"}}"#,
        )
        .unwrap();
        assert!(read_ledger(&config_path).is_err());
    }

    #[test]
    fn scan_respects_use_env_roots_false() {
        assert!(scan(false).is_empty());
    }
}
