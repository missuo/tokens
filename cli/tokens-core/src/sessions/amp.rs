//! Amp (Sourcegraph) session parser
//!
//! Parses JSON files from ~/.local/share/amp/threads/

use super::utils::read_file_or_none;
use super::UnifiedMessage;
use crate::{provider_identity, BucketTimezone, TokenBreakdown};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Account totals, not deltas: thread files can change between scans.
#[derive(serde::Serialize, Deserialize)]
pub struct DailyUsage {
    pub start: i64,
    pub end: i64,
    pub fetched: i64,
    pub models: BTreeMap<String, TokenBreakdown>,
}

// `amp usage` prints display names where exports carry provider model IDs.
fn model_id(name: &str) -> String {
    let id = strip_org_prefix(name)
        .to_ascii_lowercase()
        .replace(' ', "-");
    match id.split('-').next() {
        Some("opus" | "sonnet" | "haiku" | "fable") => format!("claude-{}", id.replace('.', "-")),
        _ => id,
    }
}

pub(crate) fn reconcile_daily(
    messages: &mut Vec<UnifiedMessage>,
    dir: &Path,
    zone: &BucketTimezone,
) {
    let Ok(files) = std::fs::read_dir(dir) else {
        return;
    };
    let mut days = BTreeMap::new();
    for file in files.flatten() {
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(day) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DailyUsage>(&bytes).ok())
        else {
            continue;
        };
        let key = zone.day_key(day.start);
        if day.end > day.start
            && zone.day_key(day.end - 1) == key
            && zone.day_key(day.end) != key
            && zone.day_key(day.start.saturating_sub(1)) != key
        {
            days.insert(key, day);
        }
    }
    if days.is_empty() {
        return;
    }
    let mut grouped = BTreeMap::<String, Vec<UnifiedMessage>>::new();
    for msg in std::mem::take(messages) {
        let key = zone.day_key(msg.timestamp);
        if days.contains_key(&key) {
            grouped.entry(key).or_default().push(msg);
        } else {
            messages.push(msg);
        }
    }
    for (key, day) in days {
        let rows = grouped.remove(&key).unwrap_or_default();
        let mut totals = BTreeMap::<String, TokenBreakdown>::new();
        for (name, tokens) in day.models {
            *totals.entry(model_id(&name)).or_default() += &tokens;
        }
        // Don't combine different snapshots (or an unmatched display name)
        // by adding a second copy of the same model's usage.
        let mut exported = BTreeMap::<String, TokenBreakdown>::new();
        for row in &rows {
            *exported.entry(model_id(&row.model_id)).or_default() += &row.tokens;
        }
        if exported
            .iter()
            .any(|(id, t)| t.total() > totals.get(id).map_or(0, TokenBreakdown::total))
        {
            messages.extend(rows);
            continue;
        }
        let mut replace = std::collections::HashSet::new();
        for (id, mut tokens) in totals {
            if let Some(t) = exported.get(&id) {
                // Some providers report uncached input as cache writes in
                // exports. Clamping a negative difference would overcount.
                if t.input > tokens.input
                    || t.output > tokens.output
                    || t.cache_read > tokens.cache_read
                    || t.cache_write > tokens.cache_write
                {
                    replace.insert(id.clone());
                } else {
                    tokens.input -= t.input;
                    tokens.output -= t.output;
                    tokens.cache_read -= t.cache_read;
                    tokens.cache_write -= t.cache_write;
                }
            }
            if tokens.total() > 0 {
                let mut msg = UnifiedMessage::new(
                    "amp",
                    &id,
                    get_provider_from_model(&id),
                    format!("amp-daily-{key}"),
                    day.start,
                    tokens,
                    0.0,
                );
                msg.message_count = 0;
                messages.push(msg);
            }
        }
        messages.extend(
            rows.into_iter()
                .filter(|m| !replace.contains(&model_id(&m.model_id))),
        );
    }
}

