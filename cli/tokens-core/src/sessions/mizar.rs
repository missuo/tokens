//! Mizar session parser
//!
//! Mizar (https://github.com/Mieluoxxx/Mizar) persists one append-only JSONL
//! transcript per session under
//! `<MIZAR_SESSIONS_DIR>/<encoded-cwd>/<YYYYMMDDTHHMMSSZ>_<session-id>.jsonl`
//! (defaulting to `${MIZAR_HOME:-~/.mizar}/sessions`). Images are stored out of
//! band under a sibling `blobs/` directory, which the scanner skips.
//!
//! Each line carries a `"record"` discriminant:
//!
//! - `"session"`: session header with `id`, `cwd`, optional `title`, and the
//!   inclusive `forkSeq` boundary copied from `parentId`.
//! - `"header-patch"`: incremental updates to `cwd` / `title` (for example
//!   when asynchronous title generation finishes after the first user turn).
//! - `"entry"`: monotonic `seq`, epoch-millisecond `ts`, and `event`:
//!   - `event.type == "selection"`: configured `provider` / `model` snapshot
//!     used as fallback attribution when an interrupted assistant record has
//!     no `replay` envelope.
//!   - `event.type == "user"` and `event.type == "trace"` (`kind == "turn-start"`):
//!     user-turn boundary markers for `is_turn_start`.
//!   - `event.type == "assistant"`: authoritative per-call usage in
//!     `event.usage` (`inputTokens`, `outputTokens`, `cacheReadTokens`,
//!     `cacheWriteTokens`, `reasoningTokens`) plus routing and serving model in
//!     `event.replay` (`provider`, `model`, `response.responseModel`,
//!     `response.id`).
//!
//! Mizar also emits `event.type == "trace"` (`detail.kind == "step-end"`) with
//! a copy of the step's `usage`; those rows are deliberately ignored here so
//! each assistant call is counted exactly once.
//!
//! Mizar never embeds monetary cost, so every message leaves the parser at
//! `0.0` and pricing is its only cost source — the generic source cache is
//! safe here.

use super::utils::for_each_json_line;
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use crate::TokenBreakdown;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

