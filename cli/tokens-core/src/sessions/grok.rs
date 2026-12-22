//! Grok Build session parser.
//!
//! Grok Build writes JSON-RPC session updates under
//! `~/.grok/sessions/<urlencoded-workspace>/<session-id>/updates.jsonl`,
//! agent-host session usage snapshots under
//! `~/.grok/agent-host/sessions/<session-id>/usage.json` (with sibling
//! `meta.json` and `grok-session-model`), and per-inference token breakdowns to
//! `~/.grok/logs/unified.jsonl`.
//! Session rollups also land in sibling `signals.json` (including
//! `totalTokensBeforeCompaction` and `contextTokensUsed`). Legacy update logs
//! expose cumulative `totalTokens` counters without a stable input/output
//! split, so this parser records per-turn positive total-token deltas as input
//! tokens and reconciles any remaining `signals.json` total so compacted
//! sessions are not under-counted.

use super::utils::{
    extract_i64, extract_string, file_modified_timestamp_ms, lossy_lines, parse_timestamp_value,
    read_file_or_none,
};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use crate::TokenBreakdown;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const CLIENT_ID: &str = "grok";
const PROVIDER_ID: &str = "xai";
const UNKNOWN_MODEL: &str = "grok-unknown";
const UNIFIED_LOG_DEDUP_PREFIX: &str = "grok-unified:";
// Preserve attribution provenance through the source cache without changing
// the identity of a mirrored inference or the shared message format.
const METADATA_MODEL_PREFIX: &str = "metadata:grok-unified:";
const AGENT_HOST_USAGE_DEDUP_PREFIX: &str = "grok-agent-host:";

type UnifiedGeneration = u64;
type UnifiedProcessKey = (i64, UnifiedGeneration);
type UnifiedProcessSessionKey = (i64, UnifiedGeneration, String);
type UnifiedSessionTree = Vec<(PathBuf, Vec<PathBuf>)>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UnifiedChildScope {
    pid: i64,
    generation: UnifiedGeneration,
    session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnifiedModelEvidence {
    Unique(String),
    Conflict,
}

#[derive(Debug, Default)]
struct UnifiedChildEvidence {
    known_scopes: HashSet<UnifiedChildScope>,
    child_models: HashMap<UnifiedChildScope, UnifiedModelEvidence>,
    terminal_scopes: HashSet<UnifiedChildScope>,
    terminal_models: HashMap<UnifiedChildScope, UnifiedModelEvidence>,
    child_session_ids: HashSet<String>,
}

fn authoritative_model(value: Option<&Value>) -> Option<String> {
    extract_string(value).and_then(|model| {
        let model = model.trim();
        (!model.is_empty() && model != UNKNOWN_MODEL).then(|| model.to_string())
    })
}

fn record_model_evidence(
    evidence: &mut HashMap<UnifiedChildScope, UnifiedModelEvidence>,
    scope: &UnifiedChildScope,
    model: String,
) {
    match evidence.entry(scope.clone()) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(UnifiedModelEvidence::Unique(model));
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => match entry.get() {
            UnifiedModelEvidence::Unique(existing) if existing == &model => {}
            UnifiedModelEvidence::Unique(_) | UnifiedModelEvidence::Conflict => {
                entry.insert(UnifiedModelEvidence::Conflict);
            }
        },
    }
}

fn current_unified_generation(
    generations: &mut HashMap<i64, UnifiedGeneration>,
    pid: i64,
) -> UnifiedGeneration {
    *generations.entry(pid).or_insert(0)
}

fn advance_unified_generation(generations: &mut HashMap<i64, UnifiedGeneration>, pid: i64) {
    let generation = generations.entry(pid).or_insert(0);
    *generation = generation.saturating_add(1);
}

fn unified_subagent_id(value: &Value) -> Option<String> {
    extract_string(value.get("ctx")?.get("subagent_id")).filter(|id| !id.trim().is_empty())
}

fn unified_child_scope(
    value: &Value,
    generations: &mut HashMap<i64, UnifiedGeneration>,
) -> Option<UnifiedChildScope> {
    let pid = required_non_negative_i64(value.get("pid"))?;
    Some(UnifiedChildScope {
        pid,
        generation: current_unified_generation(generations, pid),
        session_id: unified_subagent_id(value)?,
    })
}

fn unified_spawn_model(value: &Value) -> Option<String> {
    let context = value.get("ctx")?;
    authoritative_model(context.get("effective_model"))
        .or_else(|| authoritative_model(context.get("effective_model_raw")))
}

fn unified_terminal_model(value: &Value) -> Option<String> {
    authoritative_model(value.get("ctx")?.get("effective_model"))
}

fn unique_child_model<'a>(
    evidence: &'a UnifiedChildEvidence,
    scope: &UnifiedChildScope,
) -> Option<&'a str> {
    let UnifiedModelEvidence::Unique(model) = evidence.child_models.get(scope)? else {
        return None;
    };
    Some(model)
}

fn unique_terminal_model<'a>(
    evidence: &'a UnifiedChildEvidence,
    scope: &UnifiedChildScope,
) -> Option<&'a str> {
    if !evidence.terminal_scopes.contains(scope) {
        return None;
    }
    let UnifiedModelEvidence::Unique(terminal_model) = evidence.terminal_models.get(scope)? else {
        return None;
    };
    let child_model = unique_child_model(evidence, scope)?;
    (terminal_model == child_model).then_some(child_model)
}

fn has_conflicting_child_evidence(
    evidence: &UnifiedChildEvidence,
    scope: &UnifiedChildScope,
) -> bool {
    matches!(
        evidence.child_models.get(scope),
        Some(UnifiedModelEvidence::Conflict)
    ) || matches!(
        evidence.terminal_models.get(scope),
        Some(UnifiedModelEvidence::Conflict)
    )
}

#[derive(Debug, Clone)]
struct GrokMetadata {
    session_id: String,
    model_id: Option<String>,
    timestamp: i64,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
}

#[derive(Debug, Clone)]
struct ActiveTurn {
    baseline_total: i64,
    max_total: i64,
    timestamp: i64,
    model_id: String,
    turn_index: usize,
}

#[derive(Debug, Clone)]
struct GrokUsage {
    tokens: TokenBreakdown,
    model_calls: i64,
}

impl GrokUsage {
    fn from_update(value: &Value) -> Option<Self> {
        let usage = get_path(value, &["params", "update", "usage"])?;
        Self::from_usage_object(usage)
    }

    fn from_usage_object(usage: &Value) -> Option<Self> {
        let raw_input = usage_value(
            usage,
            &[
                "inputTokens",
                "input_tokens",
                "promptTokens",
                "prompt_tokens",
            ],
        );
        let raw_output = usage_value(
            usage,
            &[
                "outputTokens",
                "output_tokens",
                "completionTokens",
                "completion_tokens",
            ],
        );
        let cache_read = usage_value(
            usage,
            &[
                "cachedReadTokens",
                "cached_read_tokens",
                "cacheReadTokens",
                "cache_read_tokens",
                "cache_read_input_tokens",
            ],
        );
        let cache_write = usage_value(
            usage,
            &[
                "cachedWriteTokens",
                "cached_write_tokens",
                "cacheWriteTokens",
                "cache_write_tokens",
                "cacheCreationTokens",
                "cache_creation_tokens",
                "cache_creation_input_tokens",
            ],
        );
        let reasoning = usage_value(
            usage,
            &[
                "reasoningTokens",
                "reasoning_tokens",
                "thoughtTokens",
                "thought_tokens",
                "thinkingTokens",
                "thinking_tokens",
            ],
        );
        let reported_total = usage
            .get("totalTokens")
            .or_else(|| usage.get("total_tokens"))
            .and_then(|value| extract_i64(Some(value)))
            .map(|value| value.max(0));
        let model_calls = extract_model_calls(usage);

        // Grok's `inputTokens` includes the `cachedReadTokens` subset, and its
        // `outputTokens` includes the `reasoningTokens` subset. The reported
        // total is input + output, so split those overlaps before handing the
        // values to TokenBreakdown, whose buckets are additive.
        let inclusive_total = raw_input.saturating_add(raw_output);
        // The surrounding Grok usage contract treats input/output as inclusive
        // buckets even when the optional aggregate total is absent. Do not
        // require the redundant total field before removing the nested cache
        // and reasoning buckets.
        let reported_total_is_inclusive =
            reported_total.is_none() || reported_total == Some(inclusive_total);
        let (input, output, cache_read, reasoning) = if reported_total_is_inclusive {
            // An inconsistent subset cannot add tokens beyond its parent total.
            let cache_read = cache_read.min(raw_input);
            let reasoning = reasoning.min(raw_output);
            (
                raw_input - cache_read,
                raw_output - reasoning,
                cache_read,
                reasoning,
            )
        } else {
            (raw_input, raw_output, cache_read, reasoning)
        };

        if input == 0 && output == 0 && cache_read == 0 && cache_write == 0 && reasoning == 0 {
            return None;
        }

        Some(Self {
            tokens: TokenBreakdown {
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            },
            model_calls,
        })
    }
}

const MODEL_CALL_KEYS: &[&str] = &[
    "modelCalls",
    "model_calls",
    "modelCallCount",
    "model_call_count",
];

fn model_usage_object(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    value
        .get("modelUsage")
        .or_else(|| value.get("model_usage"))
        .and_then(Value::as_object)
}

fn extract_direct_model_calls(usage: &Value) -> Option<i64> {
    MODEL_CALL_KEYS
        .iter()
        .find_map(|key| extract_i64(usage.get(*key)))
        .filter(|calls| *calls > 0)
}

fn extract_explicit_model_calls(usage: &Value) -> Option<i64> {
    if let Some(direct) = extract_direct_model_calls(usage) {
        return Some(direct);
    }

    if let Some(models) = model_usage_object(usage) {
        if !models.is_empty() {
            let sum = models.values().try_fold(0i64, |total, entry| {
                extract_direct_model_calls(entry).and_then(|calls| total.checked_add(calls))
            });
            if let Some(sum) = sum.filter(|sum| *sum > 0) {
                return Some(sum);
            }
        }
    }

    None
}

fn extract_model_calls(usage: &Value) -> i64 {
    extract_explicit_model_calls(usage).unwrap_or(1)
}

fn usage_value(value: &Value, keys: &[&str]) -> i64 {
    keys.iter()
        .find_map(|key| extract_i64(value.get(*key)))
        .unwrap_or(0)
        .max(0)
}

fn message_from_tokens(
    metadata: &GrokMetadata,
    model_id: String,
    timestamp: i64,
    tokens: TokenBreakdown,
    dedup_key: String,
    is_turn_start: bool,
) -> UnifiedMessage {
    let mut message = UnifiedMessage::new_with_dedup(
        CLIENT_ID,
        if model_id.trim().is_empty() {
            UNKNOWN_MODEL.to_string()
        } else {
            model_id
        },
        PROVIDER_ID,
        metadata.session_id.clone(),
        timestamp,
        tokens,
        0.0,
        Some(dedup_key),
    );
    message.set_workspace(
        metadata.workspace_key.clone(),
        metadata.workspace_label.clone(),
    );
    message.is_turn_start = is_turn_start;
    message
}

impl ActiveTurn {
    fn new(baseline_total: i64, timestamp: i64, model_id: String, turn_index: usize) -> Self {
        Self {
            baseline_total,
            max_total: baseline_total,
            timestamp,
            model_id,
            turn_index,
        }
    }

    fn observe_total(&mut self, total: i64, timestamp: i64) {
        if total > self.max_total {
            self.max_total = total;
            self.timestamp = timestamp;
        }
    }

    fn into_message(self, metadata: &GrokMetadata) -> Option<UnifiedMessage> {
        let token_delta = self.max_total.saturating_sub(self.baseline_total);
        if token_delta <= 0 {
            return None;
        }

        let model_id = if self.model_id.trim().is_empty() {
            UNKNOWN_MODEL.to_string()
        } else {
            self.model_id
        };

        Some(message_from_tokens(
            metadata,
            model_id,
            self.timestamp,
            TokenBreakdown {
                input: token_delta,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            format!("grok:{}:{}", metadata.session_id, self.turn_index),
            true,
        ))
    }
}

pub fn parse_grok_updates_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("updates.jsonl") {
        return Vec::new();
    }

    let metadata = read_metadata(path);
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };

    let mut fallback_messages = Vec::new();
    let mut usage_messages = Vec::new();
    let mut current_model = metadata
        .model_id
        .clone()
        .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
    let mut last_total: Option<i64> = None;
    let mut last_total_timestamp = metadata.timestamp;
    let mut active_turn: Option<ActiveTurn> = None;
    let mut turn_index = 0usize;
    let mut usage_index = 0usize;

    for line in lossy_lines(BufReader::new(file)) {
        if line.trim().is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(model_id) = extract_model_id(&value) {
            current_model = model_id;
            if let Some(turn) = active_turn.as_mut() {
                if turn.model_id == UNKNOWN_MODEL {
                    turn.model_id = current_model.clone();
                }
            }
        }

        let timestamp = extract_timestamp_ms(&value).unwrap_or(metadata.timestamp);
        if is_user_message_chunk(&value) {
            if let Some(turn) = active_turn.take() {
                if let Some(message) = turn.into_message(&metadata) {
                    fallback_messages.push(message);
                }
            }

            active_turn = Some(ActiveTurn::new(
                last_total.unwrap_or(0),
                timestamp,
                current_model.clone(),
                turn_index,
            ));
            turn_index = turn_index.saturating_add(1);
        }

        if let Some(usage) = GrokUsage::from_update(&value) {
            let model_id = if current_model != UNKNOWN_MODEL {
                current_model.clone()
            } else {
                get_path(&value, &["params", "update", "usage", "modelUsage"])
                    .and_then(Value::as_object)
                    .and_then(|models| (models.len() == 1).then(|| models.keys().next().cloned()))
                    .flatten()
                    .or_else(|| metadata.model_id.clone())
                    .unwrap_or_else(|| UNKNOWN_MODEL.to_string())
            };
            let event_id = get_path(&value, &["params", "_meta", "eventId"])
                .and_then(|value| extract_string(Some(value)))
                .unwrap_or_else(|| format!("turn-{usage_index}"));
            // `eventId` is not unique: Grok reuses it across usage records, so
            // keying on it alone gave distinct turns byte-identical keys. The
            // Grok lane in `lib.rs` does not collapse duplicate keys today —
            // it only runs `prefer_unified_log_messages` — so this is not
            // currently load-bearing, but a per-record-unique key is correct on
            // its own merits and cheap insurance against any consumer that does
            // key on it. The position of the record within the file
            // disambiguates them and stays stable across re-parses of an
            // unchanged file, which the on-disk message cache this key feeds
            // requires. Note the key is only unique within one file; it is not
            // a global identity.
            usage_messages.push(message_from_tokens(
                &metadata,
                model_id,
                timestamp,
                usage.tokens,
                format!(
                    "grok:{}:usage:{usage_index}:{event_id}",
                    metadata.session_id
                ),
                true,
            ));
            usage_index = usage_index.saturating_add(1);
        }

        let Some(total_tokens) = extract_total_tokens(&value) else {
            continue;
        };
        if total_tokens < 0 {
            continue;
        }

        match last_total {
            Some(previous) if total_tokens < previous => {
                // Grok sometimes repeats or rewinds intermediate counters while
                // streaming tool updates. Treat cumulative totals as monotonic.
                continue;
            }
            Some(previous) if total_tokens == previous => {
                last_total_timestamp = timestamp;
            }
            Some(previous) => {
                if active_turn.is_none() {
                    active_turn = Some(ActiveTurn::new(
                        previous,
                        timestamp,
                        current_model.clone(),
                        turn_index,
                    ));
                    turn_index = turn_index.saturating_add(1);
                }
                if let Some(turn) = active_turn.as_mut() {
                    turn.observe_total(total_tokens, timestamp);
                }
                last_total_timestamp = timestamp;
                last_total = Some(total_tokens);
            }
            None => {
                if let Some(turn) = active_turn.as_mut() {
                    turn.observe_total(total_tokens, timestamp);
                }
                last_total_timestamp = timestamp;
                last_total = Some(total_tokens);
            }
        }
    }

    if let Some(turn) = active_turn {
        if let Some(message) = turn.into_message(&metadata) {
            fallback_messages.push(message);
        }
    }

    if fallback_messages.is_empty() && usage_messages.is_empty() {
        if let Some(total_tokens) = last_total.filter(|tokens| *tokens > 0) {
            let aggregate_turn = ActiveTurn {
                baseline_total: 0,
                max_total: total_tokens,
                timestamp: last_total_timestamp,
                model_id: current_model.clone(),
                turn_index: 0,
            };
            if let Some(message) = aggregate_turn.into_message(&metadata) {
                fallback_messages.push(message);
            }
        }
    }

    if usage_messages.is_empty() {
        append_signals_reconciliation(path, &metadata, &mut fallback_messages, &current_model);
        return fallback_messages;
    }

    // A usage record is emitted when a turn completes. Keep only cumulative
    // counter activity newer than the latest completed turn as a best-effort
    // representation of a currently running turn; older fallback messages are
    // the same work already covered by authoritative usage records.
    let latest_usage_timestamp = usage_messages
        .iter()
        .map(|message| message.timestamp)
        .max()
        .unwrap_or(0);
    usage_messages.extend(
        fallback_messages
            .into_iter()
            .filter(|message| message.timestamp > latest_usage_timestamp),
    );
    usage_messages
}

/// Parse Grok Build's append-only unified log. Each
/// `shell.turn.inference_done` record reports a prompt total that includes
/// cached prompt tokens and a completion total that includes reasoning tokens.
/// Store the non-overlapping component buckets so the breakdown remains
/// additive and the source totals are preserved.
pub fn parse_grok_unified_log_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("unified.jsonl") {
        return Vec::new();
    }

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let prefix_len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    parse_grok_unified_log_snapshot(path, &mut file, prefix_len)
}

#[cfg(test)]
fn parse_grok_unified_log_file_with_prefix(path: &Path, prefix_len: u64) -> Vec<UnifiedMessage> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    parse_grok_unified_log_snapshot(path, &mut file, prefix_len)
}

fn parse_grok_unified_log_snapshot(
    path: &Path,
    file: &mut std::fs::File,
    prefix_len: u64,
) -> Vec<UnifiedMessage> {
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let evidence = collect_unified_child_evidence(file, prefix_len);
    if file.seek(SeekFrom::Start(0)).is_err() {
        return Vec::new();
    }

    let metadata_by_session = read_unified_session_metadata(path);
    let mut generations = HashMap::new();
    let mut fallback_model_by_pid: HashMap<UnifiedProcessKey, String> = HashMap::new();
    let mut model_by_pid_and_session: HashMap<UnifiedProcessSessionKey, String> = HashMap::new();
    let mut model_by_session = HashMap::new();
    let mut seen = HashSet::new();
    let mut messages = Vec::new();

    for line in lossy_lines(BufReader::new(file).take(prefix_len)) {
        if line.trim().is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if let Some(pid) = unified_log_process_start_pid(&value) {
            // The unified log survives process restarts, so an OS-reused PID
            // must not inherit model authority from the previous process.
            advance_unified_generation(&mut generations, pid);
            continue;
        }

        let message_name = value.get("msg").and_then(Value::as_str);
        match message_name {
            Some("subagent read parent config (live)") => {
                if let Some((pid, model_id)) = unified_log_parent_model(&value) {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                }
                continue;
            }
            Some("subagent model resolved") => {
                if let Some((pid, model_id)) = unified_log_parent_model(&value) {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                    continue;
                }
            }
            Some("subagent spawn credentials") => {
                if let Some((pid, model_id)) = unified_log_parent_model(&value) {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                }
                if let Some(scope) = unified_child_scope(&value, &mut generations) {
                    if let Some(model_id) = unified_spawn_model(&value) {
                        if unique_child_model(&evidence, &scope) == Some(model_id.as_str()) {
                            model_by_pid_and_session
                                .entry((scope.pid, scope.generation, scope.session_id))
                                .or_insert(model_id);
                        }
                    }
                }
                continue;
            }
            Some("subagent completed") | Some("subagent failed") => {
                if let Some(scope) = unified_child_scope(&value, &mut generations) {
                    if let Some(model_id) = unified_terminal_model(&value) {
                        if unique_terminal_model(&evidence, &scope) == Some(model_id.as_str()) {
                            // A terminal record is fallback evidence, never a
                            // rewrite of a model established by an earlier
                            // exact event.
                            model_by_pid_and_session
                                .entry((scope.pid, scope.generation, scope.session_id))
                                .or_insert(model_id);
                        }
                    }
                }
                continue;
            }
            _ => {}
        }

        if let Some((pid, session_id, model_id)) = unified_log_model_change(&value) {
            match (pid, session_id) {
                (Some(pid), Some(session_id)) => {
                    let generation = current_unified_generation(&mut generations, pid);
                    model_by_pid_and_session.insert((pid, generation, session_id), model_id);
                }
                (None, Some(session_id)) => {
                    model_by_pid_and_session.retain(|key, _| {
                        key.2 != session_id || evidence.child_session_ids.contains(&key.2)
                    });
                    model_by_session.insert(session_id, model_id);
                }
                (Some(pid), None) => {
                    let generation = current_unified_generation(&mut generations, pid);
                    fallback_model_by_pid.insert((pid, generation), model_id);
                }
                (None, None) => {}
            }
            continue;
        }

        if message_name != Some("shell.turn.inference_done") {
            continue;
        }

        let Some(session_id) =
            extract_string(value.get("sid")).filter(|session_id| !session_id.trim().is_empty())
        else {
            continue;
        };
        let Some(context) = value.get("ctx") else {
            continue;
        };
        let Some(prompt_tokens) = required_non_negative_i64(context.get("prompt_tokens")) else {
            continue;
        };
        let Some(completion_tokens) = required_non_negative_i64(context.get("completion_tokens"))
        else {
            continue;
        };
        let Some(mut cached_prompt_tokens) =
            optional_non_negative_i64(context.get("cached_prompt_tokens"))
        else {
            continue;
        };
        let Some(reasoning_tokens) = optional_non_negative_i64(context.get("reasoning_tokens"))
        else {
            continue;
        };
        cached_prompt_tokens = cached_prompt_tokens.min(prompt_tokens);

        let loop_index = match context.get("loop_index") {
            Some(value) => {
                let Some(loop_index) = required_non_negative_i64(Some(value)) else {
                    continue;
                };
                loop_index
            }
            None => 1,
        };
        let Some(pid) = optional_non_negative_i64(value.get("pid")) else {
            continue;
        };
        let timestamp = value
            .get("ts")
            .and_then(parse_timestamp_value)
            .unwrap_or(fallback_timestamp);
        let reasoning = reasoning_tokens.min(completion_tokens);
        let mut dedup_key = unified_log_dedup_key(&session_id, &value);
        if !seen.insert(dedup_key.clone()) {
            continue;
        }

        let metadata = metadata_by_session
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| fallback_unified_metadata(&session_id, fallback_timestamp));
        let generation = current_unified_generation(&mut generations, pid);
        let child_scope = value.get("pid").map(|_| UnifiedChildScope {
            pid,
            generation,
            session_id: session_id.clone(),
        });
        let known_scope = child_scope
            .as_ref()
            .is_some_and(|scope| evidence.known_scopes.contains(scope));
        let model_attribution_conflicted = child_scope
            .as_ref()
            .is_some_and(|scope| has_conflicting_child_evidence(&evidence, scope));
        let known_child_session = evidence.child_session_ids.contains(&session_id);
        let exact_model = model_by_pid_and_session
            .get(&(pid, generation, session_id.clone()))
            .cloned();
        let model_id = if model_attribution_conflicted {
            UNKNOWN_MODEL.to_string()
        } else if let Some(model_id) = exact_model {
            model_id
        } else if known_scope {
            child_scope
                .as_ref()
                .and_then(|scope| unique_terminal_model(&evidence, scope))
                .map(str::to_string)
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string())
        } else if known_child_session {
            UNKNOWN_MODEL.to_string()
        } else {
            model_by_session
                .get(&session_id)
                .or_else(|| fallback_model_by_pid.get(&(pid, generation)))
                .cloned()
                .or_else(|| {
                    let model = metadata.model_id.clone()?;
                    dedup_key.insert_str(0, "metadata:");
                    Some(model)
                })
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string())
        };
        let mut message = message_from_tokens(
            &metadata,
            model_id,
            timestamp,
            TokenBreakdown {
                input: prompt_tokens.saturating_sub(cached_prompt_tokens),
                output: completion_tokens.saturating_sub(reasoning),
                cache_read: cached_prompt_tokens,
                cache_write: 0,
                reasoning,
            },
            dedup_key,
            loop_index == 1,
        );
        message.model_attribution_conflicted = model_attribution_conflicted;
        message.session_id = session_id;
        message.message_count = i32::from(message.is_turn_start);
        messages.push(message);
    }

    messages
}