/// Amp usage event from usageLedger
#[derive(Debug, Deserialize)]
pub struct AmpUsageEvent {
    pub timestamp: Option<String>,
    pub model: Option<String>,
    pub credits: Option<f64>,
    pub tokens: Option<AmpTokens>,
    #[serde(rename = "operationType")]
    pub _operation_type: Option<String>,
    #[serde(rename = "fromMessageId")]
    pub _from_message_id: Option<i64>,
    #[serde(rename = "toMessageId")]
    pub to_message_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct AmpTokens {
    pub input: Option<i64>,
    pub output: Option<i64>,
    #[serde(rename = "cacheReadInputTokens")]
    pub cache_read_input_tokens: Option<i64>,
    #[serde(rename = "cacheCreationInputTokens")]
    pub cache_creation_input_tokens: Option<i64>,
}

/// Amp message usage (per-message, more detailed)
#[derive(Debug, Deserialize)]
pub struct AmpMessageUsage {
    pub model: Option<String>,
    /// When the request was made. Threads exported from ampcode.com
    /// (`amp threads export`) carry it on every usage; older local thread
    /// files do not.
    pub timestamp: Option<String>,
    #[serde(rename = "inputTokens")]
    pub input_tokens: Option<i64>,
    #[serde(rename = "outputTokens")]
    pub output_tokens: Option<i64>,
    #[serde(rename = "cacheReadInputTokens")]
    pub cache_read_input_tokens: Option<i64>,
    #[serde(rename = "cacheCreationInputTokens")]
    pub cache_creation_input_tokens: Option<i64>,
    pub credits: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct AmpMessage {
    pub role: Option<String>,
    #[serde(rename = "messageId")]
    pub message_id: Option<i64>,
    pub usage: Option<AmpMessageUsage>,
}

#[derive(Debug, Deserialize)]
pub struct AmpUsageLedger {
    pub events: Option<Vec<AmpUsageEvent>>,
}

#[derive(Debug, Deserialize)]
pub struct AmpThread {
    pub id: Option<String>,
    pub created: Option<i64>,
    pub messages: Option<Vec<AmpMessage>>,
    #[serde(rename = "usageLedger")]
    pub usage_ledger: Option<AmpUsageLedger>,
}

/// Amp names some models by their upstream org, such as
/// `zai-org/GLM-5.3-Flash`; other clients report the same model without it.
fn strip_org_prefix(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

/// Get provider from model name
fn get_provider_from_model(model: &str) -> &'static str {
    provider_identity::inferred_provider_from_model(model).unwrap_or("anthropic")
}

#[derive(Debug, Clone)]
struct AmpUsageRecord {
    model: String,
    timestamp: i64,
    has_explicit_timestamp: bool,
    message_id: Option<i64>,
    ledger_to_message_id: Option<i64>,
    tokens: TokenBreakdown,
    cost: f64,
}

impl AmpUsageRecord {
    fn matches_message_usage(&self, other: &Self) -> bool {
        self.model == other.model && self.tokens == other.tokens
    }

