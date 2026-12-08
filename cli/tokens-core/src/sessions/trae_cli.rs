//! TRAE CLI session parser.
//!
//! TRAE CLI 2.0 ships as `traex` and reports itself as `traecli 0.2xx`. It is
//! a closed-source fork of codex-rs and writes Codex rollouts —
//! `session_meta` (with `originator: "codex-tui"` and
//! `model_provider: "trae"`), `turn_context`, `response_item`, `event_msg`
//! and `token_count` — one level further down than Codex does:
//!
//! - `${TRAE_HOME:-~/.trae}/cli/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`
//! - `${TRAE_HOME:-~/.trae}/cli/archived_sessions/` (`traex archive <id>`)
//! - `TRAECLI_HOME` relocates that `cli` directory on its own.
//!
//! The rollouts therefore go through the Codex parser and are relabelled onto
//! the `trae-cli` client, so they are neither counted as Codex usage nor mixed
//! with the account-level API dump the `trae` client reads.
//!
//! Newer TRAE CLI rollouts carry the transcript in `history_mutation` records
//! and their per-response usage in `token_usage_record.payload.usage` (same
//! shape as Codex's `last_token_usage`). Upstream Codex writes that record
//! beside a `token_count` event, so it is only read when the rollout has no
//! `token_count` event at all; otherwise the Codex parser's accounting stands
//! and nothing is counted twice.
//!
//! Legacy TRAE CLI (v1 / CoCo, written in Go on Eino) stores per-session
//! Jaeger span logs under `<os.UserCacheDir()>/coco/sessions/<uuid>/traces.jsonl`
//! (macOS `~/Library/Caches/coco/sessions/`, Linux
//! `${XDG_CACHE_HOME:-~/.cache}/coco/sessions/`, Windows
//! `%LOCALAPPDATA%\coco\sessions\`), alongside a sibling `session.json` with
//! `metadata.cwd`. Each streaming LLM request emits three nested spans that
//! repeat the same token counts (`model.call` → `model.real_call` →
//! `model.stream` → `model.stream.eino`), with `usage.reasoning_tokens`
//! populated on the leaf `model.stream.eino` span (and non-streaming requests
//! emitting a single leaf `model.generate` span). Keeping only leaf spans with
//! usage avoids 3x double-counting while preserving reasoning tokens and
//! falling back cleanly when a child span was not flushed.
//!
//! Sources: the TRAE CLI 2.0 store layout and both rollout dialects follow the
//! TraeX readers in kenn-io/agentsview (`internal/parser/traex.go`, `types.go`,
//! `testdata/traex/`) and vshulcz/deja-vu (`docs/registry/trae.md`), and
//! deepcoldy/botmux `src/services/traex-paths.ts` for `TRAE_HOME`.

use super::codex::{
    self, codex_message_is_human_turn, codex_workspace_from_cwd, CodexTokenUsage, CodexTotals,
    CODEX_DEFAULT_AGENT,
};
use super::utils::{file_modified_timestamp_ms, is_zst_path, session_id_from_path};
use super::UnifiedMessage;
use crate::TokenBreakdown;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub const TRAE_CLI_CLIENT_ID: &str = "trae-cli";

/// Added to the Codex parser version for the `trae-cli` cache identity. Bump
/// it when this wrapper (relabel, `token_usage_record` fallback, or legacy
/// CoCo `traces.jsonl` parsing) changes how byte-identical files parse.
pub const TRAE_CLI_PARSER_OFFSET: u32 = 1;

/// Agents-tab bucket for TRAE CLI threads, in place of the Codex names.
const TRAE_CLI_AGENT: &str = "TRAE CLI";
const TRAE_CLI_SUBAGENT: &str = "TRAE CLI Subagent";

/// Upper bound when walking `CHILD_OF` parent pointers in legacy Jaeger traces
/// so corrupt cyclic references terminate cleanly.
const COCO_MAX_ANCESTOR_DEPTH: usize = 64;

/// Same bound as the Codex parser puts on one decoded compressed rollout.
const MAX_ROLLOUT_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

pub fn parse_trae_cli_file(path: &Path) -> Vec<UnifiedMessage> {
    if is_coco_trace_path(path) {
        return parse_coco_traces(path);
    }
    let mut messages = codex::parse_codex_file(path);
    if messages.is_empty() {
        messages = parse_token_usage_records(path);
    }
    for message in &mut messages {
        relabel_codex_message(message);
    }
    messages
}

fn is_coco_trace_path(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some("traces.jsonl")
}

/// Move a Codex-parser message onto the `trae-cli` client: client id, the
/// Codex agent buckets ("Codex", "Codex Subagent", ...) and the `codex:`
/// dedup-key namespace.
fn relabel_codex_message(message: &mut UnifiedMessage) {
    message.client = TRAE_CLI_CLIENT_ID.to_string();
    if let Some(agent) = message.agent.as_mut() {
        if let Some(rest) = agent.strip_prefix(CODEX_DEFAULT_AGENT) {
            *agent = format!("{TRAE_CLI_AGENT}{rest}");
        }
    }
    if let Some(key) = message.dedup_key.as_mut() {
        if let Some(rest) = key.strip_prefix("codex:") {
            *key = format!("{TRAE_CLI_CLIENT_ID}:{rest}");
        }
    }
}

fn open_rollout(path: &Path) -> Option<Box<dyn BufRead>> {
    let file = std::fs::File::open(path).ok()?;
    if is_zst_path(path) {
        let decoder = zstd::stream::read::Decoder::new(file).ok()?;
        Some(Box::new(BufReader::new(
            decoder.take(MAX_ROLLOUT_ARCHIVE_BYTES),
        )))
    } else {
        Some(Box::new(BufReader::new(file)))
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// A user item in a `history_mutation` append that a person typed. TRAE CLI
/// also writes runtime injections under the user role; those open with a tag
/// such as `<environment_context>` and are excluded the way the Codex parser
/// excludes them from `user_message` events.
fn history_mutation_has_human_turn(payload: &Value) -> bool {
    let Some(items) = payload.get("items").and_then(Value::as_array) else {
        return false;
    };
    items.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("message")
            && item.get("role").and_then(Value::as_str) == Some("user")
            && item
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        codex_message_is_human_turn(block.get("text").and_then(Value::as_str))
                    })
                })
    })
}