fn collect_unified_child_evidence(
    file: &mut std::fs::File,
    prefix_len: u64,
) -> UnifiedChildEvidence {
    let mut evidence = UnifiedChildEvidence::default();
    let mut generations = HashMap::new();

    for line in lossy_lines(BufReader::new(file).take(prefix_len)) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(pid) = unified_log_process_start_pid(&value) {
            advance_unified_generation(&mut generations, pid);
            continue;
        }

        let message_name = value.get("msg").and_then(Value::as_str);
        let is_spawn = message_name == Some("subagent spawn credentials");
        let is_terminal = matches!(message_name, Some("subagent completed" | "subagent failed"));
        if !is_spawn && !is_terminal {
            continue;
        }
        let Some(subagent_id) = unified_subagent_id(&value) else {
            continue;
        };
        evidence.child_session_ids.insert(subagent_id);
        let Some(scope) = unified_child_scope(&value, &mut generations) else {
            continue;
        };
        evidence.known_scopes.insert(scope.clone());
        if is_terminal {
            evidence.terminal_scopes.insert(scope.clone());
        }

        let model_id = if is_spawn {
            unified_spawn_model(&value)
        } else {
            unified_terminal_model(&value)
        };
        let Some(model_id) = model_id else {
            continue;
        };
        record_model_evidence(&mut evidence.child_models, &scope, model_id.clone());
        if is_terminal {
            record_model_evidence(&mut evidence.terminal_models, &scope, model_id);
        }
    }

    evidence
}

/// Parse a Grok Build agent-host `usage.json` snapshot under
/// `~/.grok/agent-host/sessions/<session-id>/usage.json`, reading sibling
/// `meta.json` and `grok-session-model` for workspace and fallback metadata.
///
/// Legacy Grok 1.x session directories under `~/.grok/sessions/` also write a
/// companion `usage.json` beside `updates.jsonl` (often with `-build` model
/// IDs and rolled-up cancelled turns). Skip any `usage.json` that sits next to
/// `updates.jsonl` so `updates.jsonl` remains the sole source for legacy
/// sessions.
///
/// Message counts follow `tokens`'s turn-based Grok convention (`1` on the
/// first model row of each turn and `0` on additional models of the same turn,
/// or `turnCount` on a session rollup). Exact `modelCalls` and the snapshot's
/// explicit `updatedAt` are encoded in the agent-host `dedup_key` metadata tag
/// (`:ah;c=<calls>[;u=<updated_at>][;s=<lower_bound>]`) so snapshot selection and unified-log
/// call-count matching survive warm cache scans without changing the shared
/// `UnifiedMessage` layout.
pub fn parse_grok_agent_host_usage_file(path: &Path) -> Vec<UnifiedMessage> {
    if path.file_name().and_then(|name| name.to_str()) != Some("usage.json") {
        return Vec::new();
    }
    if sibling(path, "updates.jsonl").is_some_and(|updates| updates.is_file()) {
        return Vec::new();
    }
    let Some(value) =
        read_file_or_none(path).and_then(|data| serde_json::from_slice::<Value>(&data).ok())
    else {
        return Vec::new();
    };
    let Some(root) = value.as_object() else {
        return Vec::new();
    };
    let turns = root.get("turns").and_then(Value::as_array);
    let session_obj = root.get("session").filter(|v| v.is_object());
    if turns.is_none() && session_obj.is_none() {
        return Vec::new();
    }

    let (metadata, explicit_updated_at) = read_agent_host_metadata(path, &value, session_obj);
    let session_model = session_obj
        .and_then(|session| agent_host_fallback_model(session, None))
        .or_else(|| metadata.model_id.clone());

    let mut emitted: Vec<(UnifiedMessage, i64)> = Vec::new();
    let mut emitted_turns: i64 = 0;
    let mut seen_turn_keys: HashSet<String> = HashSet::new();
    if let Some(turns) = turns {
        for (index, turn) in turns.iter().enumerate().filter(|(_, t)| t.is_object()) {
            let completion_ts = first_timestamp_ms(
                turn,
                &["endedAt", "ended_at", "completedAt", "completed_at"],
            );
            let start_ts = first_timestamp_ms(turn, &["startedAt", "started_at"]);
            // Some snapshots only record completion. Limit inferred overlap
            // to nearby calls rather than swallowing unrelated earlier history.
            let lower_bound =
                completion_ts.map(|end| start_ts.unwrap_or_else(|| end.saturating_sub(30_000)));
            let (timestamp, started_only) = match completion_ts {
                Some(ts) => (ts, false),
                None => match start_ts {
                    Some(ts) => (ts, true),
                    None => (metadata.timestamp, false),
                },
            };
            let base_turn_key = first_non_empty_str(turn, &["turnId", "turn_id"])
                .map(|id| format!("id:{id}"))
                .or_else(|| {
                    first_non_negative_i64(turn, &["turnNumber", "turn_number"])
                        .map(|n| format!("num:{n}"))
                })
                .unwrap_or_else(|| format!("idx:{index}"));
            let turn_key = if seen_turn_keys.insert(base_turn_key.clone()) {
                base_turn_key
            } else {
                let mut suffix = index;
                loop {
                    let disambiguated = format!("{base_turn_key}#{suffix}");
                    if seen_turn_keys.insert(disambiguated.clone()) {
                        break disambiguated;
                    }
                    suffix += 1;
                }
            };

            let turn_rows = agent_host_model_rows(turn, session_model.as_deref());
            if !turn_rows.is_empty() {
                emitted_turns = emitted_turns.saturating_add(1);
            }
            for (model_index, (model_id, usage)) in turn_rows.into_iter().enumerate() {
                let turn_segment = if started_only { "turn-started" } else { "turn" };
                let suffix = format!(":{turn_segment}:{turn_key}:{model_id}");
                let key = format_agent_host_dedup_key(
                    &metadata.session_id,
                    usage.model_calls,
                    explicit_updated_at,
                    lower_bound,
                    &suffix,
                );
                let calls = usage.model_calls.max(1);
                let is_turn_start = model_index == 0;
                emitted.push((
                    agent_host_message(
                        &metadata,
                        model_id,
                        timestamp,
                        usage.tokens,
                        key,
                        is_turn_start,
                        i32::from(is_turn_start),
                    ),
                    calls,
                ));
            }
        }
    }

    if let Some(session) = session_obj {
        let session_turn_count = first_non_negative_i64(session, &["turnCount", "turn_count"])
            .filter(|&n| n > 0)
            .unwrap_or(1);
        if emitted.is_empty() {
            let session_segment = if explicit_updated_at.is_some() {
                "session"
            } else {
                "session-unbounded"
            };
            let primary_count = session_turn_count.clamp(1, i64::from(i32::MAX)) as i32;
            for (model_index, (model_id, usage)) in
                agent_host_model_rows(session, metadata.model_id.as_deref())
                    .into_iter()
                    .enumerate()
            {
                let suffix = format!(":{session_segment}:{model_id}");
                let key = format_agent_host_dedup_key(
                    &metadata.session_id,
                    usage.model_calls,
                    explicit_updated_at,
                    None,
                    &suffix,
                );
                let calls = usage.model_calls.max(1);
                let is_turn_start = model_index == 0;
                emitted.push((
                    agent_host_message(
                        &metadata,
                        model_id,
                        metadata.timestamp,
                        usage.tokens,
                        key,
                        is_turn_start,
                        if is_turn_start { primary_count } else { 0 },
                    ),
                    calls,
                ));
            }
        } else if let Some(session_usage) = GrokUsage::from_usage_object(session) {
            append_agent_host_session_gap(
                &metadata,
                explicit_updated_at,
                session,
                &session_usage,
                session_turn_count,
                emitted_turns,
                &mut emitted,
            );
        }
    }

    emitted.into_iter().map(|(msg, _)| msg).collect()
}

fn format_agent_host_dedup_key(
    session_id: &str,
    calls: i64,
    explicit_updated_at: Option<i64>,
    turn_start: Option<i64>,
    suffix: &str,
) -> String {
    let calls = calls.max(1);
    let updated = explicit_updated_at
        .map(|ts| format!(";u={ts}"))
        .unwrap_or_default();
    let start = turn_start.map(|ts| format!(";s={ts}")).unwrap_or_default();
    format!("{AGENT_HOST_USAGE_DEDUP_PREFIX}{session_id}:ah;c={calls}{updated}{start}{suffix}")
}

fn append_agent_host_session_gap(
    metadata: &GrokMetadata,
    explicit_updated_at: Option<i64>,
    session: &Value,
    session_usage: &GrokUsage,
    session_turn_count: i64,
    emitted_turns: i64,
    emitted: &mut Vec<(UnifiedMessage, i64)>,
) {
    let mut covered = TokenBreakdown::default();
    let mut covered_calls = 0i64;
    for (msg, calls) in emitted.iter() {
        covered.add_assign_saturating(&msg.tokens);
        covered_calls = covered_calls.saturating_add((*calls).max(0));
    }
    let gap_total = session_usage.tokens.total().saturating_sub(covered.total());
    if gap_total <= 0 {
        return;
    }

    let s = &session_usage.tokens;
    let gap_tokens = if s.input >= covered.input
        && s.output >= covered.output
        && s.cache_read >= covered.cache_read
        && s.cache_write >= covered.cache_write
        && s.reasoning >= covered.reasoning
    {
        TokenBreakdown {
            input: s.input - covered.input,
            output: s.output - covered.output,
            cache_read: s.cache_read - covered.cache_read,
            cache_write: s.cache_write - covered.cache_write,
            reasoning: s.reasoning - covered.reasoning,
        }
    } else {
        TokenBreakdown {
            input: gap_total,
            ..Default::default()
        }
    };
    let latest_turn_ts = emitted.iter().map(|(msg, _)| msg.timestamp).max();
    // Anchor the session remainder to the snapshot's explicit `updatedAt` when
    // present (so trailing turns written after the last recorded turn keep their
    // completion clock for unified-log deduplication), falling back to the
    // latest turn timestamp when only file mtime is available.
    let timestamp = explicit_updated_at
        .or(latest_turn_ts)
        .unwrap_or(metadata.timestamp);
    let model_id = agent_host_fallback_model(session, metadata.model_id.as_deref())
        .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
    let gap_calls = session_usage
        .model_calls
        .saturating_sub(covered_calls)
        .max(1);
    let gap_turns = session_turn_count
        .saturating_sub(emitted_turns)
        .clamp(1, i64::from(i32::MAX)) as i32;
    let gap_segment = if explicit_updated_at.is_some() {
        ":session-gap"
    } else {
        ":session-gap-unbounded"
    };
    let key = format_agent_host_dedup_key(
        &metadata.session_id,
        gap_calls,
        explicit_updated_at,
        None,
        gap_segment,
    );
    emitted.push((
        agent_host_message(
            metadata, model_id, timestamp, gap_tokens, key, true, gap_turns,
        ),
        gap_calls,
    ));
}

fn agent_host_message(
    metadata: &GrokMetadata,
    model_id: String,
    timestamp: i64,
    tokens: TokenBreakdown,
    dedup_key: String,
    is_turn_start: bool,
    message_count: i32,
) -> UnifiedMessage {
    let mut message = message_from_tokens(
        metadata,
        model_id,
        timestamp,
        tokens,
        dedup_key,
        is_turn_start,
    );
    message.message_count = message_count.max(0);
    message
}

fn first_non_empty_str(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        extract_string(value.get(*key))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

fn first_timestamp_ms(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(parse_timestamp_value))
}

fn first_non_negative_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|key| extract_i64(value.get(*key)).filter(|n| *n >= 0))
}

fn agent_host_fallback_model(container: &Value, default_model: Option<&str>) -> Option<String> {
    first_non_empty_str(
        container,
        &["primaryModelId", "primary_model_id", "modelId", "model_id"],
    )
    .or_else(|| {
        let models = model_usage_object(container)?;
        (models.len() == 1)
            .then(|| models.keys().next())
            .flatten()
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
            .map(ToOwned::to_owned)
    })
    .or_else(|| {
        default_model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn agent_host_model_rows(
    container: &Value,
    default_model: Option<&str>,
) -> Vec<(String, GrokUsage)> {
    let aggregate = GrokUsage::from_usage_object(container);
    let direct_calls = extract_direct_model_calls(container);

    if let Some(model_usage) = model_usage_object(container) {
        let mut keys: Vec<&String> = model_usage.keys().collect();
        keys.sort_unstable();
        let mut rows = Vec::new();
        let mut accounted_tokens = TokenBreakdown::default();
        let mut accounted_calls = 0i64;
        let mut all_entries_have_explicit_calls = true;
        for key in keys {
            let Some(entry) = model_usage.get(key) else {
                continue;
            };
            let Some(usage) = GrokUsage::from_usage_object(entry) else {
                continue;
            };
            if extract_direct_model_calls(entry).is_none() {
                all_entries_have_explicit_calls = false;
            }
            accounted_tokens.add_assign_saturating(&usage.tokens);
            accounted_calls = accounted_calls.saturating_add(usage.model_calls);
            let model_id = match key.trim() {
                "" => UNKNOWN_MODEL.to_string(),
                trimmed => trimmed.to_string(),
            };
            rows.push((model_id, usage));
        }

        if rows.len() == 1 && !all_entries_have_explicit_calls {
            if let Some(calls) = direct_calls {
                rows[0].1.model_calls = calls;
                accounted_calls = calls;
                all_entries_have_explicit_calls = true;
            }
        }

        let tokens_match = aggregate
            .as_ref()
            .is_none_or(|agg| accounted_tokens == agg.tokens);
        let calls_match = match direct_calls {
            Some(expected) => all_entries_have_explicit_calls && accounted_calls == expected,
            None => true,
        };

        if !rows.is_empty() && tokens_match && calls_match {
            return rows;
        }
    }

    aggregate
        .map(|usage| {
            let model_id = agent_host_fallback_model(container, default_model)
                .unwrap_or_else(|| UNKNOWN_MODEL.to_string());
            vec![(model_id, usage)]
        })
        .unwrap_or_default()
}

fn read_agent_host_metadata(
    usage_path: &Path,
    usage: &Value,
    session_obj: Option<&Value>,
) -> (GrokMetadata, Option<i64>) {
    let session_dir = usage_path.parent();
    let mut metadata = GrokMetadata {
        session_id: first_non_empty_str(usage, &["sessionId", "session_id"])
            .or_else(|| {
                session_dir
                    .and_then(|d| d.file_name())
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "unknown".to_string()),
        model_id: None,
        timestamp: file_modified_timestamp_ms(usage_path),
        workspace_key: None,
        workspace_label: None,
    };

    let meta_updated_at =
        session_dir.and_then(|dir| read_agent_host_dir_metadata(dir, &mut metadata));
    let explicit_updated_at = first_timestamp_ms(usage, &["updatedAt", "updated_at"])
        .or_else(|| session_obj.and_then(|s| first_timestamp_ms(s, &["updatedAt", "updated_at"])))
        .or(meta_updated_at);
    if let Some(ts) = explicit_updated_at {
        metadata.timestamp = ts;
    }

    (metadata, explicit_updated_at)
}

fn read_agent_host_dir_metadata(session_dir: &Path, metadata: &mut GrokMetadata) -> Option<i64> {
    let mut meta_updated_at = None;
    if let Some(value) = read_file_or_none(&session_dir.join("meta.json"))
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
    {
        if metadata.session_id == "unknown" {
            if let Some(id) = first_non_empty_str(&value, &["sessionId", "session_id"]) {
                metadata.session_id = id;
            }
        }
        if metadata.workspace_key.is_none() {
            let workspace_raw = value
                .get("workspacePaths")
                .or_else(|| value.get("workspace_paths"))
                .and_then(Value::as_array)
                .and_then(|paths| {
                    paths.iter().find_map(|entry| {
                        extract_string(Some(entry))
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| s.trim().to_string())
                    })
                })
                .or_else(|| {
                    first_non_empty_str(&value, &["workspacePath", "workspace_path", "workspace"])
                });
            if let Some(key) = workspace_raw.and_then(|raw| normalize_workspace_key(&raw)) {
                metadata.workspace_label = workspace_label_from_key(&key);
                metadata.workspace_key = Some(key);
            }
        }
        meta_updated_at = first_timestamp_ms(
            &value,
            &["updatedAtMs", "updated_at_ms", "updatedAt", "updated_at"],
        );
        if let Some(ts) = meta_updated_at.or_else(|| {
            first_timestamp_ms(
                &value,
                &["createdAtMs", "created_at_ms", "createdAt", "created_at"],
            )
        }) {
            metadata.timestamp = ts;
        }
    }

    if metadata.model_id.is_none() {
        if let Some(data) = read_file_or_none(&session_dir.join("grok-session-model")) {
            let trimmed = String::from_utf8_lossy(&data).trim().to_string();
            if !trimmed.is_empty() {
                metadata.model_id = Some(trimmed);
            }
        }
    }
    meta_updated_at
}

/// Dispatch between Grok's legacy per-session updates, agent-host usage
/// snapshots, and unified log without accepting unrelated files under the
/// Grok home directory.
pub fn parse_grok_file(path: &Path) -> Vec<UnifiedMessage> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("updates.jsonl") => parse_grok_updates_file(path),
        Some("unified.jsonl") => parse_grok_unified_log_file(path),
        Some("usage.json") => parse_grok_agent_host_usage_file(path),
        _ => Vec::new(),
    }
}

/// Return the files and directories that can affect metadata attached to a
/// Grok parse result. The unified parser reads every session under the Grok
/// home (both legacy `sessions/` and `agent-host/sessions/`), so the root,
/// session directories, and metadata siblings all participate in its source
/// fingerprint. Agent-host `usage.json` files also track sibling
/// `updates.jsonl` (whose presence marks a legacy session directory whose
/// companion `usage.json` is skipped), while legacy `updates.jsonl` files only
/// need their own sibling metadata.
pub(crate) fn grok_related_paths(path: &Path) -> Vec<(String, PathBuf)> {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("usage.json") => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            return ["meta.json", "grok-session-model", "updates.jsonl"]
                .into_iter()
                .map(|name| (name.to_string(), parent.join(name)))
                .collect();
        }
        Some("unified.jsonl") => {}
        _ => {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            return ["signals.json", "summary.json", "events.jsonl"]
                .into_iter()
                .map(|name| (name.to_string(), parent.join(name)))
                .collect();
        }
    }

    let Some(grok_home) = path.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let sessions_root = grok_home.join("sessions");
    let mut related = vec![("sessions-directory".to_string(), sessions_root.clone())];

    if let Some((_, workspaces)) = unified_session_tree(path) {
        for (workspace_dir, session_dirs) in workspaces {
            let workspace_suffix = cache_path_suffix(grok_home, &workspace_dir);
            related.push((
                format!("sessions-workspace:{workspace_suffix}"),
                workspace_dir.clone(),
            ));
            for session_dir in session_dirs {
                let session_suffix = cache_path_suffix(grok_home, &session_dir);
                related.push((
                    format!("sessions-session:{session_suffix}"),
                    session_dir.clone(),
                ));
                for file_name in [
                    "updates.jsonl",
                    "summary.json",
                    "events.jsonl",
                    "signals.json",
                ] {
                    related.push((
                        format!("sessions-file:{session_suffix}/{file_name}"),
                        session_dir.join(file_name),
                    ));
                }
            }
        }
    }

    let agent_host_root = grok_home.join("agent-host").join("sessions");
    related.push(("agent-host-sessions-directory".to_string(), agent_host_root));
    for session_dir in agent_host_session_dirs(grok_home) {
        let session_suffix = cache_path_suffix(grok_home, &session_dir);
        for file_name in ["meta.json", "grok-session-model"] {
            related.push((
                format!("agent-host-file:{session_suffix}/{file_name}"),
                session_dir.join(file_name),
            ));
        }
    }

    related
}