    fn into_unified(self, thread_id: &str) -> UnifiedMessage {
        let model = strip_org_prefix(&self.model);
        UnifiedMessage::new(
            "amp",
            model,
            get_provider_from_model(model),
            thread_id.to_string(),
            self.timestamp,
            self.tokens,
            self.cost,
        )
    }
}

fn parse_amp_timestamp(timestamp: Option<String>) -> Option<i64> {
    timestamp
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(&ts).ok())
        .map(|dt| dt.timestamp_millis())
        .filter(|timestamp| *timestamp != 0)
}

fn fallback_amp_timestamp(
    explicit: Option<i64>,
    thread_created_ms: i64,
    file_mtime_ms: i64,
) -> i64 {
    explicit
        .filter(|timestamp| *timestamp != 0)
        .or_else(|| (thread_created_ms != 0).then_some(thread_created_ms))
        .unwrap_or(file_mtime_ms)
}

fn parse_amp_ledger_records(
    usage_ledger: Option<AmpUsageLedger>,
    thread_created_ms: i64,
    file_mtime_ms: i64,
) -> Vec<AmpUsageRecord> {
    let Some(ledger) = usage_ledger else {
        return Vec::new();
    };
    let Some(events) = ledger.events else {
        return Vec::new();
    };

    events
        .into_iter()
        .filter_map(|event| {
            let model = event.model?;
            let explicit_timestamp = parse_amp_timestamp(event.timestamp);
            let timestamp =
                fallback_amp_timestamp(explicit_timestamp, thread_created_ms, file_mtime_ms);
            let tokens = event.tokens.unwrap_or(AmpTokens {
                input: Some(0),
                output: Some(0),
                cache_read_input_tokens: Some(0),
                cache_creation_input_tokens: Some(0),
            });

            Some(AmpUsageRecord {
                model,
                timestamp,
                has_explicit_timestamp: explicit_timestamp.is_some(),
                message_id: None,
                ledger_to_message_id: event.to_message_id.filter(|id| *id > 0),
                tokens: TokenBreakdown {
                    input: tokens.input.unwrap_or(0).max(0),
                    output: tokens.output.unwrap_or(0).max(0),
                    cache_read: tokens.cache_read_input_tokens.unwrap_or(0).max(0),
                    cache_write: tokens.cache_creation_input_tokens.unwrap_or(0).max(0),
                    reasoning: 0,
                },
                cost: event.credits.unwrap_or(0.0).max(0.0),
            })
        })
        .collect()
}

fn parse_amp_message_records(
    thread_messages: Option<Vec<AmpMessage>>,
    thread_created_ms: i64,
    file_mtime_ms: i64,
) -> Vec<AmpUsageRecord> {
    let Some(thread_messages) = thread_messages else {
        return Vec::new();
    };

    let base_timestamp = if thread_created_ms != 0 {
        thread_created_ms
    } else {
        file_mtime_ms
    };

    thread_messages
        .into_iter()
        .filter_map(|msg| {
            if msg.role.as_deref() != Some("assistant") {
                return None;
            }

            let usage = msg.usage?;
            let model = usage.model?;
            let message_id = msg.message_id.unwrap_or(0).max(0);
            // Without a recorded time, messages are spaced a second apart from
            // the thread's creation, which books a thread that ran for days on
            // the day it started.
            let explicit_timestamp = parse_amp_timestamp(usage.timestamp);
            let timestamp = explicit_timestamp
                .unwrap_or_else(|| base_timestamp.saturating_add(message_id.saturating_mul(1000)));

            Some(AmpUsageRecord {
                model,
                timestamp,
                has_explicit_timestamp: explicit_timestamp.is_some(),
                message_id: Some(message_id).filter(|id| *id > 0),
                ledger_to_message_id: None,
                tokens: TokenBreakdown {
                    input: usage.input_tokens.unwrap_or(0).max(0),
                    output: usage.output_tokens.unwrap_or(0).max(0),
                    cache_read: usage.cache_read_input_tokens.unwrap_or(0).max(0),
                    cache_write: usage.cache_creation_input_tokens.unwrap_or(0).max(0),
                    reasoning: 0,
                },
                cost: usage.credits.unwrap_or(0.0).max(0.0),
            })
        })
        .collect()
}

fn find_matching_ledger_record(
    ledger_records: &[AmpUsageRecord],
    consumed: &[bool],
    search_start: usize,
    message_record: &AmpUsageRecord,
) -> Option<usize> {
    let find_match = |predicate: &dyn Fn(usize) -> bool| {
        (search_start..ledger_records.len())
            .find(|&index| predicate(index))
            .or_else(|| (0..search_start).find(|&index| predicate(index)))
    };

    if let Some(message_id) = message_record.message_id {
        if let Some(index) = find_match(&|index| {
            !consumed[index] && ledger_records[index].ledger_to_message_id == Some(message_id)
        }) {
            return Some(index);
        }
    }

    find_match(&|index| {
        !consumed[index] && ledger_records[index].matches_message_usage(message_record)
    })
}

fn merge_amp_records(
    ledger_record: AmpUsageRecord,
    message_record: &AmpUsageRecord,
) -> AmpUsageRecord {
    if ledger_record.has_explicit_timestamp {
        if ledger_record.cost > 0.0 || message_record.cost <= 0.0 {
            ledger_record
        } else {
            AmpUsageRecord {
                cost: message_record.cost,
                message_id: message_record.message_id,
                ..ledger_record
            }
        }
    } else {
        AmpUsageRecord {
            model: ledger_record.model,
            timestamp: message_record.timestamp,
            has_explicit_timestamp: false,
            message_id: message_record.message_id,
            ledger_to_message_id: ledger_record.ledger_to_message_id,
            tokens: ledger_record.tokens,
            cost: if ledger_record.cost > 0.0 {
                ledger_record.cost
            } else {
                message_record.cost
            },
        }
    }
}

/// Parse an Amp thread JSON file
pub fn parse_amp_file(path: &Path) -> Vec<UnifiedMessage> {
    let Some(content) = read_file_or_none(path) else {
        return Vec::new();
    };

    // Get file mtime as last-resort timestamp fallback
    let file_mtime_ms = std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut bytes = content;
    let thread: AmpThread = match simd_json::from_slice(&mut bytes) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };

    let thread_id = thread.id.clone().unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string()
    });

    let thread_created_ms = thread.created.unwrap_or(0);
    let mut ledger_records =
        parse_amp_ledger_records(thread.usage_ledger, thread_created_ms, file_mtime_ms);
    let message_records =
        parse_amp_message_records(thread.messages, thread_created_ms, file_mtime_ms);

    if ledger_records.is_empty() {
        let mut message_records = message_records;
        message_records.sort_by_key(|record| record.timestamp);
        return message_records
            .into_iter()
            .map(|record| record.into_unified(&thread_id))
            .collect();
    }

    let mut consumed = vec![false; ledger_records.len()];
    let mut search_start = 0usize;
    let mut unmatched_message_records = Vec::new();

    for message_record in &message_records {
        if let Some(index) =
            find_matching_ledger_record(&ledger_records, &consumed, search_start, message_record)
        {
            consumed[index] = true;
            search_start = index.saturating_add(1);
            let merged = merge_amp_records(ledger_records[index].clone(), message_record);
            ledger_records[index] = merged;
        } else {
            unmatched_message_records.push(message_record.clone());
        }
    }

    ledger_records.extend(unmatched_message_records);
    ledger_records.sort_by_key(|record| record.timestamp);
    ledger_records
        .into_iter()
        .map(|record| record.into_unified(&thread_id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_amp_file;
    use std::path::Path;

    fn write_amp_thread(path: &Path, content: &str) {
        std::fs::write(path, content).unwrap();
    }

    fn timestamp_ms(value: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .timestamp_millis()
    }

    fn local_date(timestamp_ms: i64) -> String {
        use chrono::TimeZone;

        chrono::Local
            .timestamp_millis_opt(timestamp_ms)
            .single()
            .unwrap()
            .format("%Y-%m-%d")
            .to_string()
    }

    #[test]
    fn test_parse_amp_reconciles_partial_ledger_with_message_usage() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-partial.json");
        let thread_created = timestamp_ms("2026-04-04T12:00:00Z");
        let ledger_timestamp = "2026-04-08T12:00:00Z";

        write_amp_thread(
            &path,
            &serde_json::json!({
                "id": "thread-partial",
                "created": thread_created,
                "usageLedger": {
                    "events": [
                        {
                            "timestamp": ledger_timestamp,
                            "model": "claude-sonnet-4-0",
                            "credits": 0.75,
                            "tokens": { "input": 100, "output": 20 }
                        }
                    ]
                },
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 1,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 100,
                            "outputTokens": 20,
                            "credits": 0.75
                        }
                    },
                    {
                        "role": "assistant",
                        "messageId": 2,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 50,
                            "outputTokens": 10,
                            "credits": 0.40
                        }
                    }
                ]
            })
            .to_string(),
        );

        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].date, local_date(thread_created + 2000));
        assert_eq!(messages[1].date, local_date(timestamp_ms(ledger_timestamp)));
        assert_eq!(messages[0].tokens.input, 50);
        assert_eq!(messages[1].tokens.input, 100);
    }

    #[test]
    fn test_parse_amp_does_not_double_count_full_ledger() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-full.json");
        let thread_created = timestamp_ms("2026-04-04T12:00:00Z");
        let first_ledger_timestamp = "2026-04-04T12:00:00Z";
        let second_ledger_timestamp = "2026-04-05T12:00:00Z";

        write_amp_thread(
            &path,
            &serde_json::json!({
                "id": "thread-full",
                "created": thread_created,
                "usageLedger": {
                    "events": [
                        {
                            "timestamp": first_ledger_timestamp,
                            "model": "claude-sonnet-4-0",
                            "credits": 0.20,
                            "tokens": { "input": 20, "output": 5 }
                        },
                        {
                            "timestamp": second_ledger_timestamp,
                            "model": "claude-sonnet-4-0",
                            "credits": 0.25,
                            "tokens": { "input": 25, "output": 5 }
                        }
                    ]
                },
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 1,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 20,
                            "outputTokens": 5,
                            "credits": 0.20
                        }
                    },
                    {
                        "role": "assistant",
                        "messageId": 2,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 25,
                            "outputTokens": 5,
                            "credits": 0.25
                        }
                    }
                ]
            })
            .to_string(),
        );

        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].date,
            local_date(timestamp_ms(first_ledger_timestamp))
        );
        assert_eq!(
            messages[1].date,
            local_date(timestamp_ms(second_ledger_timestamp))
        );
    }

    #[test]
    fn test_parse_amp_prefers_message_id_match_over_token_heuristic() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-message-id-match.json");
        let thread_created = timestamp_ms("2026-04-04T12:00:00Z");
        let first_ledger_timestamp = "2026-04-10T12:00:00Z";
        let second_ledger_timestamp = "2026-04-05T12:00:00Z";

        write_amp_thread(
            &path,
            &serde_json::json!({
                "id": "thread-message-id-match",
                "created": thread_created,
                "usageLedger": {
                    "events": [
                        {
                            "timestamp": first_ledger_timestamp,
                            "model": "claude-sonnet-4-0",
                            "credits": 0.20,
                            "tokens": { "input": 20, "output": 5 },
                            "toMessageId": 2
                        },
                        {
                            "timestamp": second_ledger_timestamp,
                            "model": "claude-sonnet-4-0",
                            "credits": 0.20,
                            "tokens": { "input": 20, "output": 5 },
                            "toMessageId": 1
                        }
                    ]
                },
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 1,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 20,
                            "outputTokens": 5,
                            "credits": 0.20
                        }
                    },
                    {
                        "role": "assistant",
                        "messageId": 2,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 20,
                            "outputTokens": 5,
                            "credits": 0.20
                        }
                    }
                ]
            })
            .to_string(),
        );

        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].timestamp, timestamp_ms(second_ledger_timestamp));
        assert_eq!(messages[1].timestamp, timestamp_ms(first_ledger_timestamp));
    }

    #[test]
    fn test_parse_amp_prefers_message_timestamp_when_ledger_timestamp_missing() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-missing-ledger-ts.json");
        let thread_created = timestamp_ms("2026-04-04T12:00:00Z");

        write_amp_thread(
            &path,
            &serde_json::json!({
                "id": "thread-missing-ts",
                "created": thread_created,
                "usageLedger": {
                    "events": [
                        {
                            "model": "claude-sonnet-4-0",
                            "credits": 0.20,
                            "tokens": { "input": 20, "output": 5 }
                        }
                    ]
                },
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 7,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 20,
                            "outputTokens": 5,
                            "credits": 0.20
                        }
                    }
                ]
            })
            .to_string(),
        );

        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, thread_created + 7000);
    }

    #[test]
    fn test_parse_amp_dates_exported_messages_by_their_usage_timestamp() {
        // `amp threads export` output: no usage ledger, and every usage carries
        // the time of its request. A thread created on the 4th that is still in
        // use on the 6th books that day's usage on the 6th.
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-exported.json");
        let thread_created = timestamp_ms("2026-04-04T12:00:00Z");
        let first_usage_timestamp = "2026-04-04T12:00:05Z";
        let second_usage_timestamp = "2026-04-06T12:00:00Z";

        write_amp_thread(
            &path,
            &serde_json::json!({
                "id": "T-exported",
                "created": thread_created,
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 2,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "timestamp": first_usage_timestamp,
                            "inputTokens": 20,
                            "outputTokens": 5
                        }
                    },
                    {
                        "role": "assistant",
                        "messageId": 4,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "timestamp": second_usage_timestamp,
                            "inputTokens": 30,
                            "outputTokens": 7
                        }
                    }
                ]
            })
            .to_string(),
        );

        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].timestamp, timestamp_ms(first_usage_timestamp));
        assert_eq!(messages[1].timestamp, timestamp_ms(second_usage_timestamp));
        assert_eq!(
            messages[1].date,
            local_date(timestamp_ms(second_usage_timestamp))
        );
        assert_eq!(messages[1].tokens.input, 30);
    }

    #[test]
    fn test_parse_amp_drops_upstream_org_prefix_from_model() {
        // Amp reports some models with their upstream org; other clients
        // report the bare id, which is also what the pricing tables use.
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-prefixed.json");
        write_amp_thread(
            &path,
            &serde_json::json!({
                "id": "T-prefixed",
                "created": timestamp_ms("2026-11-21T10:00:00Z"),
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 1,
                        "usage": {
                            "model": "zai-org/GLM-5.3-Flash",
                            "timestamp": "2026-11-21T10:00:05Z",
                            "inputTokens": 10,
                            "outputTokens": 5
                        }
                    },
                    {
                        "role": "assistant",
                        "messageId": 3,
                        "usage": {
                            "model": "claude-opus-5-5",
                            "timestamp": "2026-11-21T10:00:09Z",
                            "inputTokens": 2,
                            "outputTokens": 1
                        }
                    }
                ]
            })
            .to_string(),
        );

        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].model_id, "GLM-5.3-Flash");
        assert_eq!(messages[1].model_id, "claude-opus-5-5");
    }

    #[test]
    fn test_parse_amp_uses_file_mtime_when_thread_created_missing() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("T-no-created.json");

        write_amp_thread(
            &path,
            r#"{
                "id": "thread-no-created",
                "messages": [
                    {
                        "role": "assistant",
                        "messageId": 5,
                        "usage": {
                            "model": "claude-sonnet-4-0",
                            "inputTokens": 10,
                            "outputTokens": 2,
                            "credits": 0.11
                        }
                    }
                ]
            }"#,
        );

        let file_mtime_ms = crate::sessions::utils::file_modified_timestamp_ms(&path);
        let messages = parse_amp_file(&path);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].timestamp >= file_mtime_ms);
        assert_ne!(messages[0].date, "1970-01-01");
    }
}