/// Parse a single Mizar JSONL session file into [`UnifiedMessage`] records.
pub fn parse_mizar_file(path: &Path) -> Vec<UnifiedMessage> {
    let session_id_from_path = session_id_from_filename(path).unwrap_or_else(|| "unknown".into());

    let mut session_id: Option<String> = None;
    let mut workspace_key: Option<String> = None;
    let mut session_title: Option<String> = None;
    // Inclusive fork boundary: entries with `seq <= fork_seq` were copied
    // verbatim from the parent session by `SessionManager::fork` / `exec_fork`.
    let mut fork_seq: Option<u64> = None;

    let mut fallback_provider: Option<String> = None;
    let mut fallback_model: Option<String> = None;

    let mut seen_seqs: HashSet<u64> = HashSet::new();
    let mut seen_dedup_keys: HashSet<String> = HashSet::new();
    let mut turn_started: HashSet<u64> = HashSet::new();
    let mut active_turn: Option<u64> = None;
    let mut pending_user_turn = false;

    let mut messages: Vec<UnifiedMessage> = Vec::new();

    for_each_json_line(path, &mut |_line_index, line| {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(record) = value.get("record").and_then(Value::as_str) else {
            return;
        };

        match record {
            "session" => {
                if let Some(id) = value.get("id").and_then(non_empty_string) {
                    session_id = Some(id.to_string());
                }
                if let Some(cwd) = value.get("cwd").and_then(non_empty_string) {
                    workspace_key = Some(cwd.to_string());
                }
                if let Some(title) = value.get("title").and_then(non_empty_string) {
                    session_title = Some(title.to_string());
                }
                if let Some(boundary) = value.get("forkSeq").and_then(Value::as_u64) {
                    fork_seq = Some(boundary);
                }
            }
            "header-patch" => {
                if let Some(cwd_val) = value.get("cwd") {
                    workspace_key = if cwd_val.is_null() {
                        None
                    } else {
                        non_empty_string(cwd_val).map(str::to_string)
                    };
                }
                if let Some(title_val) = value.get("title") {
                    session_title = if title_val.is_null() {
                        None
                    } else {
                        non_empty_string(title_val).map(str::to_string)
                    };
                }
            }
            "entry" => {
                let Some(seq) = value.get("seq").and_then(Value::as_u64) else {
                    return;
                };
                // Match Mizar's tolerant reader (`mizar-session-jsonl/src/format.rs`):
                // when a duplicate `seq` appears in one file, keep the first entry.
                if !seen_seqs.insert(seq) {
                    return;
                }
                let Some(event) = value.get("event") else {
                    return;
                };
                let Some(event_type) = event.get("type").and_then(Value::as_str) else {
                    return;
                };

                match event_type {
                    "selection" => {
                        if let Some(provider) = event.get("provider").and_then(non_empty_string) {
                            fallback_provider = Some(provider.to_string());
                        }
                        if let Some(model) = event.get("model").and_then(non_empty_string) {
                            fallback_model = Some(model.to_string());
                        }
                    }
                    "user" => {
                        pending_user_turn = true;
                    }
                    "trace" => {
                        let Some(detail) = event.get("detail") else {
                            return;
                        };
                        match detail.get("kind").and_then(Value::as_str) {
                            Some("turn-start") => {
                                active_turn = detail.get("turn").and_then(Value::as_u64);
                                pending_user_turn = true;
                            }
                            Some("turn-end") => {
                                active_turn = None;
                            }
                            _ => {}
                        }
                    }
                    "assistant" => {
                        // Skip the inherited prefix copied verbatim from the parent
                        // session on fork (`seq <= forkSeq`).
                        if fork_seq.is_some_and(|limit| seq <= limit) {
                            return;
                        }

                        let Some(usage) = event.get("usage") else {
                            return;
                        };
                        let tokens = tokens_from_usage(usage);
                        if tokens.total() == 0 {
                            return;
                        }

                        let Some(timestamp) = value.get("ts").and_then(Value::as_i64) else {
                            return;
                        };
                        if timestamp <= 0 {
                            return;
                        }

                        let replay = event.get("replay");
                        let model_id = served_model(replay)
                            .or(fallback_model.as_deref())
                            .unwrap_or("unknown")
                            .to_string();
                        let provider_id = replay
                            .and_then(|r| r.get("provider"))
                            .and_then(non_empty_string)
                            .or(fallback_provider.as_deref())
                            .unwrap_or("unknown")
                            .to_string();

                        let sid = session_id
                            .clone()
                            .unwrap_or_else(|| session_id_from_path.clone());

                        let is_turn_start = match active_turn {
                            Some(turn) => {
                                pending_user_turn = false;
                                turn_started.insert(turn)
                            }
                            None => std::mem::take(&mut pending_user_turn),
                        };

                        let identity = replay
                            .and_then(|r| r.pointer("/response/id"))
                            .and_then(non_empty_string)
                            .map(|id| format!("resp:{id}"))
                            .unwrap_or_else(|| format!("seq:{seq}"));

                        let dedup_key = format!(
                            "mizar:{identity}:{timestamp}:{provider_id}:{model_id}:{}:{}:{}:{}:{}",
                            tokens.input,
                            tokens.output,
                            tokens.cache_read,
                            tokens.cache_write,
                            tokens.reasoning
                        );
                        if !seen_dedup_keys.insert(dedup_key.clone()) {
                            return;
                        }

                        let mut message = UnifiedMessage::new_with_dedup(
                            "mizar",
                            model_id,
                            provider_id,
                            &sid,
                            timestamp,
                            tokens,
                            0.0,
                            Some(dedup_key),
                        );
                        message.is_turn_start = is_turn_start;
                        messages.push(message);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });

    // Apply final header metadata (`cwd` and `title` may arrive via trailing
    // `header-patch` lines after asynchronous title generation completes).
    let normalized_workspace = workspace_key
        .as_deref()
        .and_then(normalize_workspace_key)
        .map(|key| {
            let label = workspace_label_from_key(&key);
            (key, label)
        });

    for message in &mut messages {
        if let Some((ref key, ref label)) = normalized_workspace {
            message.set_workspace(Some(key.clone()), label.clone());
        }
        if session_title.is_some() {
            message.session_title = session_title.clone();
        }
    }

    messages
}

/// Extract the session id from Mizar's `<YYYYMMDDTHHMMSSZ>_<id>.jsonl` file
/// naming convention (falling back to the full stem).
fn session_id_from_filename(path: &Path) -> Option<String> {
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jsonl"))?;
    let bytes = stem.as_bytes();
    let id = if bytes.len() > 17
        && bytes[16] == b'_'
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'Z'
    {
        &stem[17..]
    } else {
        stem
    };
    let trimmed = id.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Return the concrete serving model reported by the upstream provider when
/// available (`replay.response.responseModel`), falling back to the requested
/// `replay.model`.
fn served_model(replay: Option<&Value>) -> Option<&str> {
    replay
        .and_then(|value| value.pointer("/response/responseModel"))
        .and_then(non_empty_string)
        .or_else(|| {
            replay
                .and_then(|value| value.get("model"))
                .and_then(non_empty_string)
        })
}

fn non_empty_string(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Split Mizar's `TokenUsage` into Tokens's five additive buckets.
///
/// Mizar's protocol adapters already subtract cached input (`cacheReadTokens` /
/// `cacheWriteTokens`) out of `inputTokens`, so input buckets are disjoint.
/// `reasoningTokens` is a subset of `outputTokens` (from OpenAI Completions /
/// Responses `reasoning_tokens`), matching `grand_total() = prompt + output`,
/// so we subtract the overlap to avoid counting or billing reasoning twice.
fn tokens_from_usage(usage: &Value) -> TokenBreakdown {
    let output = int_field(usage, "outputTokens").max(0);
    let reasoning = int_field(usage, "reasoningTokens").clamp(0, output);
    TokenBreakdown {
        input: int_field(usage, "inputTokens").max(0),
        output: output - reasoning,
        cache_read: int_field(usage, "cacheReadTokens").max(0),
        cache_write: int_field(usage, "cacheWriteTokens").max(0),
        reasoning,
    }
}

fn int_field(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_session(name: &str, lines: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bucket = dir.path().join("-tmp-demo");
        std::fs::create_dir_all(&bucket).unwrap();
        let path = bucket.join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        (dir, path)
    }

    #[test]
    fn parses_assistant_usage_prefers_response_model_and_deducts_reasoning() {
        let (_dir, path) = write_session(
            "20261213T080000Z_sess-1.jsonl",
            &[
                r#"{"record":"session","id":"sess-1","formatVersion":1,"cwd":"/tmp/demo","createdAtMs":1797120000000,"updatedAtMs":1797120000000,"eventCount":0,"surfaceCount":0}"#,
                r#"{"record":"entry","seq":1,"ts":1797120001000,"event":{"type":"user","text":"hi"}}"#,
                r#"{"record":"entry","seq":2,"ts":1797120002000,"event":{"type":"trace","detail":{"kind":"turn-start","turn":1}}}"#,
                r#"{"record":"entry","seq":3,"ts":1797120005000,"event":{"type":"assistant","blocks":[{"type":"text","text":"hello"}],"replay":{"protocol":"openai-responses","provider":"openai","model":"gpt-5","response":{"id":"resp_1","responseModel":"gpt-5-2026-08-01"}},"usage":{"inputTokens":100,"outputTokens":80,"totalTokens":380,"cacheReadTokens":150,"cacheWriteTokens":50,"reasoningTokens":30}}}"#,
                // StepEnd duplicates the same usage and must be ignored.
                r#"{"record":"entry","seq":4,"ts":1797120005010,"event":{"type":"trace","detail":{"kind":"step-end","turn":1,"step":1,"outcome":"completed","usage":{"inputTokens":100,"outputTokens":80,"totalTokens":380,"cacheReadTokens":150,"cacheWriteTokens":50,"reasoningTokens":30}}}}"#,
                r#"{"record":"header-patch","title":"Fix parser","updatedAtMs":1797120006000}"#,
            ],
        );

        let messages = parse_mizar_file(&path);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.client, "mizar");
        assert_eq!(msg.session_id, "sess-1");
        assert_eq!(msg.provider_id, "openai");
        assert_eq!(msg.model_id, "gpt-5-2026-08-01");
        assert_eq!(msg.timestamp, 1797120005000);
        assert_eq!(msg.tokens.input, 100);
        assert_eq!(msg.tokens.output, 50);
        assert_eq!(msg.tokens.reasoning, 30);
        assert_eq!(msg.tokens.cache_read, 150);
        assert_eq!(msg.tokens.cache_write, 50);
        assert_eq!(msg.tokens.total(), 380);
        assert!(msg.is_turn_start);
        assert_eq!(msg.session_title.as_deref(), Some("Fix parser"));
        assert_eq!(msg.workspace_key.as_deref(), Some("/tmp/demo"));
    }

    #[test]
    fn skips_inclusive_fork_prefix_and_counts_only_child_entries() {
        let (_dir, path) = write_session(
            "20261213T081000Z_child-1.jsonl",
            &[
                r#"{"record":"session","id":"child-1","formatVersion":1,"cwd":"/tmp/demo","parentId":"parent-1","forkSeq":3,"createdAtMs":1797120600000,"updatedAtMs":1797120600000,"eventCount":0,"surfaceCount":0}"#,
                // Inherited entry at exact boundary seq == forkSeq (must be skipped).
                r#"{"record":"entry","seq":3,"ts":1797120005000,"event":{"type":"assistant","blocks":[],"replay":{"protocol":"anthropic-messages","provider":"anthropic","model":"claude-sonnet-4-6","response":{"id":"msg_parent","responseModel":"claude-sonnet-4-6"}},"usage":{"inputTokens":200,"outputTokens":40}}}"#,
                // Child's own entry (seq > forkSeq, must be counted).
                r#"{"record":"entry","seq":4,"ts":1797120605000,"event":{"type":"user","text":"continue"}}"#,
                r#"{"record":"entry","seq":5,"ts":1797120608000,"event":{"type":"assistant","blocks":[],"replay":{"protocol":"anthropic-messages","provider":"anthropic","model":"claude-sonnet-4-6","response":{"id":"msg_child","responseModel":"claude-sonnet-4-6"}},"usage":{"inputTokens":50,"outputTokens":25,"cacheReadTokens":300,"cacheWriteTokens":20}}}"#,
            ],
        );

        let messages = parse_mizar_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "child-1");
        assert_eq!(messages[0].tokens.input, 50);
        assert_eq!(messages[0].tokens.output, 25);
        assert_eq!(messages[0].tokens.cache_read, 300);
        assert_eq!(messages[0].tokens.cache_write, 20);
        assert!(messages[0].is_turn_start);
    }

    #[test]
    fn falls_back_to_selection_when_interrupted_assistant_lacks_replay() {
        let (_dir, path) = write_session(
            "20261213T082000Z_sess-int.jsonl",
            &[
                r#"{"record":"session","id":"sess-int","formatVersion":1,"cwd":"/tmp/demo","createdAtMs":1797121200000,"updatedAtMs":1797121200000,"eventCount":0,"surfaceCount":0}"#,
                r#"{"record":"entry","seq":1,"ts":1797121201000,"event":{"type":"selection","provider":"deepseek","model":"deepseek-reasoner"}}"#,
                r#"{"record":"entry","seq":2,"ts":1797121202000,"event":{"type":"assistant","blocks":[{"type":"text","text":"partial"}],"usage":{"inputTokens":40,"outputTokens":10,"reasoningTokens":15}}}"#,
            ],
        );

        let messages = parse_mizar_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id, "deepseek");
        assert_eq!(messages[0].model_id, "deepseek-reasoner");
        // Reasoning is clamped to outputTokens so output never goes negative.
        assert_eq!(messages[0].tokens.output, 0);
        assert_eq!(messages[0].tokens.reasoning, 10);
    }

    #[test]
    fn tolerates_corrupt_lines_duplicate_seqs_and_handoff_events() {
        let (_dir, path) = write_session(
            "20261213T083000Z_sess-handoff.jsonl",
            &[
                r#"{"record":"session","id":"sess-handoff","formatVersion":1,"cwd":"/tmp/demo","createdAtMs":1797121800000,"updatedAtMs":1797121800000,"eventCount":0,"surfaceCount":0}"#,
                r#"this is not json"#,
                r#"{"record":"entry","seq":1,"ts":1797121801000,"event":{"type":"assistant","blocks":[],"replay":{"protocol":"openai-completions","provider":"openai","model":"gpt-5","response":{"id":"chatcmpl-1"}},"usage":{"inputTokens":10,"outputTokens":5}}}"#,
                // Duplicate seq must be ignored (keep first).
                r#"{"record":"entry","seq":1,"ts":1797121802000,"event":{"type":"assistant","blocks":[],"replay":{"protocol":"openai-completions","provider":"openai","model":"gpt-5","response":{"id":"chatcmpl-dup"}},"usage":{"inputTokens":99,"outputTokens":99}}}"#,
                // Handoff seals old history without rewriting or duplicating entries.
                r#"{"record":"entry","seq":2,"ts":1797121803000,"event":{"type":"handoff","meta":{"id":"seg-001","kind":"model","title":"Part 1","seqStart":1,"seqEnd":1},"summary":"done","firstKeptSeq":2}}"#,
                r#"{"record":"entry","seq":3,"ts":1797121804000,"event":{"type":"assistant","blocks":[],"replay":{"protocol":"openai-completions","provider":"openai","model":"gpt-5","response":{"id":"chatcmpl-2"}},"usage":{"inputTokens":20,"outputTokens":10}}}"#,
            ],
        );

        let messages = parse_mizar_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[1].tokens.input, 20);
    }

    #[test]
    fn dedup_key_collapses_identical_records_across_untagged_fork_copies() {
        let record = r#"{"record":"entry","seq":2,"ts":1797121900000,"event":{"type":"assistant","blocks":[],"replay":{"protocol":"openai-responses","provider":"openai","model":"gpt-5","response":{"id":"resp-shared","responseModel":"gpt-5"}},"usage":{"inputTokens":100,"outputTokens":20}}}"#;
        let (_dir_a, path_a) = write_session(
            "20261213T083100Z_parent.jsonl",
            &[
                r#"{"record":"session","id":"parent","formatVersion":1,"cwd":"/tmp/demo","createdAtMs":1797121860000,"updatedAtMs":1797121860000,"eventCount":0,"surfaceCount":0}"#,
                record,
            ],
        );
        let (_dir_b, path_b) = write_session(
            "20261213T083200Z_child.jsonl",
            &[
                r#"{"record":"session","id":"child","formatVersion":1,"cwd":"/tmp/demo","createdAtMs":1797121920000,"updatedAtMs":1797121920000,"eventCount":0,"surfaceCount":0}"#,
                record,
            ],
        );

        let a = parse_mizar_file(&path_a);
        let b = parse_mizar_file(&path_b);
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].dedup_key, b[0].dedup_key);
    }
}