/// Read the per-response `token_usage_record` rows of a rollout that has no
/// `token_count` event. Returns nothing as soon as a `token_count` event shows
/// up, because the Codex parser already accounted for that rollout.
fn parse_token_usage_records(path: &Path) -> Vec<UnifiedMessage> {
    let Some(reader) = open_rollout(path) else {
        return Vec::new();
    };
    let plain_path = if is_zst_path(path) {
        path.with_extension("")
    } else {
        path.to_path_buf()
    };
    let session_id = session_id_from_path(&plain_path);
    let fallback_timestamp = file_modified_timestamp_ms(path);

    let mut messages = Vec::new();
    let mut seen_responses: HashSet<String> = HashSet::new();
    let mut thread_id: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut workspace: (Option<String>, Option<String>) = (None, None);
    let mut pending_turn_start = false;

    for (line_index, line) in reader.lines().enumerate() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = entry.get("payload") else {
            continue;
        };
        match entry.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                // A forked or spawned thread replays ancestors' metadata after
                // its own; the first record names the file's thread.
                if thread_id.is_none() {
                    thread_id = str_field(payload, "id").map(str::to_string);
                    if let Some(value) = str_field(payload, "model_provider") {
                        provider = Some(value.to_string());
                    }
                    if let Some(cwd) = str_field(payload, "cwd") {
                        workspace = codex_workspace_from_cwd(cwd);
                    }
                }
            }
            Some("turn_context") => {
                if let Some(value) = str_field(payload, "model") {
                    model = Some(value.to_string());
                }
                if let Some(value) = str_field(payload, "model_provider") {
                    provider = Some(value.to_string());
                }
            }
            Some("event_msg") => match payload.get("type").and_then(Value::as_str) {
                Some("token_count") => return Vec::new(),
                Some("user_message")
                    if codex_message_is_human_turn(
                        payload.get("message").and_then(Value::as_str),
                    ) =>
                {
                    pending_turn_start = true;
                }
                _ => {}
            },
            Some("history_mutation") => {
                if history_mutation_has_human_turn(payload) {
                    pending_turn_start = true;
                }
            }
            Some("token_usage_record") => {
                if let (Some(owner), Some(record_thread)) =
                    (thread_id.as_deref(), str_field(payload, "thread_id"))
                {
                    if owner != record_thread {
                        continue;
                    }
                }
                let Some(usage) = payload
                    .get("usage")
                    .cloned()
                    .and_then(|usage| serde_json::from_value::<CodexTokenUsage>(usage).ok())
                else {
                    continue;
                };
                let response_id = str_field(payload, "response_id");
                if let Some(id) = response_id {
                    if !seen_responses.insert(id.to_string()) {
                        continue;
                    }
                }
                let tokens = CodexTotals::from_usage(&usage).into_tokens();
                if tokens.total() == 0 {
                    continue;
                }
                let timestamp = entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                    .map(|dt| dt.timestamp_millis())
                    .unwrap_or(fallback_timestamp);
                let mut message = UnifiedMessage::new_with_agent(
                    TRAE_CLI_CLIENT_ID,
                    model.clone().unwrap_or_else(|| "unknown".to_string()),
                    provider.clone().unwrap_or_else(|| "trae".to_string()),
                    session_id.clone(),
                    timestamp,
                    tokens,
                    0.0,
                    Some(TRAE_CLI_AGENT.to_string()),
                );
                let thread = thread_id.as_deref().unwrap_or(&session_id);
                message.dedup_key = Some(match response_id {
                    Some(id) => format!("{TRAE_CLI_CLIENT_ID}:response:{thread}:{id}"),
                    None => format!("{TRAE_CLI_CLIENT_ID}:usage:{thread}:{line_index}"),
                });
                message.workspace_key = workspace.0.clone();
                message.workspace_label = workspace.1.clone();
                message.is_turn_start = std::mem::take(&mut pending_turn_start);
                messages.push(message);
            }
            _ => {}
        }
    }
    messages
}

#[derive(Default)]
struct CocoTags {
    category: Option<String>,
    model_name: Option<String>,
    agent_name: Option<String>,
    parent_tool_call_id: Option<String>,
    session_id: Option<String>,
    request_id: Option<String>,
    usage_input: Option<i64>,
    usage_output: Option<i64>,
    usage_cache_read: Option<i64>,
    usage_cache_write: Option<i64>,
    usage_reasoning: Option<i64>,
}

impl CocoTags {
    fn is_relevant_key(key: &str) -> bool {
        matches!(
            key,
            "span.category"
                | "model.name"
                | "agent.name"
                | "parent_tool_call.id"
                | "session.id"
                | "request.id"
                | "usage.input_tokens"
                | "usage.output_tokens"
                | "usage.cache_read_tokens"
                | "usage.cache_write_tokens"
                | "usage.cache_creation_tokens"
                | "usage.reasoning_tokens"
        )
    }

    fn apply(&mut self, key: &str, value: &Value) {
        let non_empty_str = || {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let as_i64 = || {
            value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|u| i64::try_from(u).ok()))
                .or_else(|| value.as_f64().map(|f| f as i64))
                .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        };

        match key {
            "span.category" => self.category = non_empty_str(),
            "model.name" => self.model_name = non_empty_str(),
            "agent.name" => self.agent_name = non_empty_str(),
            "parent_tool_call.id" => self.parent_tool_call_id = non_empty_str(),
            "session.id" => self.session_id = non_empty_str(),
            "request.id" => self.request_id = non_empty_str(),
            "usage.input_tokens" => self.usage_input = as_i64(),
            "usage.output_tokens" => self.usage_output = as_i64(),
            "usage.cache_read_tokens" => self.usage_cache_read = as_i64(),
            "usage.cache_write_tokens" | "usage.cache_creation_tokens" => {
                if let Some(v) = as_i64() {
                    self.usage_cache_write = Some(self.usage_cache_write.unwrap_or(0).max(v));
                }
            }
            "usage.reasoning_tokens" => self.usage_reasoning = as_i64(),
            _ => {}
        }
    }

    fn to_tokens(&self) -> TokenBreakdown {
        // Legacy TRAE CLI (CoCo / Eino) uses OpenAI-style inclusive counts:
        // `usage.total_tokens == usage.input_tokens + usage.output_tokens`,
        // with `usage.cache_read_tokens` inside `usage.input_tokens` and
        // `usage.reasoning_tokens` inside `usage.output_tokens`.
        let raw_input = self.usage_input.unwrap_or(0).max(0);
        let raw_output = self.usage_output.unwrap_or(0).max(0);
        let clamped_cached = self.usage_cache_read.unwrap_or(0).max(0).min(raw_input);
        let clamped_reasoning = self.usage_reasoning.unwrap_or(0).max(0).min(raw_output);
        let cache_write = self.usage_cache_write.unwrap_or(0).max(0);
        TokenBreakdown {
            input: raw_input - clamped_cached,
            output: raw_output - clamped_reasoning,
            cache_read: clamped_cached,
            cache_write,
            reasoning: clamped_reasoning,
        }
    }
}