type GrokAggregateCoverageKey = (String, i64, i64, i64, i64, i64, usize);
type GrokTokenCoverageKey = (String, i64, i64, i64, i64, i64);

fn aggregate_coverage_key(
    session_id: &str,
    tokens: &TokenBreakdown,
    calls: usize,
) -> GrokAggregateCoverageKey {
    (
        session_id.to_string(),
        tokens.input,
        tokens.output,
        tokens.cache_read,
        tokens.cache_write,
        tokens.reasoning,
        calls,
    )
}

fn token_coverage_key(session_id: &str, tokens: &TokenBreakdown) -> GrokTokenCoverageKey {
    (
        session_id.to_string(),
        tokens.input,
        tokens.output,
        tokens.cache_read,
        tokens.cache_write,
        tokens.reasoning,
    )
}

struct AgentHostKeyParts<'a> {
    calls: Option<usize>,
    snapshot_updated_at: Option<i64>,
    turn_start: Option<i64>,
    canonical_suffix: &'a str,
}

fn parse_agent_host_key<'a>(message: &'a UnifiedMessage) -> Option<AgentHostKeyParts<'a>> {
    let rest = message
        .dedup_key
        .as_deref()?
        .strip_prefix(AGENT_HOST_USAGE_DEDUP_PREFIX)?
        .strip_prefix(message.session_id.as_str())?;
    if let Some(after_ah) = rest.strip_prefix(":ah;") {
        let colon = after_ah.find(':')?;
        let meta = &after_ah[..colon];
        let canonical_suffix = &after_ah[colon..];
        let mut calls = None;
        let mut snapshot_updated_at = None;
        let mut turn_start = None;
        for field in meta.split(';') {
            if let Some(val) = field.strip_prefix("c=") {
                calls = val.parse::<usize>().ok().filter(|&c| c > 0);
            } else if let Some(val) = field.strip_prefix("u=") {
                snapshot_updated_at = val.parse::<i64>().ok();
            } else if let Some(val) = field.strip_prefix("s=") {
                turn_start = val.parse().ok();
            }
        }
        Some(AgentHostKeyParts {
            calls,
            snapshot_updated_at,
            turn_start,
            canonical_suffix,
        })
    } else {
        Some(AgentHostKeyParts {
            calls: None,
            snapshot_updated_at: None,
            turn_start: None,
            canonical_suffix: rest,
        })
    }
}

fn agent_host_calls(message: &UnifiedMessage) -> usize {
    parse_agent_host_key(message)
        .and_then(|parts| parts.calls)
        .unwrap_or_else(|| message.message_count.max(1) as usize)
}

fn agent_host_snapshot_updated_at(message: &UnifiedMessage) -> Option<i64> {
    parse_agent_host_key(message).and_then(|parts| parts.snapshot_updated_at)
}

fn canonical_grok_dedup_key(message: &UnifiedMessage) -> Option<Cow<'_, str>> {
    let key = message.dedup_key.as_deref()?;
    if has_metadata_model(message) {
        return key.strip_prefix("metadata:").map(Cow::Borrowed);
    }
    if let Some(parts) = parse_agent_host_key(message) {
        if parts.calls.is_some() || parts.snapshot_updated_at.is_some() {
            return Some(Cow::Owned(format!(
                "{AGENT_HOST_USAGE_DEDUP_PREFIX}{}{}",
                message.session_id, parts.canonical_suffix
            )));
        }
    }
    Some(Cow::Borrowed(key))
}

struct UnifiedTurnCoverage {
    by_aggregate: HashMap<GrokAggregateCoverageKey, Vec<Vec<usize>>>,
    by_session: HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>>,
    // Includes the clipped tail before the first recorded loop_index=1.
    all_rows: HashMap<String, Vec<usize>>,
}

/// Complete unified turns keyed by their summed token breakdown and call
/// count (number of `shell.turn.inference_done` rows in the turn), plus
/// chronological per-session turn lists for session-level rollups.
fn unified_turn_coverage(messages: &[UnifiedMessage]) -> UnifiedTurnCoverage {
    let mut all_rows: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_unified_log_message(message))
    {
        all_rows
            .entry(message.session_id.clone())
            .or_default()
            .push(index);
    }

    let mut by_aggregate: HashMap<GrokAggregateCoverageKey, Vec<Vec<usize>>> = HashMap::new();
    let mut by_session: HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>> = HashMap::new();
    for (session_id, session_messages) in &mut all_rows {
        session_messages.sort_by_key(|&i| messages[i].timestamp);
        let mut turn: Option<(TokenBreakdown, Vec<usize>)> = None;

        for &index in session_messages.iter() {
            let message = &messages[index];
            if message.is_turn_start {
                if let Some((tokens, rows)) = turn.take() {
                    by_aggregate
                        .entry(aggregate_coverage_key(session_id, &tokens, rows.len()))
                        .or_default()
                        .push(rows.clone());
                    by_session
                        .entry(session_id.to_string())
                        .or_default()
                        .push((tokens, rows));
                }
                turn = Some((TokenBreakdown::default(), Vec::new()));
            }
            if let Some((tokens, rows)) = turn.as_mut() {
                tokens.add_assign_saturating(&message.tokens);
                rows.push(index);
            }
        }

        if let Some((tokens, rows)) = turn {
            by_aggregate
                .entry(aggregate_coverage_key(session_id, &tokens, rows.len()))
                .or_default()
                .push(rows.clone());
            by_session
                .entry(session_id.to_string())
                .or_default()
                .push((tokens, rows));
        }
    }

    UnifiedTurnCoverage {
        by_aggregate,
        by_session,
        all_rows,
    }
}

/// Claims an unconsumed unified turn from `candidates`. With `written_at`, a
/// turn qualifies only if every row in the turn was logged at or before that
/// time (an agent-host turn completes at `endedAt`), and the latest such turn
/// wins so identical token signatures in one session resolve to the nearest
/// preceding turn.
fn claim_unified_turn(
    candidates: Option<&Vec<Vec<usize>>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    written_at: Option<i64>,
) -> Option<Vec<usize>> {
    let available = candidates?
        .iter()
        .filter(|rows| !rows.is_empty() && rows.iter().all(|&row| !consumed[row]));
    let rows = match written_at {
        Some(written_at) => available
            .filter(|rows| {
                rows.iter()
                    .all(|&row| messages[row].timestamp <= written_at)
            })
            .max_by_key(|rows| messages[rows[0]].timestamp)?,
        None => available.into_iter().next()?,
    };
    for &row in rows {
        consumed[row] = true;
    }
    Some(rows.clone())
}

/// Claims an unconsumed unified turn from `candidates` that started at or
/// after `started_at` (for `startedAt`-only turns lacking a completion clock),
/// choosing the earliest qualifying turn.
fn claim_unified_turn_at_or_after(
    candidates: Option<&Vec<Vec<usize>>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    started_at: i64,
) -> Option<Vec<usize>> {
    let rows = candidates?
        .iter()
        .filter(|rows| !rows.is_empty() && rows.iter().all(|&row| !consumed[row]))
        .filter(|rows| messages[rows[0]].timestamp >= started_at)
        .min_by_key(|rows| messages[rows[0]].timestamp)?;
    for &row in rows {
        consumed[row] = true;
    }
    Some(rows.clone())
}

/// Claims all remaining unconsumed unified turns in `session_id` (ending at
/// or before `max_ts`, when bounded by a snapshot's explicit `updatedAt`)
/// when their summed token breakdown and call count match a session-level
/// agent-host rollup (`:session:` or `:session-gap`) exactly.
fn claim_unified_session_turns(
    by_session: &HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>>,
    messages: &[UnifiedMessage],
    session_id: &str,
    consumed: &mut [bool],
    expected_tokens: &TokenBreakdown,
    expected_calls: usize,
    max_ts: Option<i64>,
) -> Option<Vec<usize>> {
    let turns = by_session.get(session_id)?;
    let mut sum_tokens = TokenBreakdown::default();
    let mut matched_rows = Vec::new();
    for (tokens, rows) in turns {
        if rows.is_empty() || rows.iter().any(|&row| consumed[row]) {
            continue;
        }
        if max_ts.is_some_and(|max_ts| rows.iter().any(|&row| messages[row].timestamp > max_ts)) {
            continue;
        }
        sum_tokens.add_assign_saturating(tokens);
        matched_rows.extend_from_slice(rows);
    }
    if matched_rows.is_empty()
        || sum_tokens != *expected_tokens
        || matched_rows.len() != expected_calls
    {
        return None;
    }
    for &row in &matched_rows {
        consumed[row] = true;
    }
    Some(matched_rows)
}

fn token_breakdown_fits(part: &TokenBreakdown, whole: &TokenBreakdown) -> bool {
    part.input <= whole.input
        && part.output <= whole.output
        && part.cache_read <= whole.cache_read
        && part.cache_write <= whole.cache_write
        && part.reasoning <= whole.reasoning
}

/// Claims unconsumed unified turns of `session_id`, oldest first, that
/// completed at or before `max_ts` (when bounded by a snapshot's explicit
/// `updatedAt`) while their running token breakdown and call count still fit
/// inside a session-level agent-host rollup bucket by bucket.
fn claim_unified_session_turns_within(
    by_session: &HashMap<String, Vec<(TokenBreakdown, Vec<usize>)>>,
    messages: &[UnifiedMessage],
    session_id: &str,
    consumed: &mut [bool],
    limit_tokens: &TokenBreakdown,
    limit_calls: usize,
    max_ts: Option<i64>,
) -> Vec<usize> {
    let Some(turns) = by_session.get(session_id) else {
        return Vec::new();
    };
    let mut sum_tokens = TokenBreakdown::default();
    let mut sum_calls = 0usize;
    let mut claimed = Vec::new();
    for (tokens, rows) in turns {
        if rows.is_empty() || rows.iter().any(|&row| consumed[row]) {
            continue;
        }
        if max_ts.is_some_and(|max_ts| rows.iter().any(|&row| messages[row].timestamp > max_ts)) {
            continue;
        }
        let mut next_tokens = sum_tokens.clone();
        next_tokens.add_assign_saturating(tokens);
        let next_calls = sum_calls.saturating_add(rows.len());
        if next_calls > limit_calls || !token_breakdown_fits(&next_tokens, limit_tokens) {
            continue;
        }
        sum_tokens = next_tokens;
        sum_calls = next_calls;
        claimed.extend_from_slice(rows);
    }
    for &row in &claimed {
        consumed[row] = true;
    }
    claimed
}

/// Claims kept legacy usage records of `session_id`, oldest first, that were
/// recorded at or before `max_ts` (when bounded by a snapshot's explicit
/// `updatedAt`) while they still fit inside a session-level agent-host rollup
/// bucket by bucket.
fn claim_legacy_rows_within(
    messages: &[UnifiedMessage],
    keep: &[bool],
    claimed_by_rollup: &mut [bool],
    session_id: &str,
    limit_tokens: &TokenBreakdown,
    max_ts: Option<i64>,
) -> Vec<usize> {
    let mut candidates: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(idx, msg)| {
            keep[*idx]
                && !claimed_by_rollup[*idx]
                && msg.session_id.as_str() == session_id
                && is_legacy_usage_message(msg)
                && max_ts.is_none_or(|max| msg.timestamp <= max)
        })
        .map(|(idx, _)| idx)
        .collect();
    candidates.sort_by(|&a, &b| {
        (messages[a].timestamp, messages[a].dedup_key.as_deref())
            .cmp(&(messages[b].timestamp, messages[b].dedup_key.as_deref()))
    });
    let mut sum_tokens = TokenBreakdown::default();
    let mut claimed = Vec::new();
    for idx in candidates {
        let mut next_tokens = sum_tokens.clone();
        next_tokens.add_assign_saturating(&messages[idx].tokens);
        if !token_breakdown_fits(&next_tokens, limit_tokens) {
            continue;
        }
        sum_tokens = next_tokens;
        claimed_by_rollup[idx] = true;
        claimed.push(idx);
    }
    claimed
}

/// Removes the claimed rows' tokens and turn counts from a session-level
/// agent-host rollup so only the uncovered remainder stays counted. Rollup
/// rows of the claimed row's model absorb it first; rows left without tokens
/// are dropped.
fn shrink_agent_host_rollup(
    messages: &mut [UnifiedMessage],
    rollup_rows: &[usize],
    claimed_rows: &[usize],
    keep: &mut [bool],
) {
    for &claimed in claimed_rows {
        let mut need = messages[claimed].tokens.clone();
        let mut need_turns = messages[claimed].message_count.max(0);
        let claimed_model = messages[claimed].model_id.clone();
        let mut order = rollup_rows.to_vec();
        order.sort_by_key(|&row| messages[row].model_id != claimed_model);
        for row in order {
            let tokens = &mut messages[row].tokens;
            for (have, want) in [
                (&mut tokens.input, &mut need.input),
                (&mut tokens.output, &mut need.output),
                (&mut tokens.cache_read, &mut need.cache_read),
                (&mut tokens.cache_write, &mut need.cache_write),
                (&mut tokens.reasoning, &mut need.reasoning),
            ] {
                let take = (*have).min(*want).max(0);
                *have -= take;
                *want -= take;
            }
            let take_turns = messages[row].message_count.max(0).min(need_turns);
            messages[row].message_count -= take_turns;
            need_turns -= take_turns;
        }
    }

    let mut remaining_rows = Vec::new();
    let mut remaining_turns = 0i32;
    for &row in rollup_rows {
        if messages[row].tokens.total() <= 0 {
            keep[row] = false;
        } else {
            remaining_rows.push(row);
            remaining_turns = remaining_turns.saturating_add(messages[row].message_count.max(0));
        }
    }
    // Tokens remain, so at least one turn produced them.
    if let Some(&first_remaining) = remaining_rows.first() {
        if remaining_turns == 0 {
            messages[first_remaining].message_count = 1;
            messages[first_remaining].is_turn_start = true;
        }
    }
}

/// Claims an unconsumed unified row from `candidates` whose token breakdown
/// matches an agent-host single-call unit, preferring a compatible model when
/// multiple identical rows share the same timestamp.
fn claim_compatible_unified_row(
    candidates: Option<&Vec<usize>>,
    messages: &[UnifiedMessage],
    consumed: &mut [bool],
    tokens: &TokenBreakdown,
    model_id: Option<&str>,
) -> Option<usize> {
    let candidates = candidates?;
    let compatible = candidates.iter().copied().find(|&row| {
        !consumed[row]
            && messages[row].tokens == *tokens
            && model_id.is_none_or(|model| models_compatible(model, &messages[row].model_id))
    });
    let row = compatible.or_else(|| {
        candidates
            .iter()
            .copied()
            .find(|&row| !consumed[row] && messages[row].tokens == *tokens)
    })?;
    consumed[row] = true;
    Some(row)
}

/// Flattens per-file Grok parse results, keeping only the newest `usage.json`
/// snapshot of each agent-host session when several copies of one session's
/// file were scanned (for example a backup under `extraScanPaths.grok`).
///
/// `usage.json` is rewritten as a whole cumulative snapshot, so an older copy
/// is not a prefix of the live file: a turn still in progress there has a
/// `turn-started` key, and a remainder later attributed to turns has a
/// `session-gap` key. Row-level dedup cannot pair those with the live rows,
/// so the older copy is dropped as a whole. Usage only grows, so the copy with
/// the larger token total is newer; ties use explicit snapshot observation
/// time (persisted in the agent-host `dedup_key` across warm cache scans),
/// then prefer per-turn rows, then the later row clock, then call count.
/// Legacy and unified files are append-only, so their copies are left to
/// row-level dedup.
pub fn select_latest_agent_host_snapshots(files: Vec<Vec<UnifiedMessage>>) -> Vec<UnifiedMessage> {
    type SnapshotRank = (i64, Option<i64>, bool, i64, usize, usize, usize);
    let snapshot = |messages: &[UnifiedMessage]| -> Option<(String, SnapshotRank)> {
        let first = messages.first()?;
        let single_session = messages.iter().all(|message| {
            is_agent_host_usage_message(message) && message.session_id == first.session_id
        });
        if !single_session {
            return None;
        }
        let total = messages
            .iter()
            .fold(0i64, |total, m| total.saturating_add(m.tokens.total()));
        let per_turn = !messages
            .iter()
            .any(|m| is_agent_host_session_rollup(m) || is_agent_host_session_gap(m));
        let latest = messages.iter().map(|m| m.timestamp).max().unwrap_or(0);
        let calls = messages
            .iter()
            .fold(0usize, |sum, m| sum.saturating_add(agent_host_calls(m)));
        Some((
            first.session_id.clone(),
            (
                total,
                agent_host_snapshot_updated_at(first),
                per_turn,
                latest,
                calls,
                messages
                    .iter()
                    .filter(|m| m.model_id != UNKNOWN_MODEL)
                    .count(),
                messages
                    .iter()
                    .filter(|m| m.workspace_key.is_some())
                    .count(),
            ),
        ))
    };

    let ranks: Vec<Option<(String, SnapshotRank)>> =
        files.iter().map(|messages| snapshot(messages)).collect();
    let mut newest: HashMap<&str, (SnapshotRank, usize)> = HashMap::new();
    for (file_idx, rank) in ranks.iter().enumerate() {
        let Some((session_id, rank)) = rank else {
            continue;
        };
        match newest.entry(session_id.as_str()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((*rank, file_idx));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if *rank > entry.get().0 {
                    entry.insert((*rank, file_idx));
                }
            }
        }
    }
    let selected: HashSet<usize> = newest.values().map(|(_, file_idx)| *file_idx).collect();

    files
        .into_iter()
        .zip(&ranks)
        .enumerate()
        .filter(|(file_idx, (_, rank))| rank.is_none() || selected.contains(file_idx))
        .flat_map(|(_, (messages, _))| messages)
        .collect()
}

fn grok_row_completeness_rank(
    message: &UnifiedMessage,
) -> (i64, usize, Option<i64>, bool, bool, bool, i64) {
    let calls = if is_agent_host_usage_message(message) {
        agent_host_calls(message)
    } else {
        message.message_count.max(0) as usize
    };
    (
        message.tokens.total(),
        calls,
        agent_host_snapshot_updated_at(message),
        message.model_id != UNKNOWN_MODEL,
        !has_metadata_model(message),
        message.workspace_key.is_some(),
        message.timestamp,
    )
}

fn merge_duplicate_grok_message(existing: &mut UnifiedMessage, candidate: UnifiedMessage) {
    let (winner, loser) =
        if grok_row_completeness_rank(&candidate) > grok_row_completeness_rank(existing) {
            let prev = std::mem::replace(existing, candidate);
            (existing, prev)
        } else {
            (existing, candidate)
        };
    if winner.model_id == UNKNOWN_MODEL
        && !winner.model_attribution_conflicted
        && loser.model_id != UNKNOWN_MODEL
        && !loser.model_attribution_conflicted
    {
        winner.model_id = loser.model_id;
    }
    if winner.workspace_key.is_none() && loser.workspace_key.is_some() {
        winner.workspace_key = loser.workspace_key;
        winner.workspace_label = loser.workspace_label;
    }
    if winner.duration_ms.is_none() && loser.duration_ms.is_some() {
        winner.duration_ms = loser.duration_ms;
    }
}

/// Deduplicates Grok rows sharing a canonical `dedup_key` across mirrored
/// roots (for example `~/.grok` and a backup under `extraScanPaths.grok`),
/// merging same-key rows by completeness so a stale or partial copy scanned
/// first never drops tokens, calls, model attribution, or workspace metadata
/// from a richer copy.
pub fn deduplicate_grok_messages(messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    let mut deduped: Vec<UnifiedMessage> = Vec::with_capacity(messages.len());
    let mut seen: HashMap<String, usize> = HashMap::with_capacity(messages.len());
    for message in messages {
        if let Some(key) = canonical_grok_dedup_key(&message) {
            if let Some(&index) = seen.get(key.as_ref()) {
                merge_duplicate_grok_message(&mut deduped[index], message);
                continue;
            }
            seen.insert(key.into_owned(), deduped.len());
        }
        deduped.push(message);
    }
    deduped
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AgentHostUnitKind {
    Turn,
    Session,
    SessionGap,
}

struct AgentHostUnit {
    kind: AgentHostUnitKind,
    started_only: bool,
    unbounded_clock: bool,
    rows: Vec<usize>,
    tokens: TokenBreakdown,
    calls: usize,
    timestamp: i64,
}

impl AgentHostUnit {
    fn rollup_cutoff(&self) -> Option<i64> {
        (self.kind != AgentHostUnitKind::Turn && !self.unbounded_clock).then_some(self.timestamp)
    }
}

fn build_agent_host_units(messages: &[UnifiedMessage]) -> Vec<AgentHostUnit> {
    let mut units: Vec<AgentHostUnit> = Vec::new();
    let mut turn_groups: HashMap<(String, String), usize> = HashMap::new();
    let mut session_groups: HashMap<String, usize> = HashMap::new();

    for (index, message) in messages
        .iter()
        .enumerate()
        .filter(|(_, message)| is_agent_host_usage_message(message))
    {
        let calls = agent_host_calls(message);
        if let Some((turn_key, started_only)) = agent_host_turn_key(message) {
            let group_key = (message.session_id.clone(), turn_key.to_string());
            if let Some(&unit_idx) = turn_groups.get(&group_key) {
                let unit = &mut units[unit_idx];
                unit.rows.push(index);
                unit.tokens.add_assign_saturating(&message.tokens);
                unit.calls = unit.calls.saturating_add(calls);
                unit.timestamp = unit.timestamp.max(message.timestamp);
                unit.started_only &= started_only;
            } else {
                let unit_idx = units.len();
                units.push(AgentHostUnit {
                    kind: AgentHostUnitKind::Turn,
                    started_only,
                    unbounded_clock: false,
                    rows: vec![index],
                    tokens: message.tokens.clone(),
                    calls,
                    timestamp: message.timestamp,
                });
                turn_groups.insert(group_key, unit_idx);
            }
        } else if is_agent_host_session_rollup(message) {
            let unbounded_clock = is_agent_host_unbounded_rollup(message);
            if let Some(&unit_idx) = session_groups.get(&message.session_id) {
                let unit = &mut units[unit_idx];
                unit.rows.push(index);
                unit.tokens.add_assign_saturating(&message.tokens);
                unit.calls = unit.calls.saturating_add(calls);
                unit.timestamp = unit.timestamp.max(message.timestamp);
                unit.unbounded_clock &= unbounded_clock;
            } else {
                let unit_idx = units.len();
                units.push(AgentHostUnit {
                    kind: AgentHostUnitKind::Session,
                    started_only: false,
                    unbounded_clock,
                    rows: vec![index],
                    tokens: message.tokens.clone(),
                    calls,
                    timestamp: message.timestamp,
                });
                session_groups.insert(message.session_id.clone(), unit_idx);
            }
        } else {
            let kind = if is_agent_host_session_gap(message) {
                AgentHostUnitKind::SessionGap
            } else {
                AgentHostUnitKind::Turn
            };
            units.push(AgentHostUnit {
                kind,
                started_only: false,
                unbounded_clock: is_agent_host_unbounded_rollup(message),
                rows: vec![index],
                tokens: message.tokens.clone(),
                calls,
                timestamp: message.timestamp,
            });
        }
    }

    units
}

fn agent_host_unit_model<'a>(
    messages: &'a [UnifiedMessage],
    unit: &AgentHostUnit,
) -> Option<&'a str> {
    (unit.rows.len() == 1).then(|| messages[unit.rows[0]].model_id.as_str())
}

