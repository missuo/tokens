//! Ada saves usage with replies and compactions, and separately for reviews
//! and plugins. A sub-agent has its own session, so skip its parent's report.

use super::utils::{resolved_provider, split_inclusive_usage, sqlite_for_each_row};
use super::UnifiedMessage;
use std::path::Path;

// The payload is JSON stored as a BLOB. Project only usage and routing
// metadata, leaving the conversation and tool arguments inside SQLite.
const USAGE: &str = r#"
    WITH calls AS (
        SELECT session_id, ts_ns, kind, tokens_in, tokens_out, CAST(payload AS TEXT) AS data
        FROM events
        WHERE kind IN ('assistant', 'compaction', 'model_usage') AND ts_ns > 0
          AND (tokens_in > 0 OR tokens_out > 0)
          AND json_valid(CAST(payload AS TEXT))
    )
    SELECT session_id, ts_ns, kind, tokens_in, tokens_out,
           json_extract(data, '$.message_id'), json_extract(data, '$.model'),
           json_extract(data, '$.src'),
           json_extract(data, '$.usage.cache_read_input_tokens'),
           json_extract(data, '$.usage.cache_creation_input_tokens'),
           json_extract(data, '$.usage.cost_usd')
    FROM calls
"#;

pub fn parse_ada_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    let mut messages = Vec::new();
    sqlite_for_each_row(db_path, USAGE, Some("Ada usage"), &mut |row| {
        let session: String = row.get(0)?;
        let ns: i64 = row.get(1)?;
        let kind: String = row.get(2)?;
        let input = row.get::<_, Option<i64>>(3)?.unwrap_or_default();
        let output = row.get::<_, Option<i64>>(4)?.unwrap_or_default();
        let message_id: Option<String> = row.get(5)?;
        let model: Option<String> = row.get(6)?;
        let source = row.get::<_, Option<String>>(7)?.unwrap_or_default();
        // src is "protocol|provider/model". Some routed model IDs contain slashes.
        let (provider, requested) = source
            .split_once('|')
            .and_then(|(_, route)| route.split_once('/'))
            .unwrap_or_default();
        let model = model.as_deref().unwrap_or_default().trim();
        let model = if model.is_empty() { requested } else { model };
        if model == "mock" || provider == "mock" {
            return Ok(());
        }
        // Older compactions have neither a model nor a stable message ID.
        let model = if model.is_empty() { "unknown" } else { model };
        let provider = resolved_provider(Some(provider.to_string()), model, "ada");
        let tokens = split_inclusive_usage(
            input,
            row.get::<_, Option<i64>>(8)?.unwrap_or_default(),
            row.get::<_, Option<i64>>(9)?.unwrap_or_default(),
            output,
            0,
        );
        let cost = row
            .get::<_, Option<f64>>(10)?
            .filter(|c| c.is_finite() && *c > 0.0);
        // fork/clone rewrite event and session IDs but preserve message_id
        // and the original nanosecond timestamp, even on alternate branches.
        let key = match message_id.filter(|id| !id.is_empty()) {
            Some(id) => format!("ada:{id}"),
            None => format!("ada:{kind}:{ns}:{input}:{output}"),
        };
        let mut message = UnifiedMessage::new_with_dedup(
            "ada",
            model,
            provider,
            session,
            ns / 1_000_000,
            tokens,
            cost.unwrap_or_default(),
            Some(key),
        );
        if cost.is_some() {
            message.mark_provider_reported_cost();
        }
        messages.push(message);
        Ok(())
    });
    messages
}