struct CocoTagEntry(Option<(String, Value)>);

impl<'de> Deserialize<'de> for CocoTagEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TagVisitor;

        impl<'de> Visitor<'de> for TagVisitor {
            type Value = CocoTagEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Jaeger tag object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut key: Option<String> = None;
                let mut relevant = true;
                let mut value: Option<Value> = None;

                while let Some(field) = map.next_key::<String>()? {
                    match field.as_str() {
                        "key" => {
                            let parsed: Option<String> = map.next_value()?;
                            relevant = parsed.as_deref().is_some_and(CocoTags::is_relevant_key);
                            if !relevant {
                                value = None;
                            }
                            key = parsed;
                        }
                        "value" => {
                            if relevant {
                                value = Some(map.next_value::<Value>()?);
                            } else {
                                // Skip large payload tags (such as `input.messages`)
                                // without allocating their contents.
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                match (key, value) {
                    (Some(k), Some(v)) if CocoTags::is_relevant_key(&k) => {
                        Ok(CocoTagEntry(Some((k, v))))
                    }
                    _ => Ok(CocoTagEntry(None)),
                }
            }
        }

        deserializer.deserialize_map(TagVisitor)
    }
}

fn deserialize_coco_tags<'de, D>(deserializer: D) -> Result<CocoTags, D::Error>
where
    D: Deserializer<'de>,
{
    struct TagsVisitor;

    impl<'de> Visitor<'de> for TagsVisitor {
        type Value = CocoTags;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence of Jaeger tags")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(CocoTags::default())
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(CocoTags::default())
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut tags = CocoTags::default();
            while let Some(entry) = seq.next_element::<CocoTagEntry>()? {
                if let Some((key, value)) = entry.0 {
                    tags.apply(&key, &value);
                }
            }
            Ok(tags)
        }
    }

    deserializer.deserialize_any(TagsVisitor)
}

#[derive(Deserialize)]
struct CocoReference {
    #[serde(rename = "refType", default)]
    ref_type: Option<String>,
    #[serde(rename = "spanID", default)]
    span_id: Option<String>,
}

#[derive(Deserialize)]
struct CocoSpanRaw {
    #[serde(rename = "traceID", default)]
    trace_id: Option<String>,
    #[serde(rename = "spanID", default)]
    span_id: Option<String>,
    #[serde(rename = "operationName", default)]
    operation_name: Option<String>,
    #[serde(default)]
    references: Option<Vec<CocoReference>>,
    #[serde(rename = "startTime", default)]
    start_time_us: Option<i64>,
    #[serde(default)]
    duration: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_coco_tags")]
    tags: CocoTags,
}

struct CocoSpan {
    line_index: usize,
    trace_id: Option<String>,
    span_id: Option<String>,
    parent_span_id: Option<String>,
    operation_name: Option<String>,
    start_time_us: Option<i64>,
    duration_us: Option<i64>,
    tags: CocoTags,
    tokens: TokenBreakdown,
}

#[derive(Default)]
struct CocoSessionMeta {
    id: Option<String>,
    cwd: Option<String>,
    model_name: Option<String>,
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn strip_retry_suffix(name: &str) -> &str {
    if let Some((prefix, suffix)) = name.rsplit_once(" #") {
        if !prefix.is_empty() && !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return prefix;
        }
    }
    name
}

fn read_coco_session_meta(trace_path: &Path) -> CocoSessionMeta {
    let Some(session_path) = trace_path.parent().map(|dir| dir.join("session.json")) else {
        return CocoSessionMeta::default();
    };
    let Ok(content) = std::fs::read_to_string(session_path) else {
        return CocoSessionMeta::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&content) else {
        return CocoSessionMeta::default();
    };
    let metadata = value.get("metadata");
    CocoSessionMeta {
        id: str_field(&value, "id").map(str::to_string),
        cwd: metadata
            .and_then(|meta| str_field(meta, "cwd"))
            .map(str::to_string),
        model_name: metadata
            .and_then(|meta| str_field(meta, "model_name"))
            .map(str::to_string),
    }
}

fn coco_session_id_from_path(path: &Path) -> String {
    if let Some(dir_name) = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("sessions"))
    {
        return dir_name.to_string();
    }
    session_id_from_path(path)
}

fn is_coco_user_prompt_span(span: &CocoSpan) -> bool {
    span.operation_name.as_deref() == Some("user.prompt")
        || span.tags.category.as_deref() == Some("user.prompt")
}