/// The model of a single-model agent-host unit, unless it is unknown.
fn agent_host_unit_known_model(
    messages: &[UnifiedMessage],
    unit: &AgentHostUnit,
) -> Option<String> {
    (unit.rows.len() == 1)
        .then(|| &messages[unit.rows[0]].model_id)
        .filter(|model_id| *model_id != UNKNOWN_MODEL)
        .cloned()
}

// Exact matches have priority. A rotated log can contain just the beginning
// or end of a multi-call turn. In that case keep the full snapshot, but only
// when one fragment fits the turn's time, call, model and token bounds.
fn discard_partial_turns(
    messages: &[UnifiedMessage],
    sessions: &HashMap<String, Vec<usize>>,
    units: &[AgentHostUnit],
    order: &[usize],
    consumed: &mut [bool],
    keep: &mut [bool],
) {
    let mut previous_end = HashMap::new();
    for &idx in order {
        let unit = &units[idx];
        if unit.kind != AgentHostUnitKind::Turn || unit.started_only {
            continue;
        }
        let first = &messages[unit.rows[0]];
        let session = first.session_id.as_str();
        let previous = previous_end.insert(session, unit.timestamp);
        if !keep[unit.rows[0]] || unit.calls < 2 {
            continue;
        }
        let Some(start) = parse_agent_host_key(first).and_then(|key| key.turn_start) else {
            continue;
        };
        let Some(rows) = sessions.get(session) else {
            continue;
        };
        let lo = rows.partition_point(|&i| {
            messages[i].timestamp < start || previous.is_some_and(|p| messages[i].timestamp <= p)
        });
        let hi = rows.partition_point(|&i| messages[i].timestamp <= unit.timestamp);
        if lo >= hi
            || hi - lo >= unit.calls
            || rows.get(hi).is_some_and(|&i| !messages[i].is_turn_start)
        {
            continue;
        }
        let fragment = &rows[lo..hi];
        let mut tokens = TokenBreakdown::default();
        for &i in fragment {
            tokens.add_assign_saturating(&messages[i].tokens);
        }
        if !token_breakdown_fits(&tokens, &unit.tokens)
            || fragment.iter().any(|&i| {
                let m = &messages[i];
                consumed[i]
                    || (i != fragment[0] && m.is_turn_start)
                    || m.model_attribution_conflicted
                    || (!has_metadata_model(m)
                        && !unit
                            .rows
                            .iter()
                            .any(|&j| models_compatible(&m.model_id, &messages[j].model_id)))
            })
        {
            continue;
        }
        for &i in fragment {
            consumed[i] = true;
            keep[i] = false;
        }
    }
}

fn deduplicate_legacy_against_agent_host(
    messages: &mut [UnifiedMessage],
    ah_units: &[AgentHostUnit],
    keep: &mut [bool],
) {
    let surviving_units: Vec<usize> = ah_units
        .iter()
        .enumerate()
        .filter_map(|(unit_idx, unit)| unit.rows.iter().all(|&row| keep[row]).then_some(unit_idx))
        .collect();
    if surviving_units.is_empty() {
        return;
    }

    let mut ah_by_tokens: HashMap<GrokTokenCoverageKey, Vec<usize>> = HashMap::new();
    let mut ah_by_activity: HashMap<(String, i64, i64), Vec<usize>> = HashMap::new();

    for &unit_idx in &surviving_units {
        let unit = &ah_units[unit_idx];
        let session_id = &messages[unit.rows[0]].session_id;
        let key = token_coverage_key(session_id, &unit.tokens);
        ah_by_tokens.entry(key).or_default().push(unit_idx);
        if unit.rows.len() == 1 {
            ah_by_activity
                .entry((session_id.clone(), unit.timestamp, unit.tokens.total()))
                .or_default()
                .push(unit_idx);
        }
    }

    let mut ah_consumed = vec![false; ah_units.len()];

    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct LegacyAgentHostMatch {
        model_mismatch: bool,
        unit_kind: AgentHostUnitKind,
        timestamp_diff: u64,
        unit_timestamp: i64,
        legacy_timestamp: i64,
        unit_key: String,
        legacy_key: String,
        unit_idx: usize,
        legacy_idx: usize,
    }

    // Match surviving structured legacy usage records against surviving
    // agent-host units by full token breakdown, preferring compatible models
    // first, explicit turns before rollups, and closest timestamps next with
    // deterministic dedup-key tie-breaking.
    let mut candidate_pairs: Vec<LegacyAgentHostMatch> = Vec::new();
    for (legacy_idx, msg) in messages.iter().enumerate() {
        if !keep[legacy_idx] || !is_legacy_usage_message(msg) {
            continue;
        }
        let key = token_coverage_key(&msg.session_id, &msg.tokens);
        let Some(unit_indices) = ah_by_tokens.get(&key) else {
            continue;
        };
        let legacy_key = msg.dedup_key.clone().unwrap_or_default();
        for &unit_idx in unit_indices {
            let unit = &ah_units[unit_idx];
            if unit
                .rollup_cutoff()
                .is_some_and(|max_ts| msg.timestamp > max_ts)
            {
                continue;
            }
            let model_mismatch = agent_host_unit_model(messages, unit)
                .is_some_and(|model| !models_compatible(model, &msg.model_id));
            let unit_key = messages[unit.rows[0]].dedup_key.clone().unwrap_or_default();
            candidate_pairs.push(LegacyAgentHostMatch {
                model_mismatch,
                unit_kind: unit.kind,
                timestamp_diff: unit.timestamp.abs_diff(msg.timestamp),
                unit_timestamp: unit.timestamp,
                legacy_timestamp: msg.timestamp,
                unit_key,
                legacy_key: legacy_key.clone(),
                unit_idx,
                legacy_idx,
            });
        }
    }
    candidate_pairs.sort_unstable();

    for pair in candidate_pairs {
        if !keep[pair.legacy_idx] || ah_consumed[pair.unit_idx] {
            continue;
        }
        keep[pair.legacy_idx] = false;
        ah_consumed[pair.unit_idx] = true;
        // Carry legacy model attribution onto a single-model agent-host unit
        // whose own model was unknown.
        let unit = &ah_units[pair.unit_idx];
        if unit.rows.len() == 1 {
            let ah_row = unit.rows[0];
            let legacy_model = messages[pair.legacy_idx].model_id.clone();
            if messages[ah_row].model_id == UNKNOWN_MODEL && legacy_model != UNKNOWN_MODEL {
                messages[ah_row].model_id = legacy_model;
            }
        }
    }

    // If a coarse session-level rollup (`:session:` or `:session-gap`) was not
    // matched to a single legacy row, check whether the session's remaining
    // per-turn legacy usage records sum to its exact breakdown. Keep the
    // richer per-turn legacy records and drop the coarse rollup. Otherwise,
    // shrink the rollup by the legacy records that fit inside it bucket by
    // bucket so only the uncovered remainder stays counted.
    let mut legacy_claimed_by_rollup = vec![false; messages.len()];
    for &unit_idx in &surviving_units {
        if ah_consumed[unit_idx] {
            continue;
        }
        let unit = &ah_units[unit_idx];
        if !matches!(
            unit.kind,
            AgentHostUnitKind::Session | AgentHostUnitKind::SessionGap
        ) {
            continue;
        }
        let session_id = messages[unit.rows[0]].session_id.clone();
        let max_ts = unit.rollup_cutoff();
        let mut legacy_rows = Vec::new();
        let mut legacy_tokens = TokenBreakdown::default();
        for (legacy_idx, msg) in messages.iter().enumerate() {
            if !keep[legacy_idx]
                || legacy_claimed_by_rollup[legacy_idx]
                || msg.session_id != session_id
                || !is_legacy_usage_message(msg)
                || max_ts.is_some_and(|max| msg.timestamp > max)
            {
                continue;
            }
            legacy_tokens.add_assign_saturating(&msg.tokens);
            legacy_rows.push(legacy_idx);
        }
        if legacy_rows.len() >= 2 && legacy_tokens == unit.tokens {
            for &row in &unit.rows {
                keep[row] = false;
            }
            for &legacy_idx in &legacy_rows {
                legacy_claimed_by_rollup[legacy_idx] = true;
            }
            ah_consumed[unit_idx] = true;
            continue;
        }

        let claimed = claim_legacy_rows_within(
            messages,
            keep,
            &mut legacy_claimed_by_rollup,
            &session_id,
            &unit.tokens,
            max_ts,
        );
        if claimed.is_empty() {
            continue;
        }
        let rollup_rows = unit.rows.clone();
        shrink_agent_host_rollup(messages, &rollup_rows, &claimed, keep);
        if rollup_rows.iter().all(|&row| !keep[row]) {
            ah_consumed[unit_idx] = true;
        }
    }

    // Build fallback timestamp counts only from agent-host units that are still
    // kept after session-rollup drops, incrementing once per logical unit.
    let mut ah_fallback_timestamps: HashMap<(String, i64), usize> = HashMap::new();
    for &unit_idx in &surviving_units {
        let unit = &ah_units[unit_idx];
        if !unit.rows.iter().all(|&row| keep[row]) {
            continue;
        }
        let session_id = &messages[unit.rows[0]].session_id;
        *ah_fallback_timestamps
            .entry((session_id.clone(), unit.timestamp))
            .or_insert(0usize) += 1;
    }

    // Counter fallback and non-usage rows lack a per-bucket token breakdown.
    // Match exact-activity hits first (decrementing fallback coverage when a
    // fallback row claims a unit so one agent-host turn cannot suppress two
    // fallback rows in either input order), then match remaining fallback rows
    // by timestamp.
    for (legacy_idx, msg) in messages.iter().enumerate() {
        if !keep[legacy_idx]
            || is_unified_log_message(msg)
            || is_agent_host_usage_message(msg)
            || is_legacy_usage_message(msg)
        {
            continue;
        }
        let key = (msg.session_id.clone(), msg.timestamp, msg.tokens.total());
        if let Some(&unit_idx) = ah_by_activity.get(&key).and_then(|indices| {
            indices
                .iter()
                .find(|&&unit_idx| {
                    !ah_consumed[unit_idx]
                        && ah_units[unit_idx].rows.iter().all(|&row| keep[row])
                        && agent_host_unit_model(messages, &ah_units[unit_idx])
                            .is_none_or(|model| models_compatible(model, &msg.model_id))
                })
                .or_else(|| {
                    indices.iter().find(|&&unit_idx| {
                        !ah_consumed[unit_idx]
                            && ah_units[unit_idx].rows.iter().all(|&row| keep[row])
                    })
                })
        }) {
            ah_consumed[unit_idx] = true;
            keep[legacy_idx] = false;
            if is_legacy_counter_fallback_message(msg) {
                consume_count(
                    &mut ah_fallback_timestamps,
                    &(msg.session_id.clone(), msg.timestamp),
                );
            }
        }
    }

    for (legacy_idx, msg) in messages.iter().enumerate() {
        if !keep[legacy_idx] || !is_legacy_counter_fallback_message(msg) {
            continue;
        }
        if consume_count(
            &mut ah_fallback_timestamps,
            &(msg.session_id.clone(), msg.timestamp),
        ) {
            keep[legacy_idx] = false;
        }
    }
}

/// Uses the richer, per-inference unified log for sessions it covers, and
/// deduplicates agent-host `usage.json` rows against both unified turns and
/// legacy `updates.jsonl` rows when they represent the same activity.
///
/// For sessions without agent-host rows, this preserves the fork's exact
/// span-based legacy-vs-unified rule (missuo/tokens#54): unified rows are kept
/// from the session's first unified row onwards, and legacy rows stamped
/// before that row are kept as earlier history.
pub fn prefer_unified_log_messages(mut messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    let has_unified = messages.iter().any(is_unified_log_message);
    let has_agent_host = messages.iter().any(is_agent_host_usage_message);
    let has_legacy = messages
        .iter()
        .any(|message| !is_unified_log_message(message) && !is_agent_host_usage_message(message));

    if !has_unified && !(has_agent_host && has_legacy) {
        return messages;
    }

    // Group agent-host turn and session rows before model attribution can
    // replace `UNKNOWN_MODEL` on a row whose dedup key still ends with the
    // original model suffix.
    let mut ah_units = if has_agent_host {
        build_agent_host_units(&messages)
    } else {
        Vec::new()
    };

    let mut legacy_models = HashMap::new();
    let mut legacy_workspaces = HashMap::new();
    for message in messages
        .iter()
        .filter(|message| !is_unified_log_message(message))
    {
        if message.model_id != UNKNOWN_MODEL {
            match legacy_models.entry(message.session_id.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Some(message.model_id.clone()));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if entry.get().as_ref() != Some(&message.model_id) {
                        entry.insert(None);
                    }
                }
            }
        }

        let workspace = (
            message.workspace_key.clone(),
            message.workspace_label.clone(),
        );
        if workspace == (None, None) {
            continue;
        }

        match legacy_workspaces.entry(message.session_id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Some(workspace));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().as_ref() != Some(&workspace) {
                    entry.insert(None);
                }
            }
        }
    }

    for message in messages
        .iter_mut()
        .filter(|message| is_unified_log_message(message) || is_agent_host_usage_message(message))
    {
        if message.model_id == UNKNOWN_MODEL && !message.model_attribution_conflicted {
            if let Some(Some(model_id)) = legacy_models.get(&message.session_id) {
                message.model_id = model_id.clone();
            }
        }
        if message.workspace_key.is_none() && message.workspace_label.is_none() {
            if let Some(Some((workspace_key, workspace_label))) =
                legacy_workspaces.get(&message.session_id)
            {
                message.set_workspace(workspace_key.clone(), workspace_label.clone());
            }
        }
    }

    let mut keep = vec![true; messages.len()];

    if has_unified {
        if has_agent_host {
            let unified_coverage = unified_turn_coverage(&messages);
            let mut consumed_ah = vec![false; messages.len()];
            let mut in_complete_unified_turn = vec![false; messages.len()];
            for turns in unified_coverage.by_session.values() {
                for (_, rows) in turns {
                    for &row in rows {
                        in_complete_unified_turn[row] = true;
                    }
                }
            }
            let mut clipped_activity: HashMap<(String, i64, i64), Vec<usize>> = HashMap::new();
            for (index, message) in messages.iter().enumerate().filter(|(idx, message)| {
                is_unified_log_message(message) && !in_complete_unified_turn[*idx]
            }) {
                clipped_activity
                    .entry((
                        message.session_id.clone(),
                        message.timestamp,
                        message.tokens.total(),
                    ))
                    .or_default()
                    .push(index);
            }

            let mut ah_order: Vec<usize> = (0..ah_units.len()).collect();
            ah_order.sort_by(|&a, &b| {
                let ua = &ah_units[a];
                let ub = &ah_units[b];
                let ka = messages[ua.rows[0]].dedup_key.as_deref().unwrap_or("");
                let kb = messages[ub.rows[0]].dedup_key.as_deref().unwrap_or("");
                (ua.kind, ua.timestamp, ka).cmp(&(ub.kind, ub.timestamp, kb))
            });

            let mut ah_unit_covered = vec![false; ah_units.len()];
            // Unified rows that replace a single-model agent-host unit take
            // that model when the log itself could not attribute one (for
            // example in a session that switched models between turns).
            let mut model_carryover: Vec<(Vec<usize>, String)> = Vec::new();

            // Pass 1a: match per-turn agent-host units against complete unified
            // turns first so single-call exact-timestamp fallbacks cannot steal
            // sub-calls from a multi-call unified turn.
            for &unit_idx in &ah_order {
                let unit = &ah_units[unit_idx];
                if unit.kind != AgentHostUnitKind::Turn {
                    continue;
                }
                let session_id = &messages[unit.rows[0]].session_id;
                let aggregate_key = aggregate_coverage_key(session_id, &unit.tokens, unit.calls);
                let covering_rows = if unit.started_only {
                    claim_unified_turn_at_or_after(
                        unified_coverage.by_aggregate.get(&aggregate_key),
                        &messages,
                        &mut consumed_ah,
                        unit.timestamp,
                    )
                } else {
                    claim_unified_turn(
                        unified_coverage.by_aggregate.get(&aggregate_key),
                        &messages,
                        &mut consumed_ah,
                        Some(unit.timestamp),
                    )
                };
                if let Some(rows) = covering_rows {
                    ah_unit_covered[unit_idx] = true;
                    if unit.rows.len() > 1
                        && rows.iter().any(|&i| {
                            messages[i].model_id == UNKNOWN_MODEL
                                || has_metadata_model(&messages[i])
                        })
                    {
                        // Never guess model order. If the per-model breakdown
                        // cannot be paired one-to-one, retain the snapshot.
                        let mut unmatched = unit.rows.clone();
                        let mut pairs = Vec::new();
                        for &i in &rows {
                            let mut matches = unmatched.iter().enumerate().filter(|&(_, &j)| {
                                messages[j].tokens == messages[i].tokens
                                    && agent_host_calls(&messages[j]) == 1
                            });
                            let Some((pos, &j)) = matches.next() else {
                                break;
                            };
                            if matches.next().is_some() {
                                break;
                            }
                            unmatched.swap_remove(pos);
                            pairs.push((vec![i], messages[j].model_id.clone()));
                        }
                        if pairs.len() == rows.len() && unmatched.is_empty() {
                            model_carryover.extend(pairs);
                        } else if !rows
                            .iter()
                            .any(|&i| messages[i].model_attribution_conflicted)
                        {
                            for i in rows {
                                keep[i] = false;
                            }
                            continue;
                        }
                    }
                    for &row in &unit.rows {
                        keep[row] = false;
                    }
                    if let Some(model) = agent_host_unit_known_model(&messages, unit) {
                        model_carryover.push((rows, model));
                    }
                }
            }

            // Pass 1b: match remaining single-call agent-host turns against
            // clipped mid-turn unified rows (never stealing sub-calls from a
            // complete unified turn).
            for &unit_idx in &ah_order {
                if ah_unit_covered[unit_idx] {
                    continue;
                }
                let unit = &ah_units[unit_idx];
                if unit.kind != AgentHostUnitKind::Turn || unit.rows.len() != 1 || unit.calls != 1 {
                    continue;
                }
                let session_id = &messages[unit.rows[0]].session_id;
                let key = (session_id.clone(), unit.timestamp, unit.tokens.total());
                if let Some(row) = claim_compatible_unified_row(
                    clipped_activity.get(&key),
                    &messages,
                    &mut consumed_ah,
                    &unit.tokens,
                    agent_host_unit_model(&messages, unit),
                ) {
                    ah_unit_covered[unit_idx] = true;
                    keep[unit.rows[0]] = false;
                    if let Some(model) = agent_host_unit_known_model(&messages, unit) {
                        model_carryover.push((vec![row], model));
                    }
                }
            }

            discard_partial_turns(
                &messages,
                &unified_coverage.all_rows,
                &ah_units,
                &ah_order,
                &mut consumed_ah,
                &mut keep,
            );

            // Pass 1c: match session-level rollups (`:session:` / `:session-gap`)
            // against remaining unconsumed unified turns: one exactly matching
            // turn, or all remaining session turns summing to it exactly.
            // Otherwise the turns that fit inside the rollup are covered by
            // it, and only the uncovered remainder of the rollup is kept.
            for &unit_idx in &ah_order {
                let unit = &ah_units[unit_idx];
                if !matches!(
                    unit.kind,
                    AgentHostUnitKind::Session | AgentHostUnitKind::SessionGap
                ) {
                    continue;
                }
                let session_id = messages[unit.rows[0]].session_id.clone();
                let max_ts = unit.rollup_cutoff();
                let aggregate_key = aggregate_coverage_key(&session_id, &unit.tokens, unit.calls);
                let exact_rows = claim_unified_turn(
                    unified_coverage.by_aggregate.get(&aggregate_key),
                    &messages,
                    &mut consumed_ah,
                    max_ts,
                )
                .or_else(|| {
                    claim_unified_session_turns(
                        &unified_coverage.by_session,
                        &messages,
                        &session_id,
                        &mut consumed_ah,
                        &unit.tokens,
                        unit.calls,
                        max_ts,
                    )
                });
                if let Some(rows) = exact_rows {
                    for &row in &unit.rows {
                        keep[row] = false;
                    }
                    if let Some(model) = agent_host_unit_known_model(&messages, unit) {
                        model_carryover.push((rows, model));
                    }
                    continue;
                }

                let claimed = claim_unified_session_turns_within(
                    &unified_coverage.by_session,
                    &messages,
                    &session_id,
                    &mut consumed_ah,
                    &unit.tokens,
                    unit.calls,
                    max_ts,
                );
                if claimed.is_empty() {
                    continue;
                }
                let rollup_rows = unit.rows.clone();
                let known_model = agent_host_unit_known_model(&messages, unit);
                let claimed_calls = claimed.len();
                shrink_agent_host_rollup(&mut messages, &rollup_rows, &claimed, &mut keep);
                if let Some(model) = known_model {
                    model_carryover.push((claimed, model));
                }

                // Keep the shrunken unit current for legacy deduplication.
                let remaining_rows: Vec<usize> =
                    rollup_rows.into_iter().filter(|&row| keep[row]).collect();
                if remaining_rows.is_empty() {
                    continue;
                }
                let mut tokens = TokenBreakdown::default();
                for &row in &remaining_rows {
                    tokens.add_assign_saturating(&messages[row].tokens);
                }
                let unit = &mut ah_units[unit_idx];
                unit.rows = remaining_rows;
                unit.tokens = tokens;
                unit.calls = unit.calls.saturating_sub(claimed_calls).max(1);
            }

            for (rows, model_id) in model_carryover {
                for row in rows {
                    let message = &mut messages[row];
                    if (message.model_id == UNKNOWN_MODEL || has_metadata_model(message))
                        && !message.model_attribution_conflicted
                        && model_id != UNKNOWN_MODEL
                        && message.model_id != model_id
                    {
                        message.model_id = model_id.clone();
                        message.cost = 0.0;
                        message.cost_source = super::CostSource::Unknown;
                    }
                }
            }
        }

        if has_legacy {
            // Fork (missuo/tokens): one representation per span of a session.
            //
            // Grok does not stop writing `updates.jsonl` once it starts writing
            // `logs/unified.jsonl`; it writes both. A legacy `turn_completed` row is a
            // rollup of the whole turn (one row, `modelCalls: 24`) stamped when the
            // turn ends, while the unified log records each inference on its own. Row
            // matching on (session, timestamp, total) therefore never pairs them, and
            // the merge became additive: on a real ~/.grok the two sources summed to
            // 736,368,151 tokens for 371,195,209 of activity, session by session
            // identical on both sides. See missuo/tokens#54.
            //
            // So a session the unified log covers is taken from the unified log from
            // its first unified row onwards. Legacy rows stamped before that row are
            // history the unified log never saw and are kept, which is what a
            // partially migrated session needs. Sessions the unified log does not
            // mention keep all of their legacy rows. No span is ever counted twice; a
            // turn that straddles the moment logging began is taken from the unified
            // side alone and may undercount, which is the safe direction.
            let mut unified_start: HashMap<&str, i64> = HashMap::new();
            for message in messages
                .iter()
                .filter(|message| is_unified_log_message(message))
            {
                unified_start
                    .entry(message.session_id.as_str())
                    .and_modify(|start| *start = (*start).min(message.timestamp))
                    .or_insert(message.timestamp);
            }

            for (index, message) in messages.iter().enumerate() {
                if is_unified_log_message(message) || is_agent_host_usage_message(message) {
                    continue;
                }
                if let Some(&start) = unified_start.get(message.session_id.as_str()) {
                    if message.timestamp >= start {
                        keep[index] = false;
                    }
                }
            }
        }
    }

    if has_agent_host && has_legacy {
        deduplicate_legacy_against_agent_host(&mut messages, &ah_units, &mut keep);
    }

    messages
        .into_iter()
        .zip(keep)
        .filter_map(|(message, keep)| keep.then_some(message))
        .collect()
}

