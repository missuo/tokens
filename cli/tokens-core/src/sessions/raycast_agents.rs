//! Raycast Agents records one delta per (run_id, cursor), including cache
//! buckets separately. Read the live ledger, not the provider transcripts.
use super::utils::{resolved_provider, sqlite_for_each_row, SqliteScan};
use super::UnifiedMessage;
use crate::{ClientId, TokenBreakdown};
use std::path::Path;

pub(crate) fn parse(db: &Path) -> Vec<UnifiedMessage> {
    let sql = "SELECT run_id, cursor, occurred_at, COALESCE(NULLIF(session_id, ''), run_id),
                      COALESCE(model_id, ''), uncached_input, cache_read, cache_write, output
               FROM ai_token_usage
               WHERE occurred_at > 0 AND uncached_input >= 0 AND cache_read >= 0
                 AND cache_write >= 0 AND output >= 0";
    let client = ClientId::RaycastAgents.as_str();
    let mut messages = Vec::new();
    let status = sqlite_for_each_row(db, sql, Some("Raycast Agents usage"), &mut |row| {
        let run: String = row.get(0)?;
        let cursor: i64 = row.get(1)?;
        let timestamp: i64 = row.get(2)?;
        let session: String = row.get(3)?;
        let raw: String = row.get(4)?;
        let tokens = TokenBreakdown {
            input: row.get(5)?,
            cache_read: row.get(6)?,
            cache_write: row.get(7)?,
            output: row.get(8)?,
            reasoning: 0,
        };
        if tokens.total() == 0 {
            return Ok(());
        }
        // e.g. local-subscription/codex/gpt-6.2-sol
        let model = raw
            .trim()
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        messages.push(UnifiedMessage::new_with_dedup(
            client,
            model.to_owned(),
            resolved_provider(None, model, client),
            format!("{client}:{session}"),
            timestamp,
            tokens,
            0.0,
            Some(format!("{client}:{run}:{cursor}")),
        ));
        Ok(())
    });
    if !matches!(status, SqliteScan::Ran) {
        messages.clear();
    }
    messages
}