/// Parse a legacy TRAE CLI (v1 / CoCo) Jaeger `traces.jsonl` file.
///
/// Streaming LLM calls emit nested spans carrying identical usage totals
/// (`model.call` → `model.real_call` → `model.stream` → `model.stream.eino`),
/// with `usage.reasoning_tokens` recorded only on the leaf `model.stream.eino`
/// span; non-streaming calls emit a single leaf `model.generate` span. Keeping
/// only spans with non-zero usage that have no usage-bearing descendant counts
/// each LLM request once while preserving reasoning tokens and falling back to
/// an ancestor span if the leaf was not flushed.
fn parse_coco_traces(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let session_meta = read_coco_session_meta(path);
    let fallback_session_id = session_meta
        .id
        .clone()
        .unwrap_or_else(|| coco_session_id_from_path(path));
    let workspace = session_meta
        .cwd
        .as_deref()
        .map(codex_workspace_from_cwd)
        .unwrap_or((None, None));
    let fallback_timestamp = file_modified_timestamp_ms(path);

    let mut spans: Vec<CocoSpan> = Vec::new();
    for (line_index, line) in reader.lines().enumerate() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<CocoSpanRaw>(line) else {
            continue;
        };
        let parent_span_id = raw.references.as_ref().and_then(|refs| {
            refs.iter()
                .find(|r| r.ref_type.as_deref() == Some("CHILD_OF"))
                .and_then(|r| trim_non_empty(r.span_id.clone()))
        });
        let tokens = raw.tags.to_tokens();
        spans.push(CocoSpan {
            line_index,
            trace_id: trim_non_empty(raw.trace_id),
            span_id: trim_non_empty(raw.span_id),
            parent_span_id,
            operation_name: trim_non_empty(raw.operation_name),
            start_time_us: raw.start_time_us,
            duration_us: raw.duration,
            tags: raw.tags,
            tokens,
        });
    }

    if spans.is_empty() {
        return Vec::new();
    }

    let mut span_index_by_id: HashMap<&str, usize> = HashMap::with_capacity(spans.len());
    for (idx, span) in spans.iter().enumerate() {
        if let Some(span_id) = span.span_id.as_deref() {
            span_index_by_id
                .entry(span_id)
                .and_modify(|existing| {
                    if spans[*existing].tokens.total() == 0 && span.tokens.total() > 0 {
                        *existing = idx;
                    }
                })
                .or_insert(idx);
        }
    }

    // Mark every ancestor of a usage-bearing span so only leaf usage spans emit.
    let mut has_usage_descendant = vec![false; spans.len()];
    for (idx, span) in spans.iter().enumerate() {
        if span.tokens.total() == 0 {
            continue;
        }
        let mut cursor = span.parent_span_id.as_deref();
        let mut visited: Vec<usize> = Vec::with_capacity(8);
        visited.push(idx);
        while let Some(parent_id) = cursor {
            if visited.len() > COCO_MAX_ANCESTOR_DEPTH {
                break;
            }
            let Some(&parent_idx) = span_index_by_id.get(parent_id) else {
                break;
            };
            if visited.contains(&parent_idx) {
                break;
            }
            visited.push(parent_idx);
            has_usage_descendant[parent_idx] = true;
            cursor = spans[parent_idx].parent_span_id.as_deref();
        }
    }

    let mut leaf_indices: Vec<usize> = spans
        .iter()
        .enumerate()
        .filter_map(|(idx, span)| {
            (span.tokens.total() > 0 && !has_usage_descendant[idx]).then_some(idx)
        })
        .collect();

    // Jaeger flushes child spans before parents, so sort chronologically before
    // assigning `is_turn_start` on the first LLM call of each `user.prompt`.
    leaf_indices.sort_by_key(|&idx| {
        (
            spans[idx].start_time_us.unwrap_or(i64::MAX),
            spans[idx].line_index,
        )
    });

    let mut messages = Vec::with_capacity(leaf_indices.len());
    let mut seen_span_ids: HashSet<&str> = HashSet::new();
    let mut seen_turn_roots: HashSet<String> = HashSet::new();

    for idx in leaf_indices {
        let span = &spans[idx];
        if let Some(span_id) = span.span_id.as_deref() {
            if !seen_span_ids.insert(span_id) {
                continue;
            }
        }

        let mut session_id: Option<&str> = span.tags.session_id.as_deref();
        let mut agent_name: Option<&str> = span.tags.agent_name.as_deref();
        let mut has_parent_tool_call = span.tags.parent_tool_call_id.is_some();
        let mut request_id: Option<&str> = span.tags.request_id.as_deref();
        let mut turn_root_id: Option<String> = None;

        let mut cursor = span.parent_span_id.as_deref();
        let mut visited: Vec<usize> = Vec::with_capacity(8);
        visited.push(idx);
        while let Some(parent_id) = cursor {
            if visited.len() > COCO_MAX_ANCESTOR_DEPTH {
                break;
            }
            let Some(&parent_idx) = span_index_by_id.get(parent_id) else {
                break;
            };
            if visited.contains(&parent_idx) {
                break;
            }
            visited.push(parent_idx);
            let ancestor = &spans[parent_idx];
            if session_id.is_none() {
                session_id = ancestor.tags.session_id.as_deref();
            }
            if agent_name.is_none() {
                agent_name = ancestor.tags.agent_name.as_deref();
            }
            if ancestor.tags.parent_tool_call_id.is_some() {
                has_parent_tool_call = true;
            }
            if request_id.is_none() {
                request_id = ancestor.tags.request_id.as_deref();
            }
            if turn_root_id.is_none() && is_coco_user_prompt_span(ancestor) {
                turn_root_id = Some(
                    ancestor
                        .span_id
                        .clone()
                        .unwrap_or_else(|| format!("line:{}", ancestor.line_index)),
                );
            }
            cursor = ancestor.parent_span_id.as_deref();
        }

        let resolved_session = session_id.unwrap_or(&fallback_session_id);
        let model_id = span
            .tags
            .model_name
            .as_deref()
            .or_else(|| span.operation_name.as_deref().map(strip_retry_suffix))
            .or(session_meta.model_name.as_deref())
            .unwrap_or("unknown")
            .to_string();

        let is_subagent = has_parent_tool_call
            || agent_name.is_some_and(|name| {
                !name.eq_ignore_ascii_case("TraeCli") && !name.eq_ignore_ascii_case(TRAE_CLI_AGENT)
            });
        let agent = if is_subagent {
            TRAE_CLI_SUBAGENT
        } else {
            TRAE_CLI_AGENT
        };

        // Anchor at span start so `sessionize()` computes `end = timestamp + duration_ms`
        // without double-adding the duration.
        let (timestamp, duration_ms) = match span.start_time_us.filter(|&us| us > 0) {
            Some(start_us) => {
                let start_ms = start_us / 1_000;
                let dur_us = span.duration_us.unwrap_or(0).max(0);
                let dur_ms = (dur_us >= 1_000).then_some(dur_us / 1_000);
                (start_ms, dur_ms)
            }
            None => (fallback_timestamp, None),
        };

        let mut message = UnifiedMessage::new_with_agent(
            TRAE_CLI_CLIENT_ID,
            model_id,
            "trae",
            resolved_session,
            timestamp,
            span.tokens.clone(),
            0.0,
            Some(agent.to_string()),
        );
        message.duration_ms = duration_ms;
        message.workspace_key = workspace.0.clone();
        message.workspace_label = workspace.1.clone();
        message.is_turn_start = turn_root_id
            .map(|root| seen_turn_roots.insert(root))
            .unwrap_or(false);
        message.dedup_key = Some(match (span.span_id.as_deref(), span.trace_id.as_deref()) {
            (Some(sid), Some(tid)) => {
                format!("{TRAE_CLI_CLIENT_ID}:coco:{resolved_session}:{tid}:{sid}")
            }
            (Some(sid), None) => format!("{TRAE_CLI_CLIENT_ID}:coco:{resolved_session}:{sid}"),
            (None, _) => match request_id {
                Some(req_id) => {
                    format!("{TRAE_CLI_CLIENT_ID}:coco:{resolved_session}:req:{req_id}")
                }
                None => format!(
                    "{TRAE_CLI_CLIENT_ID}:coco:{resolved_session}:line:{}",
                    span.line_index
                ),
            },
        });
        messages.push(message);
    }

    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    // Records copied from the TRAE CLI 0.200.19 fixtures in kenn-io/agentsview
    // (`internal/parser/testdata/traex/`), trimmed to the fields that matter.
    const TOKEN_COUNT_ROLLOUT: &str = concat!(
        r#"{"timestamp":"2026-08-01T18:07:04.550Z","type":"session_meta","payload":{"id":"019fbcca-9fd4-7d20-83dc-0762b2f839b3","timestamp":"2026-08-01T18:07:03.636Z","cwd":"/home/user/code/api","originator":"codex-tui","cli_version":"0.200.19","model_provider":"trae","base_instructions":{"text":"You are TRAE CLI, a coding agent."}}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:04.560Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","started_at":1785561000000,"model_context_window":272000}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:04.570Z","type":"turn_context","payload":{"turn_id":"turn-1","cwd":"/home/user/code/api","current_date":"2026-08-01","timezone":"Asia/Shanghai","approval_policy":"on-request","sandbox_policy":{"mode":"workspace-write"},"model":"gpt-5-codex","model_provider":"trae"}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:04.580Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Explore the parser package."}]}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:04.590Z","type":"event_msg","payload":{"type":"user_message","message":"Explore the parser package.","images":null,"local_images":null,"text_elements":[]}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:14.100Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":4200,"cached_input_tokens":3600,"output_tokens":180,"reasoning_output_tokens":64,"total_tokens":4380},"total_token_usage":{"input_tokens":4200,"cached_input_tokens":3600,"output_tokens":180,"reasoning_output_tokens":64,"total_tokens":4380},"model_context_window":272000},"rate_limits":null,"context":{"used_tokens":4380}}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:15.010Z","type":"event_msg","payload":{"type":"agent_message","message":"The provider facade owns discovery and parsing.","phase":null}}"#,
        "\n",
        r#"{"timestamp":"2026-08-01T18:07:15.100Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":1785561015100,"duration_ms":10540}}"#,
        "\n",
    );

    const HISTORY_MUTATION_ROLLOUT: &str = concat!(
        r#"{"timestamp":"2026-09-01T10:00:00.000Z","type":"session_meta","payload":{"id":"019fcf70-1111-7000-8000-000000000001","timestamp":"2026-09-01T10:00:00.000Z","cwd":"/home/user/code/app","originator":"codex-tui","cli_version":"0.200.19","model_provider":"trae"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-01T10:00:01.000Z","type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5-codex","model_provider":"trae"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-01T10:00:02.000Z","type":"history_mutation","payload":{"operation":"append","items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Inspect the parser."}]},{"type":"reasoning","summary":[],"content":null,"encrypted_content":"REDACTED"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"I will inspect the parser."}]},{"type":"custom_tool_call","name":"exec","call_id":"call_read","input":"{\"cmd\":\"ls internal/parser\"}"},{"type":"trae_extra_info","extra_info":{"kind":"ui-only"}},{"type":"custom_tool_call_output","call_id":"call_read","output":[{"type":"input_text","text":"codex.go\ntraex.go\n"}]}]}}"#,
        "\n",
        r#"{"timestamp":"2026-09-01T10:00:03.000Z","type":"token_usage_record","payload":{"response_id":"resp_1","usage":{"input_tokens":100,"cached_input_tokens":40,"cache_creation_input_tokens":0,"output_tokens":12,"reasoning_output_tokens":2,"total_tokens":112}}}"#,
        "\n",
        r#"{"timestamp":"2026-09-01T10:00:04.000Z","type":"history_mutation","payload":{"operation":"append","items":[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"The parser files are codex.go and traex.go."}]}]}}"#,
        "\n",
    );

    fn write_rollout(dir: &TempDir, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        path
    }

    #[test]
    fn token_count_rollout_is_relabelled_onto_trae_cli() {
        let dir = TempDir::new().unwrap();
        let path = write_rollout(
            &dir,
            "rollout-2026-08-01T18-07-04-019fbcca-9fd4-7d20-83dc-0762b2f839b3.jsonl",
            TOKEN_COUNT_ROLLOUT,
        );

        let messages = parse_trae_cli_file(&path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client, "trae-cli");
        assert_eq!(message.model_id, "gpt-5-codex");
        assert_eq!(message.provider_id, "trae");
        // Codex accounting: cached input is inside `input_tokens`, reasoning
        // inside `output_tokens`.
        assert_eq!(message.tokens.input, 600);
        assert_eq!(message.tokens.cache_read, 3600);
        assert_eq!(message.tokens.output, 116);
        assert_eq!(message.tokens.reasoning, 64);
        assert_eq!(message.tokens.total(), 4380);
        assert_eq!(message.agent.as_deref(), Some("TRAE CLI"));
        assert!(message.is_turn_start);
        assert!(message
            .dedup_key
            .as_deref()
            .is_some_and(|key| key.starts_with("trae-cli:")));
    }

    #[test]
    fn history_mutation_rollout_counts_token_usage_records() {
        let dir = TempDir::new().unwrap();
        let path = write_rollout(
            &dir,
            "rollout-2026-09-01T10-00-00-019fcf70-1111-7000-8000-000000000001.jsonl",
            HISTORY_MUTATION_ROLLOUT,
        );

        let messages = parse_trae_cli_file(&path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client, "trae-cli");
        assert_eq!(message.model_id, "gpt-5-codex");
        assert_eq!(message.provider_id, "trae");
        assert_eq!(message.tokens.input, 60);
        assert_eq!(message.tokens.cache_read, 40);
        assert_eq!(message.tokens.output, 10);
        assert_eq!(message.tokens.reasoning, 2);
        assert_eq!(message.tokens.cache_write, 0);
        assert_eq!(
            message.timestamp,
            chrono::DateTime::parse_from_rfc3339("2026-09-01T10:00:03.000Z")
                .unwrap()
                .timestamp_millis()
        );
        assert_eq!(
            message.workspace_key.as_deref(),
            Some("/home/user/code/app")
        );
        assert!(message.is_turn_start);
        assert_eq!(
            message.dedup_key.as_deref(),
            Some("trae-cli:response:019fcf70-1111-7000-8000-000000000001:resp_1")
        );
    }

    #[test]
    fn repeated_token_usage_record_for_one_response_counts_once() {
        let dir = TempDir::new().unwrap();
        let repeated = HISTORY_MUTATION_ROLLOUT.lines().nth(3).unwrap();
        let content = format!("{HISTORY_MUTATION_ROLLOUT}{repeated}\n");
        let path = write_rollout(&dir, "rollout-repeat.jsonl", &content);

        let messages = parse_trae_cli_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 112);
    }

    #[test]
    fn token_usage_record_is_ignored_when_token_count_is_present() {
        // Codex-style rollouts write both records for one response; the
        // `token_count` accounting is the one that counts.
        let dir = TempDir::new().unwrap();
        let usage_record = r#"{"timestamp":"2026-08-01T18:07:14.000Z","type":"token_usage_record","payload":{"thread_id":"019fbcca-9fd4-7d20-83dc-0762b2f839b3","turn_id":"turn-1","response_id":"resp_1","usage":{"input_tokens":4200,"cached_input_tokens":3600,"output_tokens":180,"reasoning_output_tokens":64,"total_tokens":4380}}}"#;
        let mut lines: Vec<&str> = TOKEN_COUNT_ROLLOUT.lines().collect();
        lines.insert(5, usage_record);
        let content = format!("{}\n", lines.join("\n"));
        let path = write_rollout(&dir, "rollout-both.jsonl", &content);

        let messages = parse_trae_cli_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 4380);
    }

    #[test]
    fn zero_token_count_rollout_does_not_fall_back_to_usage_records() {
        let dir = TempDir::new().unwrap();
        let zeroed = TOKEN_COUNT_ROLLOUT
            .replace(r#""input_tokens":4200"#, r#""input_tokens":0"#)
            .replace(
                r#""cached_input_tokens":3600"#,
                r#""cached_input_tokens":0"#,
            )
            .replace(r#""output_tokens":180"#, r#""output_tokens":0"#)
            .replace(
                r#""reasoning_output_tokens":64"#,
                r#""reasoning_output_tokens":0"#,
            );
        let usage_record = r#"{"timestamp":"2026-08-01T18:07:14.000Z","type":"token_usage_record","payload":{"response_id":"resp_1","usage":{"input_tokens":10,"output_tokens":1}}}"#;
        let content = format!("{zeroed}{usage_record}\n");
        let path = write_rollout(&dir, "rollout-zero.jsonl", &content);

        assert!(parse_trae_cli_file(&path).is_empty());
    }

    #[test]
    fn usage_record_for_another_thread_is_not_counted() {
        let dir = TempDir::new().unwrap();
        let content = HISTORY_MUTATION_ROLLOUT.replace(
            r#""payload":{"response_id":"resp_1""#,
            r#""payload":{"thread_id":"some-other-thread","response_id":"resp_1""#,
        );
        let path = write_rollout(&dir, "rollout-other-thread.jsonl", &content);

        assert!(parse_trae_cli_file(&path).is_empty());
    }

    #[test]
    fn compressed_history_mutation_rollout_is_read() {
        let dir = TempDir::new().unwrap();
        let compressed = zstd::encode_all(HISTORY_MUTATION_ROLLOUT.as_bytes(), 0).unwrap();
        let path = dir.path().join("rollout-compressed.jsonl.zst");
        std::fs::write(&path, compressed).unwrap();

        let messages = parse_trae_cli_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "rollout-compressed");
        assert_eq!(messages[0].tokens.total(), 112);
    }

    #[test]
    fn injected_user_context_is_not_a_turn_start() {
        let dir = TempDir::new().unwrap();
        let content = HISTORY_MUTATION_ROLLOUT.replace(
            "Inspect the parser.",
            "<environment_context>cwd=/home/user/code/app</environment_context>",
        );
        let path = write_rollout(&dir, "rollout-injected.jsonl", &content);

        let messages = parse_trae_cli_file(&path);
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].is_turn_start);
    }

    // Legacy TRAE CLI (v1 / CoCo) Jaeger span fixture: one `user.prompt` turn
    // with two streaming LLM calls (each emitting nested `model.call` ->
    // `model.real_call` -> `model.stream` -> `model.stream.eino` spans, flushed
    // leaf-first as Jaeger does) plus a second `user.prompt` turn.
    const COCO_TRACES_STREAMING: &str = concat!(
        r#"{"traceID":"trace001","spanID":"eino01","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"stream01"}],"startTime":1778847748052000,"duration":3520000,"tags":[{"key":"span.category","type":"string","value":"model.stream.eino"},{"key":"model.name","type":"string","value":"GPT-5.4"},{"key":"input.messages","type":"string","value":"large payload skipped"},{"key":"usage.input_tokens","type":"int64","value":25952},{"key":"usage.output_tokens","type":"int64","value":367},{"key":"usage.cache_read_tokens","type":"int64","value":6656},{"key":"usage.reasoning_tokens","type":"int64","value":218},{"key":"usage.total_tokens","type":"int64","value":26319}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"stream01","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"real01"}],"startTime":1778847748051000,"duration":3521000,"tags":[{"key":"span.category","type":"string","value":"model.stream"}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"real01","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"call01"}],"startTime":1778847748050000,"duration":3522000,"tags":[{"key":"span.category","type":"string","value":"model.real_call"},{"key":"agent.name","type":"string","value":"TraeCli"},{"key":"request.id","type":"string","value":"req-1"},{"key":"model.name","type":"string","value":"GPT-5.4"},{"key":"usage.input_tokens","type":"int64","value":25952},{"key":"usage.output_tokens","type":"int64","value":367},{"key":"usage.cache_read_tokens","type":"int64","value":6656},{"key":"usage.reasoning_tokens","type":"int64","value":0},{"key":"usage.total_tokens","type":"int64","value":26319}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"call01","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"agent01"}],"startTime":1778847748049000,"duration":3523000,"tags":[{"key":"span.category","type":"string","value":"model.call"},{"key":"agent.name","type":"string","value":"TraeCli"},{"key":"model.name","type":"string","value":"GPT-5.4"},{"key":"usage.input_tokens","type":"int64","value":25952},{"key":"usage.output_tokens","type":"int64","value":367},{"key":"usage.cache_read_tokens","type":"int64","value":6656},{"key":"usage.reasoning_tokens","type":"int64","value":0},{"key":"usage.total_tokens","type":"int64","value":26319}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"eino02","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"stream02"}],"startTime":1778847755000000,"duration":1500000,"tags":[{"key":"span.category","type":"string","value":"model.stream.eino"},{"key":"model.name","type":"string","value":"GPT-5.4"},{"key":"usage.input_tokens","type":"int64","value":26536},{"key":"usage.output_tokens","type":"int64","value":299},{"key":"usage.cache_read_tokens","type":"int64","value":26240},{"key":"usage.reasoning_tokens","type":"int64","value":66},{"key":"usage.total_tokens","type":"int64","value":26835}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"stream02","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"real02"}],"startTime":1778847754999000,"duration":1501000,"tags":[{"key":"span.category","type":"string","value":"model.stream"}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"real02","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"call02"}],"startTime":1778847754998000,"duration":1502000,"tags":[{"key":"span.category","type":"string","value":"model.real_call"},{"key":"agent.name","type":"string","value":"TraeCli"},{"key":"model.name","type":"string","value":"GPT-5.4"},{"key":"usage.input_tokens","type":"int64","value":26536},{"key":"usage.output_tokens","type":"int64","value":299},{"key":"usage.cache_read_tokens","type":"int64","value":26240},{"key":"usage.reasoning_tokens","type":"int64","value":0},{"key":"usage.total_tokens","type":"int64","value":26835}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"call02","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"agent01"}],"startTime":1778847754997000,"duration":1503000,"tags":[{"key":"span.category","type":"string","value":"model.call"},{"key":"agent.name","type":"string","value":"TraeCli"},{"key":"model.name","type":"string","value":"GPT-5.4"},{"key":"usage.input_tokens","type":"int64","value":26536},{"key":"usage.output_tokens","type":"int64","value":299},{"key":"usage.cache_read_tokens","type":"int64","value":26240},{"key":"usage.reasoning_tokens","type":"int64","value":0},{"key":"usage.total_tokens","type":"int64","value":26835}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"agent01","operationName":"TraeCli","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"query01"}],"startTime":1778847748040000,"duration":9000000,"tags":[{"key":"span.category","type":"string","value":"agent.call"},{"key":"agent.name","type":"string","value":"TraeCli"},{"key":"session.id","type":"string","value":"sess-coco-001"}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"query01","operationName":"query.do","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"prompt01"}],"startTime":1778847748030000,"duration":9010000,"tags":[{"key":"span.category","type":"string","value":"query.do"},{"key":"session.id","type":"string","value":"sess-coco-001"}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"prompt01","operationName":"user.prompt","references":[],"startTime":1778847748000000,"duration":9050000,"tags":[{"key":"span.category","type":"string","value":"user.prompt"}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"eino03","operationName":"GPT-5.5","references":[{"refType":"CHILD_OF","traceID":"trace001","spanID":"prompt02"}],"startTime":1778847800000000,"duration":2000000,"tags":[{"key":"span.category","type":"string","value":"model.stream.eino"},{"key":"model.name","type":"string","value":"GPT-5.5"},{"key":"usage.input_tokens","type":"int64","value":500},{"key":"usage.output_tokens","type":"int64","value":50},{"key":"usage.cache_read_tokens","type":"int64","value":100},{"key":"usage.reasoning_tokens","type":"int64","value":10},{"key":"usage.total_tokens","type":"int64","value":550}]}"#,
        "\n",
        r#"{"traceID":"trace001","spanID":"prompt02","operationName":"user.prompt","references":[],"startTime":1778847799000000,"duration":3000000,"tags":[{"key":"span.category","type":"string","value":"user.prompt"}]}"#,
        "\n",
    );

    #[test]
    fn legacy_coco_traces_count_leaf_spans_once_and_preserve_reasoning() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("sess-coco-001");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("session.json"),
            r#"{"id":"sess-coco-001","metadata":{"cwd":"/home/user/code/legacy-app","model_name":"GPT-5.4"}}"#,
        )
        .unwrap();
        let trace_path = session_dir.join("traces.jsonl");
        std::fs::write(&trace_path, COCO_TRACES_STREAMING).unwrap();

        let messages = parse_trae_cli_file(&trace_path);
        assert_eq!(messages.len(), 3);

        // First call of turn 1: leaf `model.stream.eino` counted once, reasoning preserved.
        let m0 = &messages[0];
        assert_eq!(m0.client, "trae-cli");
        assert_eq!(m0.model_id, "GPT-5.4");
        assert_eq!(m0.provider_id, "trae");
        assert_eq!(m0.session_id, "sess-coco-001");
        assert_eq!(m0.tokens.input, 19_296);
        assert_eq!(m0.tokens.cache_read, 6_656);
        assert_eq!(m0.tokens.output, 149);
        assert_eq!(m0.tokens.reasoning, 218);
        assert_eq!(m0.tokens.total(), 26_319);
        assert_eq!(m0.timestamp, 1_778_847_748_052);
        assert_eq!(m0.duration_ms, Some(3_520));
        assert_eq!(m0.agent.as_deref(), Some("TRAE CLI"));
        assert_eq!(
            m0.workspace_key.as_deref(),
            Some("/home/user/code/legacy-app")
        );
        assert!(m0.is_turn_start);
        assert_eq!(
            m0.dedup_key.as_deref(),
            Some("trae-cli:coco:sess-coco-001:trace001:eino01")
        );

        // Second call of turn 1: not a turn start.
        let m1 = &messages[1];
        assert_eq!(m1.tokens.input, 296);
        assert_eq!(m1.tokens.cache_read, 26_240);
        assert_eq!(m1.tokens.output, 233);
        assert_eq!(m1.tokens.reasoning, 66);
        assert_eq!(m1.tokens.total(), 26_835);
        assert!(!m1.is_turn_start);

        // First call of turn 2: starts a new turn.
        let m2 = &messages[2];
        assert_eq!(m2.model_id, "GPT-5.5");
        assert_eq!(m2.tokens.input, 400);
        assert_eq!(m2.tokens.cache_read, 100);
        assert_eq!(m2.tokens.output, 40);
        assert_eq!(m2.tokens.reasoning, 10);
        assert_eq!(m2.tokens.total(), 550);
        assert!(m2.is_turn_start);
    }

    #[test]
    fn legacy_coco_traces_handle_failover_subagent_generate_and_fallback() {
        let dir = TempDir::new().unwrap();
        let session_dir = dir.path().join("sess-edge-cases");
        std::fs::create_dir_all(&session_dir).unwrap();
        let trace_path = session_dir.join("traces.jsonl");

        let content = concat!(
            // Failed primary attempt (no usage) + succeeded failover child under one model.call.
            r#"{"traceID":"t1","spanID":"fail1","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","traceID":"t1","spanID":"mcall1"}],"startTime":1778847700000000,"duration":500000,"tags":[{"key":"span.category","value":"model.real_call"},{"key":"error","value":"stream error"}]}"#,
            "\n",
            r#"{"traceID":"t1","spanID":"eino_ok","operationName":"GPT-5.5","references":[{"refType":"CHILD_OF","traceID":"t1","spanID":"real_ok"}],"startTime":1778847701000000,"duration":1000000,"tags":[{"key":"span.category","value":"model.stream.eino"},{"key":"model.name","value":"GPT-5.5"},{"key":"usage.input_tokens","value":1000},{"key":"usage.output_tokens","value":200},{"key":"usage.cache_read_tokens","value":200},{"key":"usage.reasoning_tokens","value":50}]}"#,
            "\n",
            r#"{"traceID":"t1","spanID":"real_ok","operationName":"GPT-5.5","references":[{"refType":"CHILD_OF","traceID":"t1","spanID":"mcall1"}],"startTime":1778847701000000,"duration":1000000,"tags":[{"key":"span.category","value":"model.real_call"},{"key":"agent.name","value":"Explore"},{"key":"parent_tool_call.id","value":"call_sub_1"},{"key":"model.name","value":"GPT-5.5"},{"key":"usage.input_tokens","value":1000},{"key":"usage.output_tokens","value":200},{"key":"usage.cache_read_tokens","value":200},{"key":"usage.reasoning_tokens","value":0}]}"#,
            "\n",
            r#"{"traceID":"t1","spanID":"mcall1","operationName":"GPT-5.4","references":[],"startTime":1778847700000000,"duration":2000000,"tags":[{"key":"span.category","value":"model.call"},{"key":"model.name","value":"GPT-5.5"},{"key":"usage.input_tokens","value":1000},{"key":"usage.output_tokens","value":200},{"key":"usage.cache_read_tokens","value":200},{"key":"usage.reasoning_tokens","value":0}]}"#,
            "\n",
            // Non-streaming `model.generate` leaf with `value` before `key` in tag JSON.
            r#"{"traceID":"t2","spanID":"gen1","operationName":"Kimi-K2.6","references":[],"startTime":1778847710000000,"duration":800000,"tags":[{"value":"model.generate","key":"span.category"},{"value":"Kimi-K2.6","key":"model.name"},{"value":300,"key":"usage.input_tokens"},{"value":40,"key":"usage.output_tokens"}]}"#,
            "\n",
            // Orphan `model.real_call` whose leaf child was never flushed (fallback).
            r#"{"traceID":"t3","spanID":"orphan_real","operationName":"GPT-5.4 #2","references":[],"startTime":1778847720000000,"duration":400000,"tags":[{"key":"span.category","value":"model.real_call"},{"key":"usage.input_tokens","value":500},{"key":"usage.output_tokens","value":25}]}"#,
            "\n",
            // Duplicate spanID and malformed line must be ignored cleanly.
            r#"{"traceID":"t3","spanID":"orphan_real","operationName":"GPT-5.4 #2","references":[],"startTime":1778847720000000,"duration":400000,"tags":[{"key":"span.category","value":"model.real_call"},{"key":"usage.input_tokens","value":500},{"key":"usage.output_tokens","value":25}]}"#,
            "\n",
            "not valid json\n",
        );
        std::fs::write(&trace_path, content).unwrap();

        let messages = parse_trae_cli_file(&trace_path);
        assert_eq!(messages.len(), 3);

        // 1. Failover subagent span
        assert_eq!(messages[0].model_id, "GPT-5.5");
        assert_eq!(messages[0].agent.as_deref(), Some("TRAE CLI Subagent"));
        assert_eq!(messages[0].tokens.total(), 1200);
        assert_eq!(messages[0].tokens.reasoning, 50);
        assert_eq!(messages[0].session_id, "sess-edge-cases");

        // 2. Non-streaming model.generate
        assert_eq!(messages[1].model_id, "Kimi-K2.6");
        assert_eq!(messages[1].agent.as_deref(), Some("TRAE CLI"));
        assert_eq!(messages[1].tokens.total(), 340);

        // 3. Truncated fallback strips " #2" retry suffix and deduplicates repeated spanID
        assert_eq!(messages[2].model_id, "GPT-5.4");
        assert_eq!(messages[2].tokens.total(), 525);
    }

    #[test]
    fn legacy_coco_traces_tolerate_cyclic_parent_references() {
        let dir = TempDir::new().unwrap();
        let trace_path = dir.path().join("traces.jsonl");
        let content = concat!(
            r#"{"traceID":"t1","spanID":"self_loop","operationName":"GPT-5.4","references":[{"refType":"CHILD_OF","spanID":"self_loop"}],"startTime":1778847700000000,"duration":100000,"tags":[{"key":"model.name","value":"GPT-5.4"},{"key":"usage.input_tokens","value":100},{"key":"usage.output_tokens","value":20}]}"#,
            "\n",
        );
        std::fs::write(&trace_path, content).unwrap();

        let messages = parse_trae_cli_file(&trace_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 120);
    }

    #[test]
    fn legacy_coco_traces_use_start_anchored_timestamp_and_omit_sub_ms_duration() {
        let dir = TempDir::new().unwrap();
        let trace_path = dir.path().join("traces.jsonl");
        let content = concat!(
            r#"{"traceID":"t1","spanID":"sub_ms","operationName":"GPT-5.4","references":[],"startTime":1778847700123000,"duration":500,"tags":[{"key":"model.name","value":"GPT-5.4"},{"key":"usage.input_tokens","value":100},{"key":"usage.output_tokens","value":20}]}"#,
            "\n",
        );
        std::fs::write(&trace_path, content).unwrap();

        let messages = parse_trae_cli_file(&trace_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, 1_778_847_700_123);
        assert_eq!(messages[0].duration_ms, None);
    }
}