fn consume_count<K: Eq + std::hash::Hash>(counts: &mut HashMap<K, usize>, key: &K) -> bool {
    counts.get_mut(key).is_some_and(|count| {
        if *count == 0 {
            false
        } else {
            *count -= 1;
            true
        }
    })
}

fn agent_host_turn_key(message: &UnifiedMessage) -> Option<(&str, bool)> {
    let rest = parse_agent_host_key(message)?.canonical_suffix;
    let (after_segment, started_only) = if let Some(s) = rest.strip_prefix(":turn:") {
        (s, false)
    } else {
        (rest.strip_prefix(":turn-started:")?, true)
    };
    let turn_key = after_segment
        .strip_suffix(message.model_id.as_str())?
        .strip_suffix(':')?;
    Some((turn_key, started_only))
}

fn is_agent_host_session_rollup(message: &UnifiedMessage) -> bool {
    parse_agent_host_key(message).is_some_and(|parts| {
        parts.canonical_suffix.starts_with(":session:")
            || parts.canonical_suffix.starts_with(":session-unbounded:")
    })
}

fn is_agent_host_session_gap(message: &UnifiedMessage) -> bool {
    parse_agent_host_key(message).is_some_and(|parts| {
        matches!(
            parts.canonical_suffix,
            ":session-gap" | ":session-gap-unbounded"
        )
    })
}

fn is_agent_host_unbounded_rollup(message: &UnifiedMessage) -> bool {
    parse_agent_host_key(message).is_some_and(|parts| {
        parts.canonical_suffix.starts_with(":session-unbounded:")
            || parts.canonical_suffix == ":session-gap-unbounded"
    })
}

fn models_compatible(left: &str, right: &str) -> bool {
    left == right || left == UNKNOWN_MODEL || right == UNKNOWN_MODEL
}

fn has_metadata_model(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .is_some_and(|key| key.starts_with(METADATA_MODEL_PREFIX))
}

fn is_unified_log_message(message: &UnifiedMessage) -> bool {
    message.dedup_key.as_deref().is_some_and(|key| {
        key.starts_with(UNIFIED_LOG_DEDUP_PREFIX) || key.starts_with(METADATA_MODEL_PREFIX)
    })
}

/// A legacy `updates.jsonl` row built from a `turn_completed` usage record,
/// as opposed to one reconstructed from cumulative token counters.
fn is_legacy_usage_message(message: &UnifiedMessage) -> bool {
    message.dedup_key.as_deref().is_some_and(|key| {
        key.starts_with("grok:") && (key.contains(":usage:") || key.contains(":prompt:"))
    })
}

fn is_agent_host_usage_message(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .is_some_and(|key| key.starts_with(AGENT_HOST_USAGE_DEDUP_PREFIX))
}

fn is_legacy_fallback_message(message: &UnifiedMessage) -> bool {
    let Some(key) = message.dedup_key.as_deref() else {
        return false;
    };
    key.starts_with("grok:") && !key.contains(":usage:") && !key.ends_with(":signals")
}

/// A legacy row reconstructed from cumulative token counters, which only a
/// timestamp can pair with an agent-host turn. Prompt-keyed rows are usage
/// records with a full breakdown, so the agent-host lane matches them by token
/// signature instead and never drops one just for sharing a timestamp.
fn is_legacy_counter_fallback_message(message: &UnifiedMessage) -> bool {
    is_legacy_fallback_message(message) && !is_legacy_usage_message(message)
}

fn unified_log_process_start_pid(value: &Value) -> Option<i64> {
    if value.get("msg").and_then(Value::as_str) != Some("AuthManager::new") {
        return None;
    }
    required_non_negative_i64(value.get("pid"))
}

fn unified_log_parent_model(value: &Value) -> Option<(i64, String)> {
    let pid = required_non_negative_i64(value.get("pid"))?;
    let context = value.get("ctx")?;
    let model_id = match value.get("msg").and_then(Value::as_str)? {
        "subagent read parent config (live)" => {
            authoritative_model(context.get("session_model_id"))
                .or_else(|| authoritative_model(context.get("parent_model")))
                .or_else(|| authoritative_model(context.get("global_model_id")))
        }
        "subagent model resolved" | "subagent spawn credentials" => {
            authoritative_model(context.get("parent_model"))
        }
        _ => None,
    }?;
    Some((pid, model_id))
}

fn unified_log_model_change(value: &Value) -> Option<(Option<i64>, Option<String>, String)> {
    let pid = match value.get("pid") {
        Some(value) => Some(required_non_negative_i64(Some(value))?),
        None => None,
    };
    let context = value.get("ctx")?;
    let model_id = match value.get("msg").and_then(Value::as_str)? {
        "model changed" => authoritative_model(context.get("model")),
        "model catalog: notifying clients" => authoritative_model(context.get("current_model_id")),
        "backend_search: model switch" => authoritative_model(context.get("new_model"))
            .or_else(|| authoritative_model(context.get("model")))
            .or_else(|| authoritative_model(context.get("current_model_id"))),
        "subagent model resolved" => authoritative_model(context.get("model_id"))
            .or_else(|| authoritative_model(context.get("model"))),
        _ => None,
    }?;

    let session_id =
        extract_string(value.get("sid")).filter(|session_id| !session_id.trim().is_empty());
    (pid.is_some() || session_id.is_some()).then_some((pid, session_id, model_id))
}

fn required_non_negative_i64(value: Option<&Value>) -> Option<i64> {
    extract_i64(value).filter(|value| *value >= 0)
}

fn optional_non_negative_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(value) => required_non_negative_i64(Some(value)),
        None => Some(0),
    }
}

fn unified_log_dedup_key(session_id: &str, value: &Value) -> String {
    let event_id = [
        &["event_id"][..],
        &["eventId"][..],
        &["id"][..],
        &["uuid"][..],
        &["ctx", "event_id"][..],
        &["ctx", "eventId"][..],
        &["ctx", "id"][..],
        &["ctx", "uuid"][..],
    ]
    .into_iter()
    .find_map(|path| {
        get_path(value, path)
            .and_then(|value| extract_string(Some(value)))
            .filter(|id| !id.trim().is_empty())
    });

    let identity = event_id.map_or_else(
        || {
            // Without a source event ID, the complete normalized row is the
            // stable discriminator. Exact duplicate rows still collapse, but
            // rows that happen to share timestamp and token fields do not.
            format!(
                "row:{}",
                serde_json::to_string(value).unwrap_or_else(|_| String::new())
            )
        },
        |event_id| format!("id:{event_id}"),
    );
    format!("{UNIFIED_LOG_DEDUP_PREFIX}{session_id}:{identity}")
}

fn fallback_unified_metadata(session_id: &str, timestamp: i64) -> GrokMetadata {
    GrokMetadata {
        session_id: session_id.to_string(),
        model_id: None,
        timestamp,
        workspace_key: None,
        workspace_label: None,
    }
}

fn read_unified_session_metadata(path: &Path) -> HashMap<String, GrokMetadata> {
    let Some((_, workspaces)) = unified_session_tree(path) else {
        return HashMap::new();
    };

    let mut metadata_by_session = HashMap::new();
    for (workspace_dir, session_dirs) in workspaces {
        let workspace_key = workspace_dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(percent_decode_lossy)
            .and_then(|decoded| normalize_workspace_key(&decoded));
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

        for session_dir in session_dirs {
            let Some(session_id) = session_dir
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|id| !id.trim().is_empty())
            else {
                continue;
            };

            let updates_path = session_dir.join("updates.jsonl");
            let metadata = if updates_path.is_file() {
                read_metadata(&updates_path)
            } else {
                let mut metadata =
                    fallback_unified_metadata(session_id, file_modified_timestamp_ms(&session_dir));
                metadata.workspace_key = workspace_key.clone();
                metadata.workspace_label = workspace_label.clone();
                read_summary_metadata(&session_dir.join("summary.json"), &mut metadata);
                read_events_metadata(&session_dir.join("events.jsonl"), &mut metadata);
                read_signals_metadata(&session_dir.join("signals.json"), &mut metadata);
                metadata
            };
            metadata_by_session.insert(session_id.to_string(), metadata);
        }
    }

    if let Some(grok_home) = path.parent().and_then(Path::parent) {
        for session_dir in agent_host_session_dirs(grok_home) {
            let Some(session_id) = session_dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let entry = metadata_by_session
                .entry(session_id.to_string())
                .or_insert_with(|| {
                    fallback_unified_metadata(session_id, file_modified_timestamp_ms(&session_dir))
                });
            read_agent_host_dir_metadata(&session_dir, entry);
        }
    }

    metadata_by_session
}

fn agent_host_session_dirs(grok_home: &Path) -> Vec<PathBuf> {
    let sessions_root = grok_home.join("agent-host").join("sessions");
    let Ok(entries) = std::fs::read_dir(sessions_root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let session_dir = entry.path();
        if session_dir.is_dir() {
            dirs.push(session_dir);
        }
    }
    dirs.sort_unstable();
    dirs
}

fn unified_session_tree(path: &Path) -> Option<(PathBuf, UnifiedSessionTree)> {
    let grok_home = path.parent().and_then(Path::parent)?;
    let sessions_root = grok_home.join("sessions");
    let mut workspaces = Vec::new();
    let Ok(entries) = std::fs::read_dir(&sessions_root) else {
        return Some((sessions_root, workspaces));
    };

    for entry in entries.flatten() {
        let workspace_dir = entry.path();
        if !workspace_dir.is_dir() {
            continue;
        }
        let mut session_dirs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&workspace_dir) {
            for entry in entries.flatten() {
                let session_dir = entry.path();
                if session_dir.is_dir() {
                    session_dirs.push(session_dir);
                }
            }
        }
        session_dirs.sort_unstable();
        workspaces.push((workspace_dir, session_dirs));
    }
    workspaces.sort_by(|left, right| left.0.cmp(&right.0));

    Some((sessions_root, workspaces))
}

fn cache_path_suffix(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn non_negative_i64(value: Option<&Value>) -> i64 {
    extract_i64(value).unwrap_or(0).max(0)
}

fn effective_total_from_signals(value: &Value) -> i64 {
    let before = non_negative_i64(value.get("totalTokensBeforeCompaction"));
    let total = non_negative_i64(value.get("totalTokens"));
    match value.get("contextTokensUsed") {
        None => before.saturating_add(total),
        Some(ctx) => total.max(before.saturating_add(non_negative_i64(Some(ctx)))),
    }
}

fn model_id_from_signals(value: &Value) -> Option<String> {
    extract_string(value.get("primaryModelId")).or_else(|| {
        value
            .get("modelsUsed")
            .and_then(|models| models.as_array())
            .and_then(|models| models.first())
            .and_then(|model| extract_string(Some(model)))
    })
}

fn append_signals_reconciliation(
    updates_path: &Path,
    metadata: &GrokMetadata,
    messages: &mut Vec<UnifiedMessage>,
    fallback_model: &str,
) {
    let signals_path = match sibling(updates_path, "signals.json") {
        Some(path) => path,
        None => return,
    };
    let data = match read_file_or_none(&signals_path) {
        Some(data) => data,
        None => return,
    };
    let value: Value = match serde_json::from_slice(&data) {
        Ok(value) => value,
        Err(_) => return,
    };

    let signals_total = effective_total_from_signals(&value);
    if signals_total <= 0 {
        return;
    }

    let updates_total: i64 = messages.iter().map(|message| message.tokens.input).sum();
    let extra = signals_total.saturating_sub(updates_total);
    if extra <= 0 {
        return;
    }

    let model_id = model_id_from_signals(&value)
        .filter(|model| !model.trim().is_empty())
        .or_else(|| metadata.model_id.clone())
        .unwrap_or_else(|| fallback_model.to_string());
    // Anchor the reconciliation delta to the last recorded update activity rather
    // than signals.json's mtime. The mtime advances every time Grok rewrites the
    // rollup for a live session, which would migrate this whole (potentially
    // multi-million-token) extra to a new day on each rescan and retroactively
    // shrink the prior day's total. The last update timestamp only moves when
    // genuine new activity is recorded, so the delta stays put across rescans.
    let timestamp = messages
        .iter()
        .map(|message| message.timestamp)
        .max()
        .unwrap_or(metadata.timestamp);

    let mut message = UnifiedMessage::new_with_dedup(
        CLIENT_ID,
        model_id,
        PROVIDER_ID,
        metadata.session_id.clone(),
        timestamp,
        TokenBreakdown {
            input: extra,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        },
        0.0,
        Some(format!("grok:{}:signals", metadata.session_id)),
    );
    message.set_workspace(
        metadata.workspace_key.clone(),
        metadata.workspace_label.clone(),
    );
    messages.push(message);
}

fn read_metadata(path: &Path) -> GrokMetadata {
    let session_dir = path.parent();
    let session_id = session_dir
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .filter(|id| !id.trim().is_empty())
        .unwrap_or("unknown")
        .to_string();

    let workspace_key = session_dir
        .and_then(|dir| dir.parent())
        .and_then(|workspace_dir| workspace_dir.file_name())
        .and_then(|name| name.to_str())
        .map(percent_decode_lossy)
        .and_then(|decoded| normalize_workspace_key(&decoded));
    let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

    let fallback_timestamp = file_modified_timestamp_ms(path);
    let mut metadata = GrokMetadata {
        session_id,
        model_id: None,
        timestamp: fallback_timestamp,
        workspace_key,
        workspace_label,
    };

    if let Some(summary_path) = sibling(path, "summary.json") {
        read_summary_metadata(&summary_path, &mut metadata);
    }
    if let Some(events_path) = sibling(path, "events.jsonl") {
        read_events_metadata(&events_path, &mut metadata);
    }
    if let Some(signals_path) = sibling(path, "signals.json") {
        read_signals_metadata(&signals_path, &mut metadata);
    }

    metadata
}

fn read_signals_metadata(path: &Path, metadata: &mut GrokMetadata) {
    let Some(data) = read_file_or_none(path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&data) else {
        return;
    };

    if metadata.model_id.is_none() {
        metadata.model_id = model_id_from_signals(&value);
    }
}

fn read_summary_metadata(path: &Path, metadata: &mut GrokMetadata) {
    let Some(data) = read_file_or_none(path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&data) else {
        return;
    };

    if metadata.model_id.is_none() {
        metadata.model_id = extract_string(value.get("current_model_id"))
            .or_else(|| extract_string(value.get("model_id")));
    }

    if let Some(timestamp) = value
        .get("updated_at")
        .or_else(|| value.get("created_at"))
        .and_then(parse_timestamp_value)
    {
        metadata.timestamp = timestamp;
    }
}

fn read_events_metadata(path: &Path, metadata: &mut GrokMetadata) {
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };

    for line in lossy_lines(BufReader::new(file)).take(500) {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if metadata.model_id.is_none() {
            metadata.model_id = extract_string(value.get("model_id"));
        }
        if metadata.session_id == "unknown" {
            if let Some(session_id) = extract_string(value.get("session_id")) {
                metadata.session_id = session_id;
            }
        }
        if let Some(timestamp) = value.get("ts").and_then(parse_timestamp_value) {
            metadata.timestamp = timestamp;
        }

        if metadata.model_id.is_some() && metadata.session_id != "unknown" {
            break;
        }
    }
}

fn sibling(path: &Path, file_name: &str) -> Option<PathBuf> {
    Some(path.parent()?.join(file_name))
}

fn extract_model_id(value: &Value) -> Option<String> {
    for path in [
        &["params", "update", "_meta", "modelId"][..],
        &["params", "_meta", "modelId"][..],
        &["params", "modelId"][..],
        &["model_id"][..],
        &["modelId"][..],
        &["model"][..],
    ] {
        if let Some(model_id) = get_path(value, path).and_then(|value| extract_string(Some(value)))
        {
            if !model_id.trim().is_empty() {
                return Some(model_id);
            }
        }
    }
    None
}

fn extract_total_tokens(value: &Value) -> Option<i64> {
    for path in [
        &["params", "_meta", "totalTokens"][..],
        &["params", "update", "_meta", "totalTokens"][..],
        &["params", "update", "totalTokens"][..],
        &["params", "totalTokens"][..],
        &["usage", "totalTokens"][..],
        &["totalTokens"][..],
    ] {
        if let Some(total) = get_path(value, path).and_then(|value| extract_i64(Some(value))) {
            return Some(total);
        }
    }
    None
}

fn extract_timestamp_ms(value: &Value) -> Option<i64> {
    for path in [
        &["params", "_meta", "agentTimestampMs"][..],
        &["params", "update", "_meta", "agentTimestampMs"][..],
        &["params", "timestamp"][..],
        &["timestamp"][..],
        &["ts"][..],
    ] {
        if let Some(timestamp) = get_path(value, path).and_then(parse_timestamp_value) {
            return Some(timestamp);
        }
    }
    None
}

fn is_user_message_chunk(value: &Value) -> bool {
    get_path(value, &["params", "update", "sessionUpdate"]).and_then(|value| value.as_str())
        == Some("user_message_chunk")
}

fn get_path<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter()
        .try_fold(value, |current, key| current.get(*key))
}

fn percent_decode_lossy(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                decoded.push((high << 4) | low);
                i += 3;
                continue;
            }
        }

        decoded.push(bytes[i]);
        i += 1;
    }

    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `updates_jsonl` is taken as bytes so fixtures can contain sequences a
    /// `&str` cannot hold (undecodable bytes, a UTF-8 BOM); `&str` and `&String`
    /// still pass through unchanged.
    fn write_fixture(
        updates_jsonl: impl AsRef<[u8]>,
        summary_json: Option<&str>,
        signals_json: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let session_dir = temp
            .path()
            .join(".grok")
            .join("sessions")
            .join("%2Ftmp%2Fproject")
            .join("session-1");
        std::fs::create_dir_all(&session_dir).unwrap();
        let updates_path = session_dir.join("updates.jsonl");
        std::fs::write(&updates_path, updates_jsonl.as_ref()).unwrap();
        if let Some(summary_json) = summary_json {
            std::fs::write(session_dir.join("summary.json"), summary_json).unwrap();
        }
        if let Some(signals_json) = signals_json {
            std::fs::write(session_dir.join("signals.json"), signals_json).unwrap();
        }
        (temp, updates_path)
    }

    fn usage_line(event_id: &str, timestamp_ms: i64, input: i64, output: i64) -> String {
        format!(
            r#"{{"method":"session/update","params":{{"sessionId":"session-1","update":{{"sessionUpdate":"turn_completed","usage":{{"inputTokens":{input},"outputTokens":{output},"totalTokens":{}}}}},"_meta":{{"eventId":"{event_id}","agentTimestampMs":{timestamp_ms}}}}}}}"#,
            input + output
        )
    }

    fn write_unified_fixture(unified_jsonl: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let logs_dir = temp.path().join(".grok/logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let path = logs_dir.join("unified.jsonl");
        std::fs::write(&path, unified_jsonl).unwrap();
        (temp, path)
    }

    fn test_message(session_id: &str, dedup_key: &str) -> UnifiedMessage {
        UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            "grok-build",
            PROVIDER_ID,
            session_id,
            1_700_000_000_000,
            TokenBreakdown::default(),
            0.0,
            Some(dedup_key.to_string()),
        )
    }

    #[test]
    fn parses_unified_log_token_breakdown_without_double_counting_reasoning() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2023-11-14T22:13:19Z","pid":17,"sid":"session-1","msg":"model changed","ctx":{"model":"grok-composer-2.5-fast"}}
{"ts":"2023-11-14T22:13:19Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-4.5"}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}
{"ts":"2023-11-14T22:13:21Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":80,"cached_prompt_tokens":0,"completion_tokens":12,"reasoning_tokens":0}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":60,"completion_tokens":25,"reasoning_tokens":5}}
{"ts":"2023-11-14T22:13:22Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":3,"prompt_tokens":10,"cached_prompt_tokens":11,"completion_tokens":1,"reasoning_tokens":0}}
{"ts":"2023-11-14T22:13:23Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":4,"prompt_tokens":10,"cached_prompt_tokens":0,"completion_tokens":1,"reasoning_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].client, CLIENT_ID);
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[0].session_id, "session-1");
        assert_eq!(messages[0].tokens.input, 40);
        assert_eq!(messages[0].tokens.cache_read, 60);
        assert_eq!(messages[0].tokens.output, 20);
        assert_eq!(messages[0].tokens.reasoning, 5);
        assert_eq!(messages[0].tokens.total(), 125);
        assert_eq!(messages[0].message_count, 1);
        assert!(messages[0].is_turn_start);
        assert_eq!(messages[1].tokens.input, 80);
        assert_eq!(messages[1].tokens.output, 12);
        assert_eq!(messages[1].message_count, 0);
        assert!(!messages[1].is_turn_start);
        assert_eq!(messages[2].tokens.input, 0);
        assert_eq!(messages[2].tokens.cache_read, 10);
        assert_eq!(messages[2].tokens.output, 1);
        assert_eq!(messages[2].tokens.total(), 11);
        assert_eq!(messages[2].message_count, 0);
        assert!(!messages[2].is_turn_start);
        assert_eq!(messages[3].tokens.input, 10);
        assert_eq!(messages[3].tokens.output, 0);
        assert_eq!(messages[3].tokens.reasoning, 1);
        assert_eq!(messages[3].tokens.total(), 11);
        assert_eq!(messages[3].message_count, 0);
        assert!(!messages[3].is_turn_start);
    }

    #[test]
    fn unified_log_keeps_distinct_rows_when_fallback_timestamp_and_tokens_repeat() {
        let (_temp, path) = write_unified_fixture(
            r#"{"pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":25,"request_id":"first"}}
{"pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":25,"request_id":"second"}}
{"pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":25,"request_id":"first"}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
        assert_eq!(messages[0].timestamp, messages[1].timestamp);
        assert_eq!(messages[0].tokens.total(), messages[1].tokens.total());
    }

    #[test]
    fn unified_log_preserves_session_workspace_metadata() {
        let temp = tempfile::TempDir::new().unwrap();
        let logs_dir = temp.path().join("home/.grok/logs");
        let session_dir = temp
            .path()
            .join("home/.grok/sessions/%2Ftmp%2Fproject/session-1");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("summary.json"),
            r#"{"current_model_id":"grok-4.5","updated_at":"2023-11-14T22:13:20Z"}"#,
        )
        .unwrap();
        let path = logs_dir.join("unified.jsonl");
        std::fs::write(
            &path,
            r#"{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-1","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"cached_prompt_tokens":2,"completion_tokens":4,"reasoning_tokens":1}}"#,
        )
        .unwrap();

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.5");
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/project"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("project"));
    }

    #[test]
    fn unified_log_applies_pidless_session_model_switch() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2023-11-14T22:13:18Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-4.5"}}
{"ts":"2023-11-14T22:13:19Z","pid":17,"sid":"session-with-model-event","msg":"model changed","ctx":{"model":"grok-composer-2.5-fast"}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"sid":"session-with-model-event","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":1}}
{"ts":"2023-11-14T22:13:21Z","sid":"session-with-model-event","msg":"model changed","ctx":{"model":"grok-4.1-fast"}}
{"ts":"2023-11-14T22:13:22Z","pid":17,"sid":"session-with-model-event","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":15,"completion_tokens":2}}
{"ts":"2023-11-14T22:13:23Z","pid":17,"sid":"session-without-model-event","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":20,"completion_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[1].model_id, "grok-4.1-fast");
        assert_eq!(messages[2].model_id, "grok-4.5");
    }

    #[test]
    fn unified_log_expires_pid_scoped_models_on_process_restart() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2023-11-14T22:13:17Z","sid":"session-stable","msg":"model changed","ctx":{"model":"grok-session"}}
{"ts":"2023-11-14T22:13:18Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-old"}}
{"ts":"2023-11-14T22:13:19Z","pid":17,"sid":"session-old","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":1}}
{"ts":"2023-11-14T22:13:20Z","pid":17,"msg":"AuthManager::new","src":"shell","ctx":{}}
{"ts":"2023-11-14T22:13:21Z","pid":17,"sid":"session-stable","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":15,"completion_tokens":1}}
{"ts":"2023-11-14T22:13:22Z","pid":17,"sid":"session-new","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":20,"completion_tokens":2}}
{"ts":"2023-11-14T22:13:23Z","pid":17,"msg":"model catalog: notifying clients","ctx":{"current_model_id":"grok-new"}}
{"ts":"2023-11-14T22:13:24Z","pid":17,"sid":"session-new","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":30,"completion_tokens":3}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);

        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].model_id, "grok-old");
        assert_eq!(messages[1].model_id, "grok-session");
        assert_eq!(messages[2].model_id, UNKNOWN_MODEL);
        assert_eq!(messages[3].model_id, "grok-new");
    }

    #[test]
    fn unified_log_attributes_parent_and_child_models_by_exact_scope() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2026-07-31T00:00:00Z","pid":17,"msg":"subagent read parent config (live)","ctx":{"session_model_id":" grok-4.6 ","parent_model":"grok-4.5","global_model_id":"grok-4.4"}}
{"ts":"2026-07-31T00:00:01Z","pid":17,"sid":"parent","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:02Z","pid":17,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child-a","effective_model":" grok-4.7 ","effective_model_raw":"raw-a","parent_model":"grok-4.6"}}
{"ts":"2026-07-31T00:00:03Z","pid":17,"sid":"child-a","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":11,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:04Z","pid":17,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child-b","effective_model":"grok-4.8","parent_model":"grok-4.6"}}
{"ts":"2026-07-31T00:00:05Z","pid":17,"sid":"child-b","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":12,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:06Z","sid":"child-a","msg":"model changed","ctx":{"model":"grok-global"}}
{"ts":"2026-07-31T00:00:07Z","pid":17,"sid":"child-a","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":13,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:08Z","sid":"ordinary","msg":"model changed","ctx":{"model":" grok-ordinary "}}
{"ts":"2026-07-31T00:00:09Z","pid":17,"sid":"ordinary","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":14,"completion_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);
        assert_eq!(
            messages
                .iter()
                .map(|message| message.model_id.as_str())
                .collect::<Vec<_>>(),
            [
                "grok-4.6",
                "grok-4.7",
                "grok-4.8",
                "grok-4.7",
                "grok-ordinary"
            ]
        );
    }

    #[test]
    fn unified_log_fails_closed_on_conflicting_child_evidence() {
        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2026-07-31T00:00:00Z","pid":19,"sid":"child","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:01Z","pid":19,"msg":"subagent spawn credentials","ctx":{"subagent_id":"child","effective_model":"grok-4.8"}}
{"ts":"2026-07-31T00:00:02Z","pid":19,"msg":"subagent failed","ctx":{"subagent_id":"child","effective_model":"grok-4.9"}}
{"ts":"2026-07-31T00:00:03Z","pid":19,"sid":"child","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":11,"completion_tokens":2}}
{"ts":"2026-07-31T00:00:04Z","pid":19,"msg":"subagent completed","ctx":{"subagent_id":"missing","effective_model":null}}
{"ts":"2026-07-31T00:00:05Z","pid":19,"sid":"missing","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":12,"completion_tokens":2}}"#,
        );

        let messages = parse_grok_unified_log_file(&path);
        assert_eq!(messages.len(), 3);
        assert!(messages
            .iter()
            .all(|message| message.model_id == UNKNOWN_MODEL));
    }

    #[test]
    fn unified_log_snapshot_ignores_rows_appended_after_scan_start() {
        use std::io::Write;

        let (_temp, path) = write_unified_fixture(
            r#"{"ts":"2026-07-31T00:00:00Z","pid":23,"sid":"first","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":10,"completion_tokens":2}}
"#,
        );
        let prefix_len = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(
                br#"{"ts":"2026-07-31T00:00:01Z","pid":23,"sid":"second","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":11,"completion_tokens":2}}
"#,
            )
            .unwrap();

        assert_eq!(
            parse_grok_unified_log_file_with_prefix(&path, prefix_len).len(),
            1
        );
        assert_eq!(parse_grok_unified_log_file(&path).len(), 2);
    }

    #[test]
    fn selector_recovers_unified_model_and_workspace_from_consistent_legacy_rows() {
        let mut legacy = test_message("covered", "grok:covered:0");
        legacy.model_id = "grok-4.5".to_string();
        legacy.set_workspace(
            Some("/tmp/project".to_string()),
            Some("project".to_string()),
        );
        let mut unified = test_message("covered", "grok-unified:covered:1:1:1");
        unified.model_id = UNKNOWN_MODEL.to_string();
        unified.workspace_key = None;
        unified.workspace_label = None;

        let messages = prefer_unified_log_messages(vec![legacy, unified]);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.5");
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/project"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("project"));
    }

    #[test]
    fn selector_retains_uncovered_legacy_history_for_partially_unified_session() {
        let mut older_legacy = test_message("covered", "grok:covered:older");
        older_legacy.timestamp = 1_700_000_000_000;
        older_legacy.tokens.input = 10;

        let mut covered_legacy = test_message("covered", "grok:covered:covered");
        covered_legacy.timestamp = 1_700_000_001_000;
        covered_legacy.tokens.input = 20;

        let mut covered_unified = test_message("covered", "grok-unified:covered:event");
        covered_unified.timestamp = covered_legacy.timestamp;
        covered_unified.tokens.input = covered_legacy.tokens.input;

        let messages =
            prefer_unified_log_messages(vec![older_legacy, covered_legacy, covered_unified]);

        assert_eq!(messages.len(), 2);
        assert!(messages
            .iter()
            .any(|message| message.dedup_key.as_deref() == Some("grok:covered:older")));
        assert!(messages.iter().any(is_unified_log_message));
    }

    #[test]
    fn selector_is_order_invariant_for_activity_and_fallback_rows() {
        let legacy_activity = test_message("covered", "grok:covered:usage:turn");
        let mut legacy_fallback = test_message("covered", "grok:covered:fallback");
        legacy_fallback.tokens.input = 10;
        let unified = test_message("covered", "grok-unified:covered:event");

        let first_order = prefer_unified_log_messages(vec![
            legacy_activity.clone(),
            legacy_fallback.clone(),
            unified.clone(),
        ]);
        let second_order =
            prefer_unified_log_messages(vec![legacy_fallback, legacy_activity, unified]);

        assert_eq!(first_order, second_order);
        assert_eq!(
            first_order
                .iter()
                .map(|message| message.dedup_key.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("grok-unified:covered:event")]
        );
    }

    #[test]
    fn selector_never_adds_a_turn_rollup_to_its_own_inferences() {
        // The shape Grok actually writes: one legacy row summarising the turn,
        // stamped when it ends, and the same turn's inferences in the unified
        // log, stamped before it.
        let mut rollup = test_message("session", "grok:session:usage:turn-1");
        rollup.timestamp = 1_700_000_010_000;
        rollup.tokens = TokenBreakdown {
            input: 30,
            ..TokenBreakdown::default()
        };

        let mut inferences = Vec::new();
        for (index, offset) in [0i64, 3_000, 6_000].into_iter().enumerate() {
            let mut row = test_message("session", &format!("grok-unified:session:{index}"));
            row.timestamp = 1_700_000_000_000 + offset;
            row.tokens = TokenBreakdown {
                input: 10,
                ..TokenBreakdown::default()
            };
            inferences.push(row);
        }

        let mut messages = inferences;
        messages.push(rollup);
        let selected = prefer_unified_log_messages(messages);

        let total: i64 = selected.iter().map(|m| m.tokens.total()).sum();
        assert_eq!(
            total, 30,
            "the turn must be counted once, not rollup + inferences"
        );
        assert!(selected.iter().all(is_unified_log_message));
    }

    #[test]
    fn prefers_unified_log_messages_only_for_covered_sessions() {
        let covered_legacy = test_message("covered", "grok:covered:0");
        let uncovered_legacy = test_message("fallback", "grok:fallback:0");
        let covered_unified = test_message("covered", "grok-unified:covered:1:1:1");

        let messages =
            prefer_unified_log_messages(vec![covered_legacy, uncovered_legacy, covered_unified]);

        assert_eq!(messages.len(), 2);
        assert!(messages
            .iter()
            .any(|message| { message.session_id == "covered" && is_unified_log_message(message) }));
        assert!(messages
            .iter()
            .any(|message| message.session_id == "fallback"));
    }

    #[test]
    fn keeps_parsing_updates_after_an_undecodable_line() {
        let mut fixture = Vec::new();
        fixture.extend_from_slice(usage_line("turn-1", 1_700_000_001_000, 10, 1).as_bytes());
        fixture.push(b'\n');
        // A lone 0xff can never appear in valid UTF-8, so `BufRead::lines()`
        // reports this line as `InvalidData`.
        fixture.extend_from_slice(b"{\"garbage\":\"\xff\xfe\"}\n");
        for index in 2..=100i64 {
            fixture.extend_from_slice(
                usage_line(
                    &format!("turn-{index}"),
                    1_700_000_001_000 + index * 1000,
                    10,
                    1,
                )
                .as_bytes(),
            );
            fixture.push(b'\n');
        }

        let (_temp, path) = write_fixture(&fixture, None, None);
        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 100);
        assert_eq!(messages.last().unwrap().timestamp, 1_700_000_101_000);
    }

    #[test]
    fn parses_first_update_of_a_bom_prefixed_file() {
        let mut fixture = Vec::new();
        fixture.extend_from_slice("\u{feff}".as_bytes());
        fixture.extend_from_slice(usage_line("turn-1", 1_700_000_001_000, 10, 1).as_bytes());
        fixture.push(b'\n');
        fixture.extend_from_slice(usage_line("turn-2", 1_700_000_002_000, 20, 2).as_bytes());
        fixture.push(b'\n');

        let (_temp, path) = write_fixture(&fixture, None, None);
        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].timestamp, 1_700_000_001_000);
        assert_eq!(messages[0].tokens.input, 10);
    }

    #[test]
    fn keeps_repeated_event_ids_in_distinct_dedup_keys() {
        let (_temp, path) = write_fixture(
            format!(
                "{}\n{}\n",
                usage_line("turn-1", 1_700_000_001_000, 10, 1),
                usage_line("turn-1", 1_700_000_002_000, 20, 2),
            ),
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("grok:session-1:usage:0:turn-1")
        );
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("grok:session-1:usage:1:turn-1")
        );
    }

    #[test]
    fn prefers_authoritative_usage_breakdown_when_available() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-4.5"}},"_meta":{"agentTimestampMs":1700000001000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":1200,"agentTimestampMs":1700000002000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":1000,"outputTokens":100,"reasoningTokens":20,"cachedReadTokens":400,"totalTokens":1100,"modelUsage":{"grok-4.5-build":{"inputTokens":1000,"outputTokens":100,"reasoningTokens":20,"cachedReadTokens":400,"totalTokens":1100}}}},"_meta":{"eventId":"turn-1","agentTimestampMs":1700000003000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.5");
        assert_eq!(messages[0].tokens.input, 600);
        assert_eq!(messages[0].tokens.output, 80);
        assert_eq!(messages[0].tokens.cache_read, 400);
        assert_eq!(messages[0].tokens.reasoning, 20);
        assert_eq!(messages[0].timestamp, 1700000003000);
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("grok:session-1:usage:0:turn-1")
        );
    }

    #[test]
    fn parses_inclusive_usage_buckets_without_total_tokens() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":25,"reasoningTokens":5,"cachedReadTokens":60}} ,"_meta":{"agentTimestampMs":1700000003000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 40);
        assert_eq!(messages[0].tokens.output, 20);
        assert_eq!(messages[0].tokens.cache_read, 60);
        assert_eq!(messages[0].tokens.reasoning, 5);
        assert_eq!(messages[0].tokens.total(), 125);
    }

    #[test]
    fn parses_grok_total_token_deltas_by_turn() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":100,"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-composer-2.5-fast"}},"_meta":{"agentTimestampMs":1700000001000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_thought_chunk"},"_meta":{"totalTokens":250,"agentTimestampMs":1700000002000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":300,"agentTimestampMs":1700000003000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-composer-2.5-fast"}},"_meta":{"agentTimestampMs":1700000004000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":450,"agentTimestampMs":1700000005000}}}"#,
            Some(
                r#"{"current_model_id":"grok-composer-2.5-fast","updated_at":"2023-11-14T22:13:20Z"}"#,
            ),
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].client, "grok");
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[0].provider_id, "xai");
        assert_eq!(messages[0].session_id, "session-1");
        assert_eq!(messages[0].tokens.input, 200);
        assert_eq!(messages[0].tokens.output, 0);
        assert_eq!(messages[0].timestamp, 1700000003000);
        assert_eq!(messages[0].workspace_key.as_deref(), Some("/tmp/project"));
        assert_eq!(messages[0].workspace_label.as_deref(), Some("project"));
        assert_eq!(messages[1].tokens.input, 150);
        assert_eq!(messages[1].timestamp, 1700000005000);
    }

    #[test]
    fn uses_summary_model_when_update_model_is_missing() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":220,"agentTimestampMs":1700000001000}}}"#,
            Some(
                r#"{"current_model_id":"grok-composer-2.5-fast","updated_at":"2023-11-14T22:13:20Z"}"#,
            ),
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-composer-2.5-fast");
        assert_eq!(messages[0].tokens.input, 220);
    }

    #[test]
    fn ignores_repeated_and_decreasing_total_tokens() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":100,"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-composer-2.5-fast"}},"_meta":{"agentTimestampMs":1700000001000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":150,"agentTimestampMs":1700000002000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":150,"agentTimestampMs":1700000003000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":120,"agentTimestampMs":1700000004000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":200,"agentTimestampMs":1700000005000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 100);
        assert_eq!(messages[0].timestamp, 1700000005000);
    }

    #[test]
    fn preserves_total_tokens_without_model_metadata() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":120,"agentTimestampMs":1700000000000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, UNKNOWN_MODEL);
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].timestamp, 1700000000000);
    }

    #[test]
    fn creates_unknown_model_turn_without_model_metadata() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":100,"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":250,"agentTimestampMs":1700000002000}}}"#,
            None,
            None,
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, UNKNOWN_MODEL);
        assert_eq!(messages[0].tokens.input, 150);
        assert_eq!(messages[0].timestamp, 1700000002000);
    }

    #[test]
    fn adds_signals_reconciliation_when_compaction_exceeds_updates() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-build"}},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":171056,"agentTimestampMs":1700000001000}}}"#,
            None,
            Some(
                r#"{"primaryModelId":"grok-build","totalTokensBeforeCompaction":3224659,"contextTokensUsed":172309}"#,
            ),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 171056);
        assert_eq!(messages[1].tokens.input, 3225912);
        assert_eq!(messages[1].model_id, "grok-build");
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("grok:session-1:signals")
        );
        assert_eq!(
            messages
                .iter()
                .map(|message| message.tokens.input)
                .sum::<i64>(),
            3396968
        );
    }

    #[test]
    fn signals_reconciliation_anchors_timestamp_to_last_update_not_file_mtime() {
        // The signals.json is written "now" (mtime far in the future relative to
        // the update timestamps). The reconciliation delta must be dated by the
        // last recorded update (1700000001000), NOT the signals.json mtime, so a
        // live session's extra does not migrate to a new day on every rescan.
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-build"}},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":171056,"agentTimestampMs":1700000001000}}}"#,
            None,
            Some(
                r#"{"primaryModelId":"grok-build","totalTokensBeforeCompaction":3224659,"contextTokensUsed":172309}"#,
            ),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[1].dedup_key.as_deref(),
            Some("grok:session-1:signals")
        );
        assert_eq!(messages[1].timestamp, 1700000001000);
    }

    #[test]
    fn skips_signals_reconciliation_when_updates_already_cover_signals() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"user_message_chunk"},"_meta":{"agentTimestampMs":1700000000000}}}
{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"agent_message_chunk"},"_meta":{"totalTokens":500,"agentTimestampMs":1700000001000}}}"#,
            None,
            Some(r#"{"primaryModelId":"grok-build","contextTokensUsed":400}"#),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 500);
    }

    #[test]
    fn uses_signals_model_when_updates_model_is_missing() {
        let (_temp, path) = write_fixture(
            r#"{"method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"available_commands_update"},"_meta":{"totalTokens":50,"agentTimestampMs":1700000000000}}}"#,
            None,
            Some(r#"{"primaryModelId":"grok-composer-2.5-fast","contextTokensUsed":250}"#),
        );

        let messages = parse_grok_updates_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 50);
        assert_eq!(messages[1].tokens.input, 200);
        assert_eq!(messages[1].model_id, "grok-composer-2.5-fast");
    }

    fn write_agent_host_fixture(
        session_id: &str,
        usage_json: &str,
        meta_json: Option<&str>,
        session_model: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let session_dir = temp
            .path()
            .join(".grok")
            .join("agent-host")
            .join("sessions")
            .join(session_id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let usage_path = session_dir.join("usage.json");
        std::fs::write(&usage_path, usage_json).unwrap();
        if let Some(meta_json) = meta_json {
            std::fs::write(session_dir.join("meta.json"), meta_json).unwrap();
        }
        if let Some(session_model) = session_model {
            std::fs::write(session_dir.join("grok-session-model"), session_model).unwrap();
        }
        (temp, usage_path)
    }

    #[test]
    fn parses_agent_host_usage_file_turns_with_inclusive_buckets_and_meta() {
        let usage = r#"{
            "sessionId": "128d6723-a0d4-45cf-9a43-a9c2585ed99e",
            "updatedAt": "2026-12-04T13:32:20.026Z",
            "session": {
                "inputTokens": 424242,
                "outputTokens": 5269,
                "cachedReadTokens": 358016,
                "cacheCreationTokens": 0,
                "reasoningTokens": 3827,
                "totalTokens": 429511,
                "modelCalls": 8,
                "turnCount": 2,
                "primaryModelId": "grok-4.7"
            },
            "turns": [
                {
                    "turnNumber": 1,
                    "endedAt": "2026-12-04T13:28:36.219Z",
                    "turnId": "b38eaf47-2f79-4868-a2ea-6b7017ee419e",
                    "inputTokens": 288253,
                    "outputTokens": 3665,
                    "cachedReadTokens": 223744,
                    "cacheCreationTokens": 0,
                    "reasoningTokens": 2457,
                    "totalTokens": 291918,
                    "modelCalls": 6,
                    "turnCount": 1,
                    "primaryModelId": "grok-4.7",
                    "modelUsage": {
                        "grok-4.7": {
                            "inputTokens": 288253,
                            "outputTokens": 3665,
                            "cachedReadTokens": 223744,
                            "cacheCreationTokens": 0,
                            "reasoningTokens": 2457,
                            "totalTokens": 291918,
                            "modelCalls": 6
                        }
                    }
                },
                {
                    "turnNumber": 2,
                    "endedAt": "2026-12-04T13:32:20.026Z",
                    "turnId": "turn-2",
                    "inputTokens": 135989,
                    "outputTokens": 1604,
                    "cachedReadTokens": 134272,
                    "cacheCreationTokens": 0,
                    "reasoningTokens": 1370,
                    "totalTokens": 137593,
                    "modelCalls": 2,
                    "turnCount": 1,
                    "primaryModelId": "grok-4.7"
                }
            ]
        }"#;
        let meta = r#"{"workspacePaths":["/tmp/agent-project"],"updatedAtMs":1796391140026}"#;
        let (_temp, path) = write_agent_host_fixture(
            "128d6723-a0d4-45cf-9a43-a9c2585ed99e",
            usage,
            Some(meta),
            Some("grok-4.7\n"),
        );

        let messages = parse_grok_file(&path);
        assert_eq!(messages.len(), 2);

        assert_eq!(messages[0].client, CLIENT_ID);
        assert_eq!(messages[0].provider_id, PROVIDER_ID);
        assert_eq!(
            messages[0].session_id,
            "128d6723-a0d4-45cf-9a43-a9c2585ed99e"
        );
        assert_eq!(messages[0].model_id, "grok-4.7");
        assert_eq!(messages[0].tokens.input, 288253 - 223744);
        assert_eq!(messages[0].tokens.cache_read, 223744);
        assert_eq!(messages[0].tokens.output, 3665 - 2457);
        assert_eq!(messages[0].tokens.reasoning, 2457);
        assert_eq!(messages[0].tokens.total(), 291918);
        assert_eq!(messages[0].message_count, 1);
        assert!(messages[0].is_turn_start);
        assert_eq!(
            messages[0].workspace_key.as_deref(),
            Some("/tmp/agent-project")
        );
        assert_eq!(
            messages[0].workspace_label.as_deref(),
            Some("agent-project")
        );

        assert_eq!(messages[1].tokens.input, 135989 - 134272);
        assert_eq!(messages[1].tokens.cache_read, 134272);
        assert_eq!(messages[1].tokens.output, 1604 - 1370);
        assert_eq!(messages[1].tokens.reasoning, 1370);
        assert_eq!(messages[1].tokens.total(), 137593);
        assert_eq!(messages[1].message_count, 1);
        assert!(messages[1].is_turn_start);
        assert_eq!(
            messages.iter().map(|m| m.tokens.total()).sum::<i64>(),
            429511
        );
    }

    #[test]
    fn parses_agent_host_usage_multi_model_turn_and_snake_case_keys() {
        let usage = r#"{
            "session_id": "sess-multi",
            "updated_at": "2026-12-04T13:10:00Z",
            "turns": [
                {
                    "turn_id": "t1",
                    "ended_at": "2026-12-04T13:10:00Z",
                    "input_tokens": 300,
                    "output_tokens": 60,
                    "cached_read_tokens": 100,
                    "reasoning_tokens": 15,
                    "total_tokens": 360,
                    "model_calls": 3,
                    "model_usage": {
                        "grok-4.7": {
                            "input_tokens": 200,
                            "output_tokens": 40,
                            "cached_read_tokens": 80,
                            "reasoning_tokens": 10,
                            "total_tokens": 240,
                            "model_calls": 2
                        },
                        "grok-4.8": {
                            "input_tokens": 100,
                            "output_tokens": 20,
                            "cached_read_tokens": 20,
                            "reasoning_tokens": 5,
                            "total_tokens": 120,
                            "model_calls": 1
                        }
                    }
                }
            ]
        }"#;
        let meta = r#"{"workspace_path":"/tmp/snake-proj"}"#;
        let (_temp, path) = write_agent_host_fixture("sess-multi", usage, Some(meta), None);

        let messages = parse_grok_agent_host_usage_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].model_id, "grok-4.7");
        assert_eq!(messages[0].tokens.input, 120);
        assert_eq!(messages[0].tokens.cache_read, 80);
        assert_eq!(messages[0].tokens.output, 30);
        assert_eq!(messages[0].tokens.reasoning, 10);
        assert_eq!(messages[0].message_count, 1);
        assert!(messages[0].is_turn_start);
        assert_eq!(
            messages[0].workspace_key.as_deref(),
            Some("/tmp/snake-proj")
        );

        assert_eq!(messages[1].model_id, "grok-4.8");
        assert_eq!(messages[1].tokens.input, 80);
        assert_eq!(messages[1].tokens.cache_read, 20);
        assert_eq!(messages[1].tokens.output, 15);
        assert_eq!(messages[1].tokens.reasoning, 5);
        assert_eq!(messages[1].message_count, 0);
        assert!(!messages[1].is_turn_start);
    }

    #[test]
    fn parses_agent_host_usage_session_fallback_and_gap_reconciliation() {
        // turns: [] -> session-level rollup using grok-session-model fallback.
        let empty_turns = r#"{
            "sessionId": "sess-rollup",
            "updatedAt": "2026-12-04T13:05:00Z",
            "session": {
                "inputTokens": 500,
                "outputTokens": 50,
                "cachedReadTokens": 100,
                "reasoningTokens": 10,
                "totalTokens": 550,
                "modelCalls": 3,
                "turnCount": 2
            },
            "turns": []
        }"#;
        let (_t1, path1) =
            write_agent_host_fixture("sess-rollup", empty_turns, None, Some("grok-4.7\n"));
        let rollup_msgs = parse_grok_agent_host_usage_file(&path1);
        assert_eq!(rollup_msgs.len(), 1);
        assert_eq!(rollup_msgs[0].model_id, "grok-4.7");
        assert_eq!(rollup_msgs[0].tokens.input, 400);
        assert_eq!(rollup_msgs[0].tokens.cache_read, 100);
        assert_eq!(rollup_msgs[0].tokens.output, 40);
        assert_eq!(rollup_msgs[0].tokens.reasoning, 10);
        assert_eq!(rollup_msgs[0].message_count, 2);
        assert!(rollup_msgs[0]
            .dedup_key
            .as_deref()
            .is_some_and(|k| k.contains(":session:grok-4.7")));

        // Session total exceeds listed turns -> emits a session-gap remainder row.
        let with_gap = r#"{
            "sessionId": "sess-gap",
            "updatedAt": "2026-12-04T13:10:00Z",
            "session": {
                "inputTokens": 300,
                "outputTokens": 30,
                "cachedReadTokens": 60,
                "reasoningTokens": 6,
                "totalTokens": 330,
                "modelCalls": 3,
                "turnCount": 2,
                "primaryModelId": "grok-4.7"
            },
            "turns": [
                {
                    "turnNumber": 1,
                    "endedAt": "2026-12-04T13:05:00Z",
                    "turnId": "t1",
                    "inputTokens": 100,
                    "outputTokens": 10,
                    "cachedReadTokens": 20,
                    "reasoningTokens": 2,
                    "totalTokens": 110,
                    "modelCalls": 1,
                    "primaryModelId": "grok-4.7"
                }
            ]
        }"#;
        let (_t2, path2) = write_agent_host_fixture("sess-gap", with_gap, None, None);
        let gap_msgs = parse_grok_agent_host_usage_file(&path2);
        assert_eq!(gap_msgs.len(), 2);
        assert_eq!(gap_msgs[0].tokens.total(), 110);
        assert_eq!(gap_msgs[1].tokens.input, 160);
        assert_eq!(gap_msgs[1].tokens.cache_read, 40);
        assert_eq!(gap_msgs[1].tokens.output, 16);
        assert_eq!(gap_msgs[1].tokens.reasoning, 4);
        assert_eq!(gap_msgs[1].tokens.total(), 220);
        assert_eq!(gap_msgs[1].message_count, 1);
        assert!(gap_msgs[1]
            .dedup_key
            .as_deref()
            .is_some_and(|k| k.ends_with(":session-gap")));
    }

    #[test]
    fn parse_grok_file_ignores_unrelated_malformed_or_missing_usage_json() {
        let temp = tempfile::TempDir::new().unwrap();
        let unrelated = temp.path().join("usage.json");
        std::fs::write(&unrelated, r#"{"requests":10,"limit":100}"#).unwrap();
        assert!(parse_grok_file(&unrelated).is_empty());

        std::fs::write(&unrelated, b"{not json").unwrap();
        assert!(parse_grok_file(&unrelated).is_empty());

        let missing = temp.path().join("missing/usage.json");
        assert!(parse_grok_file(&missing).is_empty());
    }

    #[test]
    fn parse_grok_agent_host_usage_skips_legacy_companion_beside_updates_jsonl() {
        let (_temp, usage_path) = write_agent_host_fixture(
            "sess-legacy",
            r#"{"sessionId":"sess-legacy","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"primaryModelId":"grok-4.6-build"},"turns":[]}"#,
            None,
            None,
        );
        std::fs::write(usage_path.parent().unwrap().join("updates.jsonl"), "{}\n").unwrap();
        assert!(parse_grok_agent_host_usage_file(&usage_path).is_empty());
    }

    #[test]
    fn unified_log_enriches_workspace_and_model_from_agent_host_meta() {
        let temp = tempfile::TempDir::new().unwrap();
        let logs_dir = temp.path().join(".grok/logs");
        let ah_dir = temp.path().join(".grok/agent-host/sessions/sess-ah");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::create_dir_all(&ah_dir).unwrap();
        std::fs::write(
            ah_dir.join("meta.json"),
            r#"{"workspacePaths":["/tmp/agent-host-proj"]}"#,
        )
        .unwrap();
        std::fs::write(ah_dir.join("grok-session-model"), "grok-4.7\n").unwrap();

        let unified_path = logs_dir.join("unified.jsonl");
        std::fs::write(
            &unified_path,
            r#"{"ts":"2026-12-04T13:00:00Z","pid":11,"sid":"sess-ah","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":20,"completion_tokens":15,"reasoning_tokens":5}}"#,
        )
        .unwrap();

        let messages = parse_grok_unified_log_file(&unified_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "grok-4.7");
        assert_eq!(
            messages[0].workspace_key.as_deref(),
            Some("/tmp/agent-host-proj")
        );
        assert_eq!(
            messages[0].workspace_label.as_deref(),
            Some("agent-host-proj")
        );
    }

    fn write_legacy_fixture_for_session(
        session_id: &str,
        updates_jsonl: &str,
    ) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let session_dir = temp
            .path()
            .join(".grok")
            .join("sessions")
            .join("%2Ftmp%2Fproject")
            .join(session_id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let updates_path = session_dir.join("updates.jsonl");
        std::fs::write(&updates_path, updates_jsonl).unwrap();
        (temp, updates_path)
    }

    fn three_source_permutations(
        legacy: &[UnifiedMessage],
        agent_host: &[UnifiedMessage],
        unified: &[UnifiedMessage],
    ) -> Vec<Vec<UnifiedMessage>> {
        let sources = [legacy, agent_host, unified];
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        orders
            .into_iter()
            .map(|order| {
                let mut combined = Vec::new();
                for idx in order {
                    combined.extend(sources[idx].iter().cloned());
                }
                combined
            })
            .collect()
    }

    #[test]
    fn selector_deduplicates_three_sources_single_call_with_differing_timestamps() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "three-source-single",
            r#"{"sessionId":"three-source-single","updatedAt":"2026-12-04T13:00:01.250Z","session":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:01.250Z","turnId":"t1","inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(
            r#"{"ts":"2026-12-04T13:00:00.000Z","pid":9,"sid":"three-source-single","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":40460,"cached_prompt_tokens":16256,"completion_tokens":1777,"reasoning_tokens":1252}}"#,
        );
        let (_temp_leg_after, updates_after_path) = write_legacy_fixture_for_session(
            "three-source-single",
            r#"{"method":"session/update","params":{"sessionId":"three-source-single","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1}},"_meta":{"agentTimestampMs":1796389202500,"modelId":"grok-4.7"}}}"#,
        );
        let (_temp_leg_before, updates_before_path) = write_legacy_fixture_for_session(
            "three-source-single",
            r#"{"method":"session/update","params":{"sessionId":"three-source-single","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":40460,"outputTokens":1777,"cachedReadTokens":16256,"reasoningTokens":1252,"totalTokens":42237,"modelCalls":1}},"_meta":{"agentTimestampMs":1796389200800,"modelId":"grok-4.7"}}}"#,
        );

        let expected_tokens = TokenBreakdown {
            input: 24_204,
            output: 525,
            cache_read: 16_256,
            cache_write: 0,
            reasoning: 1_252,
        };

        let ah_msgs = parse_grok_file(&usage_path);
        let unified_msgs = parse_grok_file(&unified_path);

        for updates_path in [&updates_after_path, &updates_before_path] {
            let legacy_msgs = parse_grok_file(updates_path);

            for perm in three_source_permutations(&legacy_msgs, &ah_msgs, &unified_msgs) {
                let selected = prefer_unified_log_messages(perm);
                assert_eq!(selected.len(), 1);
                assert!(is_unified_log_message(&selected[0]));
                assert_eq!(selected[0].model_id, "grok-4.7");
                assert_eq!(selected[0].tokens, expected_tokens);
                assert_eq!(selected[0].message_count, 1);
            }

            let mut without_unified = legacy_msgs;
            without_unified.extend(ah_msgs.clone());
            let selected_ah = prefer_unified_log_messages(without_unified);
            assert_eq!(selected_ah.len(), 1);
            assert!(is_agent_host_usage_message(&selected_ah[0]));
            assert_eq!(selected_ah[0].tokens, expected_tokens);
            assert_eq!(selected_ah[0].message_count, 1);
        }
    }

    #[test]
    fn selector_deduplicates_multi_call_turn_and_keeps_agent_host_remainder() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "multi-call-partial",
            r#"{"sessionId":"multi-call-partial","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":950,"outputTokens":100,"cachedReadTokens":150,"reasoningTokens":20,"totalTokens":1050,"modelCalls":4,"primaryModelId":"grok-4.7"},"turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:05Z","turnId":"t-covered","inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2,"primaryModelId":"grok-4.7"},{"turnNumber":2,"endedAt":"2026-12-04T13:05:00Z","turnId":"t-remainder","inputTokens":600,"outputTokens":60,"cachedReadTokens":100,"reasoningTokens":10,"totalTokens":660,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_legacy, updates_path) = write_legacy_fixture_for_session(
            "multi-call-partial",
            r#"{"method":"session/update","params":{"sessionId":"multi-call-partial","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":350,"outputTokens":40,"cachedReadTokens":50,"reasoningTokens":10,"totalTokens":390,"modelCalls":2}},"_meta":{"agentTimestampMs":1796389208000,"modelId":"grok-4.7"}}}"#,
        );
        // Partial unified log: covers only Turn 1 (2 calls), leaving Turn 2 only in agent-host.
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:00:01Z","pid":11,"sid":"multi-call-partial","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":120,"cached_prompt_tokens":20,"completion_tokens":14,"reasoning_tokens":4}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:00:03Z","pid":11,"sid":"multi-call-partial","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":230,"cached_prompt_tokens":30,"completion_tokens":26,"reasoning_tokens":6}}"#,
        ));

        let legacy_msgs = parse_grok_file(&updates_path);
        let ah_msgs = parse_grok_file(&usage_path);
        let unified_msgs = parse_grok_file(&unified_path);

        for call in &unified_msgs {
            for partial in
                three_source_permutations(&legacy_msgs, &ah_msgs, std::slice::from_ref(call))
            {
                let result = prefer_unified_log_messages(partial);
                assert_eq!(result.iter().map(|m| m.tokens.total()).sum::<i64>(), 1050);
                assert_eq!(result.iter().map(|m| m.message_count).sum::<i32>(), 2);
            }
        }
        let mut earlier = unified_msgs[0].clone();
        earlier.timestamp -= 120_000;
        let mut partial = ah_msgs.clone();
        partial.extend([earlier, unified_msgs[0].clone()]);
        let result = prefer_unified_log_messages(partial);
        assert_eq!(result.iter().map(|m| m.tokens.total()).sum::<i64>(), 1184);

        for perm in three_source_permutations(&legacy_msgs, &ah_msgs, &unified_msgs) {
            let selected = prefer_unified_log_messages(perm);
            assert_eq!(selected.len(), 3);
            assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 1050);
            assert_eq!(selected.iter().map(|m| m.message_count).sum::<i32>(), 2);
            let remainder = selected
                .iter()
                .find(|m| is_agent_host_usage_message(m))
                .expect("uncovered agent-host turn kept");
            assert_eq!(remainder.tokens.total(), 660);
            assert_eq!(remainder.message_count, 1);
            assert!(selected
                .iter()
                .filter(|m| is_unified_log_message(m))
                .all(|m| m.model_id == "grok-4.7"));
        }
    }

    #[test]
    fn selector_gives_covering_unified_rows_the_model_of_a_single_model_agent_host_turn() {
        // Multi-model session where unified log could not attribute models.
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-switch",
            r#"{"sessionId":"sess-switch","updatedAt":"2026-12-04T13:05:00Z","turns":[{"turnNumber":1,"endedAt":"2026-12-04T13:00:05Z","turnId":"t1","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},{"turnNumber":2,"endedAt":"2026-12-04T13:02:05Z","turnId":"t2","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1,"primaryModelId":"grok-4.8"}]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:00:01Z","pid":11,"sid":"sess-switch","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:02:01Z","pid":11,"sid":"sess-switch","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":200,"completion_tokens":20}}"#,
        ));

        let mut combined = parse_grok_file(&usage_path);
        combined.extend(parse_grok_file(&unified_path));
        let selected = prefer_unified_log_messages(combined);
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().all(is_unified_log_message));
        let first = selected.iter().find(|m| m.tokens.total() == 110).unwrap();
        let second = selected.iter().find(|m| m.tokens.total() == 220).unwrap();
        assert_eq!(first.model_id, "grok-4.7");
        assert_eq!(second.model_id, "grok-4.8");

        // A current-model sidecar is weaker evidence than a historical turn.
        let dir = _temp_u.path().join(".grok/agent-host/sessions/sess-switch");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(usage_path, dir.join("usage.json")).unwrap();
        std::fs::write(dir.join("grok-session-model"), "grok-4.8").unwrap();
        let mut mirrored = parse_grok_file(&unified_path);
        assert!(mirrored.iter().all(|m| m.model_id == "grok-4.8"));
        let mut explicit = selected[0].clone();
        explicit.model_id = "grok-explicit".into();
        for pair in [
            vec![mirrored[0].clone(), explicit.clone()],
            vec![explicit, mirrored[0].clone()],
        ] {
            let deduped = deduplicate_grok_messages(pair);
            assert_eq!(deduped.len(), 1);
            assert_eq!(deduped[0].model_id, "grok-explicit");
        }
        mirrored.extend(parse_grok_file(&dir.join("usage.json")));
        let selected = prefer_unified_log_messages(mirrored);
        assert_eq!(selected[0].model_id, "grok-4.7");
        assert_eq!(selected[1].model_id, "grok-4.8");
    }

    #[test]
    fn selector_deduplicates_multi_model_agent_host_turn_against_unified() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-mm",
            r#"{"sessionId":"sess-mm","updatedAt":"2026-12-04T13:00:10Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T13:00:10Z","inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1},"grok-4.8":{"inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1}}}]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:00:01Z","pid":11,"sid":"sess-mm","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:00:05Z","pid":11,"sid":"sess-mm","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":200,"completion_tokens":20}}"#,
        ));

        let mut combined = parse_grok_file(&usage_path);
        combined.extend(parse_grok_file(&unified_path));
        let selected = prefer_unified_log_messages(combined);
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().all(is_unified_log_message));
        assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 330);
        assert_eq!(
            selected
                .iter()
                .find(|m| m.tokens.total() == 110)
                .unwrap()
                .model_id,
            "grok-4.7"
        );
        assert_eq!(
            selected
                .iter()
                .find(|m| m.tokens.total() == 220)
                .unwrap()
                .model_id,
            "grok-4.8"
        );

        // The same total with no unique per-call pairing must retain the
        // original model buckets, not split them by log order.
        let mut calls = parse_grok_file(&unified_path);
        calls[0].tokens.input += 50;
        calls[1].tokens.input -= 50;
        calls.extend(parse_grok_file(&usage_path));
        let retained = prefer_unified_log_messages(calls);
        assert_eq!(retained.len(), 2);
        assert!(retained.iter().all(is_agent_host_usage_message));
        assert_eq!(retained.iter().map(|m| m.tokens.total()).sum::<i64>(), 330);
    }

    #[test]
    fn selector_started_only_turn_claims_earliest_unified_turn_after_started_at() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-started",
            r#"{"sessionId":"sess-started","turns":[{"turnId":"t-live","startedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:00:00Z","pid":11,"sid":"sess-started","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:05:02Z","pid":11,"sid":"sess-started","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
        ));

        let mut combined = parse_grok_file(&usage_path);
        combined.extend(parse_grok_file(&unified_path));
        let selected = prefer_unified_log_messages(combined);
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().all(is_unified_log_message));
    }

    #[test]
    fn selector_single_call_fallback_only_claims_clipped_rows_not_multi_call_subcalls() {
        // Unified has a complete 2-call turn where call 1 happens to match a separate
        // single-call AH turn's tokens and timestamp: Pass 1b must NOT steal call 1.
        let mut u1 = test_message("sess-clip", "grok-unified:sess-clip:1");
        u1.timestamp = 1_700_000_000_000;
        u1.is_turn_start = true;
        u1.message_count = 1;
        u1.tokens.input = 100;

        let mut u2 = test_message("sess-clip", "grok-unified:sess-clip:2");
        u2.timestamp = 1_700_000_001_000;
        u2.is_turn_start = false;
        u2.message_count = 0;
        u2.tokens.input = 200;

        let mut ah = test_message(
            "sess-clip",
            "grok-agent-host:sess-clip:ah;c=1:turn:id:t-other:grok-build",
        );
        ah.timestamp = 1_700_000_000_000;
        ah.tokens.input = 100;

        let selected = prefer_unified_log_messages(vec![u1, u2, ah]);
        assert_eq!(selected.len(), 3);
        assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 400);

        // Now a clipped mid-turn unified row (is_turn_start = false before any turn start):
        let mut clipped = test_message("sess-clip2", "grok-unified:sess-clip2:clipped");
        clipped.timestamp = 1_700_000_000_000;
        clipped.is_turn_start = false;
        clipped.message_count = 0;
        clipped.tokens.input = 100;

        let mut ah_clip = test_message(
            "sess-clip2",
            "grok-agent-host:sess-clip2:ah;c=1:turn:id:t1:grok-build",
        );
        ah_clip.timestamp = 1_700_000_000_000;
        ah_clip.tokens.input = 100;

        let selected_clip = prefer_unified_log_messages(vec![clipped, ah_clip]);
        assert_eq!(selected_clip.len(), 1);
        assert!(is_unified_log_message(&selected_clip[0]));
    }

    #[test]
    fn selector_keeps_only_the_uncovered_remainder_of_session_rollups_against_unified() {
        // Session rollup (turns: []) covers Turn 1 (110 tokens) + Turn 2 (220 tokens) = 330.
        // Unified log only has Turn 1 (110 tokens). Keep unified Turn 1 + shrunken rollup (220).
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-rollup-u",
            r#"{"sessionId":"sess-rollup-u","updatedAt":"2026-12-04T13:10:00Z","session":{"inputTokens":300,"outputTokens":30,"cachedReadTokens":60,"reasoningTokens":6,"totalTokens":330,"modelCalls":3,"turnCount":2,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(
            r#"{"ts":"2026-12-04T13:05:00Z","pid":11,"sid":"sess-rollup-u","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"cached_prompt_tokens":20,"completion_tokens":10,"reasoning_tokens":2}}"#,
        );

        let mut combined = parse_grok_file(&usage_path);
        combined.extend(parse_grok_file(&unified_path));
        let selected = prefer_unified_log_messages(combined);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 330);
        assert_eq!(selected.iter().map(|m| m.message_count).sum::<i32>(), 2);
        let ah_rem = selected
            .iter()
            .find(|m| is_agent_host_usage_message(m))
            .unwrap();
        assert_eq!(ah_rem.tokens.input, 160);
        assert_eq!(ah_rem.tokens.cache_read, 40);
        assert_eq!(ah_rem.tokens.output, 16);
        assert_eq!(ah_rem.tokens.reasoning, 4);
        assert_eq!(ah_rem.message_count, 1);

        // Bounded rollup at updatedAt 13:02 must NOT absorb a later unified turn at 13:05.
        let (_temp_ah_old, old_usage_path) = write_agent_host_fixture(
            "sess-rollup-cutoff",
            r#"{"sessionId":"sess-rollup-cutoff","updatedAt":"2026-12-04T13:02:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"turnCount":1,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_temp_u_late, late_unified_path) = write_unified_fixture(
            r#"{"ts":"2026-12-04T13:05:00Z","pid":11,"sid":"sess-rollup-cutoff","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
        );
        let mut cutoff_combined = parse_grok_file(&old_usage_path);
        cutoff_combined.extend(parse_grok_file(&late_unified_path));
        let selected_cutoff = prefer_unified_log_messages(cutoff_combined);
        assert_eq!(selected_cutoff.len(), 2);
        assert_eq!(
            selected_cutoff
                .iter()
                .map(|m| m.tokens.total())
                .sum::<i64>(),
            220
        );
    }

    #[test]
    fn selector_keeps_only_the_uncovered_remainder_of_session_rollups_against_legacy() {
        // Exact match of 2 legacy turns drops coarse AH rollup and keeps per-turn legacy rows.
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-rollup-leg",
            r#"{"sessionId":"sess-rollup-leg","updatedAt":"2026-12-04T13:10:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"turnCount":2,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        let (_temp_leg, updates_path) = write_legacy_fixture_for_session(
            "sess-rollup-leg",
            concat!(
                r#"{"method":"session/update","params":{"sessionId":"sess-rollup-leg","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110}},"_meta":{"agentTimestampMs":1796389500000,"modelId":"grok-4.7"}}}"#,
                "\n",
                r#"{"method":"session/update","params":{"sessionId":"sess-rollup-leg","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":200,"outputTokens":20,"totalTokens":220}},"_meta":{"agentTimestampMs":1796389600000,"modelId":"grok-4.7"}}}"#,
            ),
        );
        let mut exact_combined = parse_grok_file(&usage_path);
        exact_combined.extend(parse_grok_file(&updates_path));
        let exact_selected = prefer_unified_log_messages(exact_combined);
        assert_eq!(exact_selected.len(), 2);
        assert!(exact_selected.iter().all(is_legacy_usage_message));
        assert_eq!(
            exact_selected.iter().map(|m| m.tokens.total()).sum::<i64>(),
            330
        );

        // Partial legacy coverage shrinks AH rollup to uncovered remainder (220).
        let (_temp_leg_part, part_updates_path) = write_legacy_fixture_for_session(
            "sess-rollup-leg",
            r#"{"method":"session/update","params":{"sessionId":"sess-rollup-leg","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110}},"_meta":{"agentTimestampMs":1796389500000,"modelId":"grok-4.7"}}}"#,
        );
        let mut part_combined = parse_grok_file(&usage_path);
        part_combined.extend(parse_grok_file(&part_updates_path));
        let part_selected = prefer_unified_log_messages(part_combined);
        assert_eq!(part_selected.len(), 2);
        assert_eq!(
            part_selected.iter().map(|m| m.tokens.total()).sum::<i64>(),
            330
        );
        assert_eq!(
            part_selected.iter().map(|m| m.message_count).sum::<i32>(),
            2
        );
        let rem = part_selected
            .iter()
            .find(|m| is_agent_host_usage_message(m))
            .unwrap();
        assert_eq!(rem.tokens.total(), 220);
        assert_eq!(rem.message_count, 1);
    }

    #[test]
    fn selector_partial_migration_across_all_three_sources_loses_nothing_and_never_double_counts() {
        // Turn 1 (13:00:00): legacy + agent-host (before unified logging started)
        // Turn 2 (13:05:00): unified (2 calls) + legacy + agent-host
        // Turn 3 (13:10:00): agent-host only (after unified stopped emitting inference_done)
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-migrate",
            r#"{"sessionId":"sess-migrate","updatedAt":"2026-12-04T13:10:05Z","turns":[
                {"turnNumber":1,"endedAt":"2026-12-04T13:00:05Z","turnId":"t1","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},
                {"turnNumber":2,"endedAt":"2026-12-04T13:05:05Z","turnId":"t2","inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"primaryModelId":"grok-4.7"},
                {"turnNumber":3,"endedAt":"2026-12-04T13:10:05Z","turnId":"t3","inputTokens":400,"outputTokens":40,"totalTokens":440,"modelCalls":2,"primaryModelId":"grok-4.7"}
            ]}"#,
            None,
            None,
        );
        let (_temp_leg, updates_path) = write_legacy_fixture_for_session(
            "sess-migrate",
            concat!(
                r#"{"method":"session/update","params":{"sessionId":"sess-migrate","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110}},"_meta":{"agentTimestampMs":1796389206000,"modelId":"grok-4.7"}}}"#,
                "\n",
                r#"{"method":"session/update","params":{"sessionId":"sess-migrate","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":300,"outputTokens":30,"totalTokens":330}},"_meta":{"agentTimestampMs":1796389506000,"modelId":"grok-4.7"}}}"#,
            ),
        );
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:05:01Z","pid":11,"sid":"sess-migrate","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":120,"completion_tokens":12}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:05:03Z","pid":11,"sid":"sess-migrate","msg":"shell.turn.inference_done","ctx":{"loop_index":2,"prompt_tokens":180,"completion_tokens":18}}"#,
        ));

        let legacy = parse_grok_file(&updates_path);
        let ah = parse_grok_file(&usage_path);
        let unified = parse_grok_file(&unified_path);

        for perm in three_source_permutations(&legacy, &ah, &unified) {
            let selected = prefer_unified_log_messages(perm);
            assert_eq!(selected.len(), 4); // Turn 1 (AH), Turn 2 (2 unified rows), Turn 3 (AH)
            assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 880);
            assert_eq!(selected.iter().map(|m| m.message_count).sum::<i32>(), 3);
            assert_eq!(
                selected
                    .iter()
                    .filter(|m| is_unified_log_message(m))
                    .count(),
                2
            );
            assert_eq!(
                selected
                    .iter()
                    .filter(|m| is_agent_host_usage_message(m))
                    .count(),
                2
            );
            assert_eq!(
                selected
                    .iter()
                    .filter(|m| is_legacy_usage_message(m))
                    .count(),
                0
            );
        }
    }

    #[test]
    fn selector_preserves_fork_span_rule_for_sessions_without_agent_host() {
        // Session A has ONLY legacy + unified (no agent-host); Session B has agent-host.
        // Session A must follow missuo/tokens#54 span selection identically: keep legacy
        // before unified_start, drop legacy at/after unified_start even if tokens differ.
        let mut a_old_legacy = test_message("sess-a", "grok:sess-a:usage:0:old");
        a_old_legacy.timestamp = 1_700_000_000_000;
        a_old_legacy.tokens.input = 50;

        let mut a_after_legacy = test_message("sess-a", "grok:sess-a:usage:1:after");
        a_after_legacy.timestamp = 1_700_000_010_000;
        a_after_legacy.tokens.input = 999; // differs from unified total, still dropped by span rule

        let mut a_unified = test_message("sess-a", "grok-unified:sess-a:1");
        a_unified.timestamp = 1_700_000_005_000;
        a_unified.tokens.input = 30;

        let mut b_ah = test_message(
            "sess-b",
            "grok-agent-host:sess-b:ah;c=1:turn:id:t1:grok-build",
        );
        b_ah.timestamp = 1_700_000_005_000;
        b_ah.tokens.input = 70;

        let selected =
            prefer_unified_log_messages(vec![a_old_legacy, a_after_legacy, a_unified, b_ah]);
        let sess_a: Vec<_> = selected
            .iter()
            .filter(|m| m.session_id == "sess-a")
            .collect();
        assert_eq!(sess_a.len(), 2);
        assert_eq!(sess_a.iter().map(|m| m.tokens.total()).sum::<i64>(), 80);
        assert!(sess_a
            .iter()
            .any(|m| m.dedup_key.as_deref() == Some("grok:sess-a:usage:0:old")));
        assert!(sess_a.iter().any(|m| is_unified_log_message(m)));

        let sess_b: Vec<_> = selected
            .iter()
            .filter(|m| m.session_id == "sess-b")
            .collect();
        assert_eq!(sess_b.len(), 1);
        assert_eq!(sess_b[0].tokens.total(), 70);
    }

    #[test]
    fn equal_snapshots_prefer_complete_metadata_in_either_order() {
        let usage = r#"{"sessionId":"mirror","updatedAt":"2026-12-04T13:02:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T13:00:00Z","inputTokens":42,"modelCalls":1}]}"#;
        let (_a, a) = write_agent_host_fixture("mirror", usage, None, None);
        let (_b, b) = write_agent_host_fixture(
            "mirror",
            usage,
            Some(r#"{"workspacePaths":["/tmp/project"]}"#),
            Some("grok-4.7"),
        );
        for files in [[&a, &b], [&b, &a]] {
            let selected =
                select_latest_agent_host_snapshots(files.map(|p| parse_grok_file(p)).into());
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].model_id, "grok-4.7");
            assert_eq!(selected[0].workspace_key.as_deref(), Some("/tmp/project"));
        }
    }

    #[test]
    fn select_latest_agent_host_snapshots_picks_newest_and_prefers_per_turn_on_tie() {
        let (_t1, old_path) = write_agent_host_fixture(
            "s-snap",
            r#"{"sessionId":"s-snap","updatedAt":"2026-12-04T13:02:00Z","session":{"inputTokens":40,"outputTokens":4,"totalTokens":44,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","startedAt":"2026-12-04T13:00:00Z","inputTokens":40,"outputTokens":4,"totalTokens":44,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_t2, live_path) = write_agent_host_fixture(
            "s-snap",
            r#"{"sessionId":"s-snap","updatedAt":"2026-12-04T13:05:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T13:05:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let selected = select_latest_agent_host_snapshots(vec![
            parse_grok_file(&old_path),
            parse_grok_file(&live_path),
        ]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].tokens.total(), 110);

        // Equal tokens & updatedAt: prefer per-turn breakdown over session-gap backup.
        let (_t3, gap_path) = write_agent_host_fixture(
            "s-tie",
            r#"{"sessionId":"s-tie","updatedAt":"2026-12-04T14:02:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T14:00:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let (_t4, turns_path) = write_agent_host_fixture(
            "s-tie",
            r#"{"sessionId":"s-tie","updatedAt":"2026-12-04T14:02:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":3,"primaryModelId":"grok-4.7"},"turns":[{"turnId":"t1","endedAt":"2026-12-04T14:00:00Z","inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"primaryModelId":"grok-4.7"},{"turnId":"t2","endedAt":"2026-12-04T14:02:00Z","inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":2,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let selected_tie = select_latest_agent_host_snapshots(vec![
            parse_grok_file(&gap_path),
            parse_grok_file(&turns_path),
        ]);
        assert_eq!(selected_tie.len(), 2);
        assert!(selected_tie.iter().all(|m| !is_agent_host_session_gap(m)));

        // Equal tokens & turn timestamp: newer explicit updatedAt wins (e.g. updated metadata).
        let (_t5, older_meta_path) = write_agent_host_fixture(
            "s-clock",
            r#"{"sessionId":"s-clock","updatedAt":"2026-12-04T15:01:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T15:00:00Z","inputTokens":100,"totalTokens":100,"modelCalls":1}]}"#,
            None,
            None,
        );
        let (_t6, newer_meta_path) = write_agent_host_fixture(
            "s-clock",
            r#"{"sessionId":"s-clock","updatedAt":"2026-12-04T15:02:00Z","turns":[{"turnId":"t1","endedAt":"2026-12-04T15:00:00Z","inputTokens":100,"totalTokens":100,"modelCalls":1,"primaryModelId":"grok-4.7"}]}"#,
            None,
            None,
        );
        let selected_clock = select_latest_agent_host_snapshots(vec![
            parse_grok_file(&older_meta_path),
            parse_grok_file(&newer_meta_path),
        ]);
        assert_eq!(selected_clock.len(), 1);
        assert_eq!(selected_clock[0].model_id, "grok-4.7");
    }

    #[test]
    fn deduplicate_grok_messages_merges_mirrored_copies_by_completeness() {
        let mut stale = test_message("s-m", "grok:s-m:usage:0:p1");
        stale.model_id = UNKNOWN_MODEL.to_string();
        stale.tokens.input = 100;
        stale.workspace_key = None;

        let mut rich = test_message("s-m", "grok:s-m:usage:0:p1");
        rich.model_id = "grok-4.7".to_string();
        rich.tokens.input = 200;
        rich.set_workspace(Some("/tmp/proj".to_string()), Some("proj".to_string()));

        let deduped = deduplicate_grok_messages(vec![stale.clone(), rich.clone()]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].tokens.input, 200);
        assert_eq!(deduped[0].model_id, "grok-4.7");
        assert_eq!(deduped[0].workspace_key.as_deref(), Some("/tmp/proj"));

        let deduped_rev = deduplicate_grok_messages(vec![rich, stale]);
        assert_eq!(deduped_rev.len(), 1);
        assert_eq!(deduped_rev[0].tokens.input, 200);
        assert_eq!(deduped_rev[0].model_id, "grok-4.7");
    }

    #[test]
    fn selector_pairs_legacy_records_with_same_model_agent_host_turns_first() {
        let mut ah_a = test_message(
            "sess-pair",
            "grok-agent-host:sess-pair:ah;c=1:turn:id:t1:grok-4.7",
        );
        ah_a.model_id = "grok-4.7".to_string();
        ah_a.timestamp = 1_700_000_000_000;
        ah_a.tokens.input = 100;

        let mut ah_b = test_message(
            "sess-pair",
            "grok-agent-host:sess-pair:ah;c=1:turn:id:t2:grok-4.8",
        );
        ah_b.model_id = "grok-4.8".to_string();
        ah_b.timestamp = 1_700_000_010_000;
        ah_b.tokens.input = 100;

        // Legacy record is closer in clock to ah_a, but carries grok-4.8 -> must match ah_b.
        let mut leg = test_message("sess-pair", "grok:sess-pair:usage:0:p1");
        leg.model_id = "grok-4.8".to_string();
        leg.timestamp = 1_700_000_001_000;
        leg.tokens.input = 100;

        let selected = prefer_unified_log_messages(vec![ah_a, ah_b, leg]);
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().all(is_agent_host_usage_message));
        assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 200);
    }

    #[test]
    fn selector_keeps_later_exact_legacy_turn_beside_earlier_snapshot_rollup() {
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-late-leg",
            r#"{"sessionId":"sess-late-leg","updatedAt":"2026-12-04T13:02:00Z","session":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1,"turnCount":1,"primaryModelId":"grok-4.7"},"turns":[]}"#,
            None,
            None,
        );
        // Legacy turn happened at 13:05:00 (after snapshot updatedAt 13:02:00).
        let (_temp_leg, updates_path) = write_legacy_fixture_for_session(
            "sess-late-leg",
            r#"{"method":"session/update","params":{"sessionId":"sess-late-leg","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":100,"outputTokens":10,"totalTokens":110}},"_meta":{"agentTimestampMs":1796389500000,"modelId":"grok-4.7"}}}"#,
        );

        let mut combined = parse_grok_file(&usage_path);
        combined.extend(parse_grok_file(&updates_path));
        let selected = prefer_unified_log_messages(combined);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 220);
    }

    #[test]
    fn selector_shrinks_multi_model_session_rollup_preserving_remaining_model() {
        // Multi-model session rollup (grok-4.7: 110 tokens, grok-4.8: 220 tokens).
        // Unified log covers grok-4.7 completely; grok-4.8 must remain with message_count >= 1.
        let (_temp_ah, usage_path) = write_agent_host_fixture(
            "sess-mm-rollup",
            r#"{"sessionId":"sess-mm-rollup","updatedAt":"2026-12-04T13:10:00Z","session":{"inputTokens":300,"outputTokens":30,"totalTokens":330,"modelCalls":2,"turnCount":2,"modelUsage":{"grok-4.7":{"inputTokens":100,"outputTokens":10,"totalTokens":110,"modelCalls":1},"grok-4.8":{"inputTokens":200,"outputTokens":20,"totalTokens":220,"modelCalls":1}}},"turns":[]}"#,
            None,
            None,
        );
        let (_temp_u, unified_path) = write_unified_fixture(concat!(
            r#"{"ts":"2026-12-04T13:04:00Z","pid":11,"sid":"sess-mm-rollup","msg":"model changed","ctx":{"model":"grok-4.7"}}"#,
            "\n",
            r#"{"ts":"2026-12-04T13:05:00Z","pid":11,"sid":"sess-mm-rollup","msg":"shell.turn.inference_done","ctx":{"loop_index":1,"prompt_tokens":100,"completion_tokens":10}}"#,
        ));

        let mut combined = parse_grok_file(&usage_path);
        combined.extend(parse_grok_file(&unified_path));
        let selected = prefer_unified_log_messages(combined);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected.iter().map(|m| m.tokens.total()).sum::<i64>(), 330);
        assert_eq!(selected.iter().map(|m| m.message_count).sum::<i32>(), 2);
        let rem = selected
            .iter()
            .find(|m| is_agent_host_usage_message(m))
            .unwrap();
        assert_eq!(rem.model_id, "grok-4.8");
        assert_eq!(rem.tokens.total(), 220);
        assert_eq!(rem.message_count, 1);
    }
}
