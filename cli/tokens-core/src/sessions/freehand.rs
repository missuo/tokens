//! Freehand harness session parser
//!
//! Freehand (https://github.com/microsoft/FreeHand) stores each session under
//! `${FREEHAND_HOME:-~/.freehand}/sessions/<session-id>/`:
//!
//! - `session.json` — `cwd`, `created` (offset-aware ISO-8601), optional `title`.
//! - `config.json` — the protocol `provider` (`openai-responses`, `openai-chat`,
//!   `anthropic`, `copilot`), the requested `model`, and the `api_base` endpoint.
//! - `.state/meta.json` — cumulative session counters (`t0`, `model_calls`,
//!   `input_tokens`, `cached_tokens`, `cache_write_tokens`, `output_tokens`,
//!   `reasoning_tokens`).
//!
//! Every model attempt is also traced losslessly under
//! `${FREEHAND_HOME:-~/.freehand}/trace/<session-id>/`: `requests.jsonl` pairs a
//! `kind: "request"` row (epoch-second `ts`, `frame` hash, `turn`) with its
//! `kind: "response"` outcome (`ok`, `ts`, `usage`), and `blobs.jsonl` holds
//! every distinct JSON value keyed by SHA-256. The request frame carries the
//! `model` sent for that call, so the trace gives per-call timestamps, accurate
//! per-day attribution, and mid-session `/model` switches; `/model` updates
//! `config.json` too, but only the trace records which calls used which model.
//!
//! Usage semantics (matching Freehand's `runtime/agent.py` and `stats.py`):
//! `input_tokens` already includes both cache reads and cache writes, and
//! `reasoning_tokens` is a subset of `output_tokens`. Tokens' buckets are
//! additive, so the parser subtracts those overlaps: `input` is the uncached
//! remainder, `output` excludes reasoning. Freehand's own `cost_usd` is an
//! estimate from its price table, not a provider bill, so it is deliberately
//! ignored and Tokens' pricing pass estimates cost.
//!
//! Fallback: a session that predates the call trace has no `trace/<id>/`
//! directory at all; its `.state/meta.json` totals become one session-level
//! message at `t0` (or `created`). A forked session clones `meta.json` but
//! starts a fresh trace directory, so when a trace directory exists without a
//! `requests.jsonl` the parser reports nothing rather than counting the
//! parent's copied totals a second time.

use super::utils::{
    file_modified_timestamp_ms, for_each_json_line, parse_timestamp_str, read_file_or_none,
};
use super::{CostSource, UnifiedMessage, normalize_workspace_key, workspace_label_from_key};
use crate::{TokenBreakdown, provider_identity};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const CLIENT_ID: &str = "freehand";
const UNKNOWN_MODEL: &str = "unknown";

fn read_json(path: &Path) -> Option<Value> {
    let bytes = read_file_or_none(path)?;
    serde_json::from_slice(&bytes).ok()
}

fn non_empty_string(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn int_field(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or(0).max(0)
}

fn nested_int(value: &Value, object: &str, key: &str) -> i64 {
    value
        .get(object)
        .and_then(|inner| inner.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0)
}

/// Split Freehand usage (input includes cached/cache-write, reasoning is a
/// subset of output) into Tokens' disjoint, additive buckets.
fn tokens_from_usage(
    input: i64,
    cached: i64,
    written: i64,
    output: i64,
    reasoning: i64,
) -> TokenBreakdown {
    let input = input.max(0);
    let cached = cached.max(0).min(input);
    let written = written.max(0).min(input - cached);
    let output = output.max(0);
    let reasoning = reasoning.max(0).min(output);
    TokenBreakdown {
        input: input - cached - written,
        output: output - reasoning,
        cache_read: cached,
        cache_write: written,
        reasoning,
    }
}

fn tokens_from_usage_json(usage: &Value) -> TokenBreakdown {
    tokens_from_usage(
        int_field(usage, "input_tokens"),
        nested_int(usage, "input_tokens_details", "cached_tokens"),
        nested_int(usage, "input_tokens_details", "cache_write_tokens"),
        int_field(usage, "output_tokens"),
        nested_int(usage, "output_tokens_details", "reasoning_tokens"),
    )
}

/// Provider attribution for one call.
///
/// Freehand's `provider` names the wire protocol rather than the vendor, so the
/// model id is consulted first (the codebase's usual hint), then a recognised
/// `api_base` host for opaque gateway/deployment model names, and only then
/// the protocol itself.
fn derive_provider(config: Option<&Value>, model: &str) -> String {
    let protocol = config
        .and_then(|cfg| cfg.get("provider"))
        .and_then(non_empty_string)
        .unwrap_or("");
    if let Some(provider) = provider_identity::inferred_provider_from_model(model) {
        return provider.to_string();
    }
    let api_base = config
        .and_then(|cfg| cfg.get("api_base"))
        .and_then(non_empty_string)
        .unwrap_or("");
    if let Some(provider) = provider_from_api_base(api_base) {
        return provider.to_string();
    }
    match protocol.to_ascii_lowercase().as_str() {
        "anthropic" => "anthropic".to_string(),
        "copilot" => "github-copilot".to_string(),
        _ => CLIENT_ID.to_string(),
    }
}

/// Lowercased hostname of an http(s) URL, without userinfo or port.
fn url_host(api_base: &str) -> Option<String> {
    let trimmed = api_base.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    let host_port = authority.rsplit('@').next()?;
    let host = host_port
        .split(':')
        .next()?
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn provider_from_api_base(api_base: &str) -> Option<&'static str> {
    let host = url_host(api_base)?;
    if host == "api.openai.com" {
        return Some("openai");
    }
    if host == "api.anthropic.com" {
        return Some("anthropic");
    }
    if host == "openrouter.ai" {
        return Some("openrouter");
    }
    if host == "api.deepseek.com" || host.ends_with(".deepseek.com") {
        return Some("deepseek");
    }
    if host == "api.moonshot.ai" || host == "api.moonshot.cn" {
        return Some("moonshotai");
    }
    if host == "dashscope.aliyuncs.com" || host == "dashscope-intl.aliyuncs.com" {
        return Some("qwen");
    }
    if host == "api.z.ai" || host == "open.bigmodel.cn" {
        return Some("zai");
    }
    if host == "api.minimax.io" || host == "api.minimax.cn" || host == "api.minimaxi.com" {
        return Some("minimax");
    }
    if host == "api.x.ai" {
        return Some("xai");
    }
    if host == "api.groq.com" {
        return Some("groq");
    }
    if host == "api.mistral.ai" {
        return Some("mistral");
    }
    if host.ends_with(".openai.azure.com") || host.ends_with(".services.ai.azure.com") {
        return Some("azure");
    }
    if host.contains("bedrock-runtime") && host.ends_with(".amazonaws.com") {
        return Some("bedrock");
    }
    if host.ends_with(".googleapis.com") {
        return Some("google");
    }
    None
}

fn reported_cost(usage: &Value) -> (f64, CostSource) {
    match usage.get("cost_usd").and_then(Value::as_f64) {
        Some(total) if total.is_finite() && total >= 0.0 => (total, CostSource::ProviderReported),
        _ => (0.0, CostSource::Unknown),
    }
}

/// Epoch seconds (integer or float) to epoch milliseconds.
fn epoch_seconds_to_ms(value: Option<&Value>) -> Option<i64> {
    let seconds = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some((seconds * 1000.0).round() as i64)
}

fn session_created_ms(value: Option<&Value>) -> Option<i64> {
    let raw = value?.as_str()?.trim();
    if let Some(ms) = parse_timestamp_str(raw) {
        return Some(ms);
    }
    for format in ["%Y-%m-%dT%H:%M:%S%z", "%Y-%m-%dT%H:%M:%S%.f%z"] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(raw, format) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

fn session_id_from_dir(session_dir: &Path) -> String {
    session_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

/// The Freehand home directory owning a scanned `sessions/<id>/session.json`.
fn freehand_home_for(session_json: &Path) -> Option<PathBuf> {
    let session_dir = session_json.parent()?;
    let sessions_dir = session_dir.parent()?;
    sessions_dir.parent().map(Path::to_path_buf)
}

/// Related files the parser reads for one session, watched by the cache
/// fingerprint so an appended trace or edited config/meta invalidates the
/// cached parse. Always returns the same entries (even when a file does not
/// exist yet) so the fingerprint union stays stable.
pub(crate) fn freehand_related_paths(session_json: &Path) -> Vec<(String, PathBuf)> {
    let session_dir = session_json
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let session_id = session_id_from_dir(&session_dir);
    let trace_dir =
        freehand_home_for(session_json).map(|home| home.join("trace").join(&session_id));
    let mut related = vec![
        ("config.json".to_string(), session_dir.join("config.json")),
        (
            ".state/meta.json".to_string(),
            session_dir.join(".state").join("meta.json"),
        ),
    ];
    if let Some(trace_dir) = trace_dir {
        related.push((
            "trace/requests.jsonl".to_string(),
            trace_dir.join("requests.jsonl"),
        ));
        related.push((
            "trace/blobs.jsonl".to_string(),
            trace_dir.join("blobs.jsonl"),
        ));
    }
    related
}

#[derive(Debug, Default)]
struct TraceCall {
    request_ts: Option<i64>,
    response_ts: Option<i64>,
    ok: bool,
    usage: Option<Value>,
    frame: Option<String>,
}

/// Parse the trace directory into per-call messages. Returns `None` when no
/// `requests.jsonl` exists, distinguishing "no trace" from "trace with no
/// usage".
fn parse_trace(
    trace_dir: &Path,
    config: Option<&Value>,
    fallback_model: &str,
    template: &MessageTemplate,
) -> Option<Vec<UnifiedMessage>> {
    let requests_path = trace_dir.join("requests.jsonl");
    if !requests_path.is_file() {
        return None;
    }

    // `requests.jsonl` is small (one short line per attempt and outcome);
    // parse it first so `blobs.jsonl` can be streamed looking only for the
    // frame hashes actually referenced (message blobs can be huge).
    let mut calls: HashMap<u64, TraceCall> = HashMap::new();
    let mut order: Vec<u64> = Vec::new();
    let mut seen_numbers: HashSet<u64> = HashSet::new();
    let mut wanted_frames: HashSet<String> = HashSet::new();
    for_each_json_line(&requests_path, &mut |_index, line| {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(number) = record.get("n").and_then(Value::as_u64) else {
            return;
        };
        match record.get("kind").and_then(Value::as_str) {
            Some("request") => {
                let call = calls.entry(number).or_default();
                if seen_numbers.insert(number) {
                    order.push(number);
                }
                call.request_ts = epoch_seconds_to_ms(record.get("ts"));
                if let Some(frame) = record.get("frame").and_then(non_empty_string) {
                    wanted_frames.insert(frame.to_string());
                    call.frame = Some(frame.to_string());
                }
            }
            Some("response") => {
                let call = calls.entry(number).or_default();
                if seen_numbers.insert(number) {
                    order.push(number);
                }
                // Only a successful, usage-bearing outcome counts; keep the
                // first one so a later duplicate (or a failed retry line) can
                // never overwrite or cancel it.
                if call.ok {
                    return;
                }
                let ok = record.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if !ok {
                    return;
                }
                if let Some(usage) = record.get("usage").filter(|value| value.is_object()) {
                    call.ok = true;
                    call.response_ts = epoch_seconds_to_ms(record.get("ts"));
                    call.usage = Some(usage.clone());
                }
            }
            _ => {}
        }
    });

    let frames = read_wanted_frames(&trace_dir.join("blobs.jsonl"), &wanted_frames);

    let mut messages = Vec::new();
    for number in order {
        let Some(call) = calls.get(&number) else {
            continue;
        };
        if !call.ok {
            continue;
        }
        let Some(usage) = call.usage.as_ref() else {
            continue;
        };
        let tokens = tokens_from_usage_json(usage);
        if tokens.total() == 0 {
            continue;
        }
        let timestamp = call
            .response_ts
            .or(call.request_ts)
            .unwrap_or(template.timestamp);
        if timestamp <= 0 {
            continue;
        }
        let frame_model = call
            .frame
            .as_deref()
            .and_then(|hash| frames.get(hash))
            .and_then(|frame| frame.get("model"))
            .and_then(non_empty_string);
        let model = frame_model
            .map(str::to_string)
            .filter(|model| !model.is_empty())
            .unwrap_or_else(|| fallback_model.to_string());
        let provider_id = derive_provider(config, &model);
        let (cost, cost_source) = reported_cost(usage);
        let mut message = template.message(number, timestamp, &model, &provider_id, tokens, cost);
        message.cost_source = cost_source;
        messages.push(message);
    }
    Some(messages)
}

/// Read only the referenced frames out of `blobs.jsonl`. Each line is
/// `{"h":"<sha256>","v":<json>}`; hashes for unreferenced (typically large
/// message) blobs are rejected from the line prefix before any JSON parse.
fn read_wanted_frames(path: &Path, wanted: &HashSet<String>) -> HashMap<String, Value> {
    let mut frames = HashMap::new();
    if wanted.is_empty() {
        return frames;
    }
    for_each_json_line(path, &mut |_index, line| {
        if !line.starts_with("{\"h\":\"") {
            return;
        }
        // `get` keeps a corrupted line with multi-byte characters inside the
        // hash window from panicking on a non-char-boundary slice.
        let Some(hash) = line.get(6..70) else {
            return;
        };
        if !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) || !wanted.contains(hash) {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if let Some(value) = record.get("v") {
            frames.insert(hash.to_string(), value.clone());
        }
    });
    frames
}

/// Session-level context shared by trace and meta parsing.
struct MessageTemplate {
    session_id: String,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    session_title: Option<String>,
    timestamp: i64,
}

impl MessageTemplate {
    fn message(
        &self,
        number: u64,
        timestamp: i64,
        model: &str,
        provider_id: &str,
        tokens: TokenBreakdown,
        cost: f64,
    ) -> UnifiedMessage {
        let mut message = UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            model,
            provider_id,
            &self.session_id,
            timestamp,
            tokens,
            cost,
            Some(format!(
                "freehand:{session_id}:{number}:{timestamp}",
                session_id = self.session_id
            )),
        );
        if self.workspace_key.is_some() {
            message.set_workspace(self.workspace_key.clone(), self.workspace_label.clone());
        }
        if self.session_title.is_some() {
            message.session_title = self.session_title.clone();
        }
        message
    }
}

/// Parse one Freehand session (`sessions/<session-id>/session.json`).
pub fn parse_freehand_session(session_json: &Path) -> Vec<UnifiedMessage> {
    let session_dir = match session_json.parent() {
        Some(dir) => dir,
        None => return Vec::new(),
    };
    let session = read_json(session_json).unwrap_or(Value::Null);
    let session_id = session_id_from_dir(session_dir);

    let config = read_json(&session_dir.join("config.json"));
    let config_model = config
        .as_ref()
        .and_then(|cfg| cfg.get("model"))
        .and_then(non_empty_string)
        .unwrap_or(UNKNOWN_MODEL)
        .to_string();

    let workspace_raw = session.get("cwd").and_then(non_empty_string).or_else(|| {
        config
            .as_ref()
            .and_then(|cfg| cfg.get("workdir"))
            .and_then(non_empty_string)
    });
    let normalized_workspace = workspace_raw.and_then(normalize_workspace_key).map(|key| {
        let label = workspace_label_from_key(&key);
        (key, label)
    });
    let (workspace_key, workspace_label) = match normalized_workspace {
        Some((key, label)) => (Some(key), label),
        None => (None, None),
    };
    let session_title = session
        .get("title")
        .and_then(non_empty_string)
        .map(str::to_string);
    let created_ms = session_created_ms(session.get("created"))
        .unwrap_or_else(|| file_modified_timestamp_ms(session_json));

    let template = MessageTemplate {
        session_id: session_id.clone(),
        workspace_key,
        workspace_label,
        session_title,
        timestamp: created_ms,
    };

    let trace_dir =
        freehand_home_for(session_json).map(|home| home.join("trace").join(&session_id));
    if let Some(trace_dir) = trace_dir {
        if let Some(trace_messages) =
            parse_trace(&trace_dir, config.as_ref(), &config_model, &template)
        {
            return trace_messages;
        }
        // A trace directory that exists without `requests.jsonl` is a session
        // whose agent initialized the trace (notably a fork, whose meta.json
        // was cloned from its parent). Its meta totals are not its own usage.
        if trace_dir.exists() {
            return Vec::new();
        }
    }

    // Fallback for sessions written before Freehand introduced the call
    // trace: one session-level message from `.state/meta.json`.
    let meta = match read_json(&session_dir.join(".state").join("meta.json")) {
        Some(meta) if meta.is_object() => meta,
        _ => return Vec::new(),
    };
    let model_calls = int_field(&meta, "model_calls");
    if model_calls <= 0 {
        return Vec::new();
    }
    let tokens = tokens_from_usage(
        int_field(&meta, "input_tokens"),
        int_field(&meta, "cached_tokens"),
        int_field(&meta, "cache_write_tokens"),
        int_field(&meta, "output_tokens"),
        int_field(&meta, "reasoning_tokens"),
    );
    if tokens.total() == 0 {
        return Vec::new();
    }
    let timestamp = epoch_seconds_to_ms(meta.get("t0")).unwrap_or(created_ms);
    if timestamp <= 0 {
        return Vec::new();
    }
    let provider_id = derive_provider(config.as_ref(), &config_model);
    let mut message = UnifiedMessage::new_with_dedup(
        CLIENT_ID,
        &config_model,
        provider_id,
        &session_id,
        timestamp,
        tokens,
        0.0,
        Some(format!("freehand:meta:{session_id}")),
    );
    if template.workspace_key.is_some() {
        message.set_workspace(
            template.workspace_key.clone(),
            template.workspace_label.clone(),
        );
    }
    if template.session_title.is_some() {
        message.session_title = template.session_title.clone();
    }
    message.message_count = model_calls.clamp(1, i64::from(i32::MAX)) as i32;
    vec![message]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::CostSource;
    use std::fs;
    use std::io::Write;

    struct Fixture {
        _dir: tempfile::TempDir,
        session_json: PathBuf,
        session_dir: PathBuf,
        trace_dir: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let session_dir = home.join("sessions").join("20261211-141354-406d54");
        let trace_dir = home.join("trace").join("20261211-141354-406d54");
        fs::create_dir_all(session_dir.join(".state")).unwrap();
        fs::write(
            session_dir.join("session.json"),
            r#"{"id":"20261211-141354-406d54","cwd":"/home/alice/repo","created":"2026-12-11T14:13:54+0900","title":"Fix parser"}"#,
        )
        .unwrap();
        fs::write(
            session_dir.join("config.json"),
            r#"{"provider":"openai-chat","model":"gpt-5.1","api_base":"https://api.openai.com/v1"}"#,
        )
        .unwrap();
        Fixture {
            session_json: session_dir.join("session.json"),
            session_dir,
            trace_dir,
            _dir: dir,
        }
    }

    fn write_lines(path: &Path, lines: &[String]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = fs::File::create(path).unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn blob_line(hash: &str, value: &serde_json::Value) -> String {
        format!("{{\"h\":\"{}\",\"v\":{}}}", hash, value)
    }

    fn hash_for(seed: char) -> String {
        std::iter::repeat_n(seed, 64).collect()
    }

    #[test]
    fn parses_trace_calls_with_model_switch_and_disjoint_buckets() {
        let fx = fixture();
        let frame_a = hash_for('a');
        let frame_b = hash_for('b');
        let message_blob = hash_for('f');
        write_lines(
            &fx.trace_dir.join("blobs.jsonl"),
            &[
                // A huge unreferenced message blob that must not be consulted.
                blob_line(
                    &message_blob,
                    &serde_json::json!({"role":"user","content":"ignored"}),
                ),
                blob_line(
                    &frame_a,
                    &serde_json::json!({"model":"gpt-5.1","messages":"<items>"}),
                ),
                blob_line(
                    &frame_b,
                    &serde_json::json!({"model":"claude-sonnet-4-6","messages":"<items>"}),
                ),
            ],
        );
        write_lines(
            &fx.trace_dir.join("requests.jsonl"),
            &[
                // Failed attempt: must not count.
                r#"{"n":1,"kind":"request","ts":1796966035.09,"turn":1,"frame":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string(),
                r#"{"n":1,"kind":"response","ts":1796966036.0,"ok":false,"status":429,"error":"rate limited"}"#.to_string(),
                // Successful call with cache + reasoning.
                r#"{"n":2,"kind":"request","ts":1796966100.0,"turn":2,"frame":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#.to_string(),
                r#"{"n":2,"kind":"response","ts":1796966101.5,"ok":true,"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":400,"cache_write_tokens":100},"output_tokens":80,"output_tokens_details":{"reasoning_tokens":30}}}"#.to_string(),
                // Later call switched model; key order in lines is intentionally different.
                r#"{"kind":"request","frame":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","ts":1796966500.0,"turn":3,"n":3}"#.to_string(),
                r#"{"kind":"response","ok":true,"usage":{"output_tokens":20,"input_tokens":500,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}},"ts":1796966502.0,"n":3}"#.to_string(),
            ],
        );

        let messages = parse_freehand_session(&fx.session_json);
        assert_eq!(messages.len(), 2);
        let first = &messages[0];
        assert_eq!(first.client, "freehand");
        assert_eq!(first.session_id, "20261211-141354-406d54");
        assert_eq!(first.model_id, "gpt-5.1");
        assert_eq!(first.provider_id, "openai");
        assert_eq!(first.timestamp, 1_796_966_101_500);
        assert_eq!(
            first.tokens,
            TokenBreakdown {
                input: 500,
                output: 50,
                cache_read: 400,
                cache_write: 100,
                reasoning: 30,
            }
        );
        assert_eq!(first.tokens.total(), 1080);
        assert_eq!(first.cost_source, CostSource::Unknown);
        assert_eq!(first.workspace_key.as_deref(), Some("/home/alice/repo"));
        assert_eq!(first.session_title.as_deref(), Some("Fix parser"));
        assert_eq!(
            first.dedup_key.as_deref(),
            Some("freehand:20261211-141354-406d54:2:1796966101500")
        );

        let second = &messages[1];
        assert_eq!(second.model_id, "claude-sonnet-4-6");
        assert_eq!(second.provider_id, "anthropic");
        assert_eq!(second.timestamp, 1_796_966_502_000);
        assert_eq!(second.tokens.input, 500);
        assert_eq!(second.tokens.output, 20);
        assert_eq!(second.session_title.as_deref(), Some("Fix parser"));
    }

    #[test]
    fn uses_provider_reported_cost_when_trace_carries_one() {
        let fx = fixture();
        let frame = hash_for('c');
        write_lines(
            &fx.trace_dir.join("blobs.jsonl"),
            &[blob_line(
                &frame,
                &serde_json::json!({"model":"opaque-model"}),
            )],
        );
        write_lines(
            &fx.trace_dir.join("requests.jsonl"),
            &[
                r#"{"n":1,"kind":"request","ts":1796966035.0,"turn":1,"frame":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"}"#.to_string(),
                r#"{"n":1,"kind":"response","ts":1796966036.0,"ok":true,"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens":10,"output_tokens_details":{"reasoning_tokens":0},"cost_usd":0.25}}"#.to_string(),
            ],
        );
        let messages = parse_freehand_session(&fx.session_json);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].cost, 0.25);
        assert_eq!(messages[0].cost_source, CostSource::ProviderReported);
        // Unknown model spelling falls back to the configured api_base host.
        assert_eq!(messages[0].provider_id, "openai");
    }

    #[test]
    fn falls_back_to_meta_when_session_predates_the_trace() {
        let fx = fixture();
        fs::write(
            fx.session_dir.join(".state").join("meta.json"),
            r#"{"t0":1796966000.25,"model_calls":3,"input_tokens":1000,"cached_tokens":300,"cache_write_tokens":50,"output_tokens":100,"reasoning_tokens":25,"cost_usd":0.99}"#,
        )
        .unwrap();
        let messages = parse_freehand_session(&fx.session_json);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.model_id, "gpt-5.1");
        assert_eq!(msg.provider_id, "openai");
        assert_eq!(msg.timestamp, 1_796_966_000_250);
        assert_eq!(
            msg.tokens,
            TokenBreakdown {
                input: 650,
                output: 75,
                cache_read: 300,
                cache_write: 50,
                reasoning: 25,
            }
        );
        assert_eq!(msg.message_count, 3);
        assert_eq!(msg.cost, 0.0);
        assert_eq!(msg.cost_source, CostSource::Unknown);
        assert_eq!(
            msg.dedup_key.as_deref(),
            Some("freehand:meta:20261211-141354-406d54")
        );
    }

    #[test]
    fn renamed_session_reads_the_trace_for_its_directory() {
        let fx = fixture();
        fs::write(&fx.session_json, r#"{"id":"original"}"#).unwrap();
        let old_trace = fx.trace_dir.with_file_name("original");
        for (dir, count) in [(&old_trace, 71), (&fx.trace_dir, 23)] {
            write_lines(
                &dir.join("requests.jsonl"),
                &[serde_json::json!({
                    "n": 1, "kind": "response", "ts": 1796966036, "ok": true,
                    "usage": {"input_tokens": count}
                }).to_string()],
            );
        }
        let messages = parse_freehand_session(&fx.session_json);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "20261211-141354-406d54");
        assert_eq!(messages[0].tokens.input, 23);
    }

    #[test]
    fn fork_with_fresh_trace_dir_does_not_recount_copied_meta() {
        let fx = fixture();
        // A forked session has a cloned meta.json but a trace directory with
        // no requests.jsonl: the parent's totals must not count again.
        fs::write(
            fx.session_dir.join(".state").join("meta.json"),
            r#"{"t0":1796966000.0,"model_calls":7,"input_tokens":1000,"output_tokens":100}"#,
        )
        .unwrap();
        fs::create_dir_all(&fx.trace_dir).unwrap();
        assert!(parse_freehand_session(&fx.session_json).is_empty());

        // Once the fork makes its own call the trace is authoritative.
        write_lines(
            &fx.trace_dir.join("requests.jsonl"),
            &[
                r#"{"n":1,"kind":"request","ts":1796967000.0,"turn":8,"frame":"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"}"#.to_string(),
                r#"{"n":1,"kind":"response","ts":1796967001.0,"ok":true,"usage":{"input_tokens":20,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":0}}}"#.to_string(),
            ],
        );
        let messages = parse_freehand_session(&fx.session_json);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 25);
    }

    #[test]
    fn ignores_empty_sessions_and_tolerates_corrupt_or_missing_files() {
        let fx = fixture();
        // No trace, no meta -> nothing.
        assert!(parse_freehand_session(&fx.session_json).is_empty());

        // Trace with corrupt lines and zero-usage response -> nothing.
        write_lines(
            &fx.trace_dir.join("requests.jsonl"),
            &[
                "not json".to_string(),
                r#"{"n":1,"kind":"request","ts":1796966035.0,"turn":1,"frame":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#.to_string(),
                r#"{"n":1,"kind":"response","ts":1796966036.0,"ok":true,"usage":{"input_tokens":0,"output_tokens":0}}"#.to_string(),
            ],
        );
        assert!(parse_freehand_session(&fx.session_json).is_empty());
    }

    #[test]
    fn provider_derivation_prefers_model_then_host_then_protocol() {
        let openrouter =
            serde_json::json!({"provider":"openai-chat","api_base":"https://openrouter.ai/api/v1"});
        assert_eq!(
            derive_provider(Some(&openrouter), "anthropic/claude-opus-5.5"),
            "anthropic"
        );
        assert_eq!(
            derive_provider(Some(&openrouter), "opaque-model"),
            "openrouter"
        );

        let azure = serde_json::json!({"provider":"openai-responses","api_base":"https://my-res.openai.azure.com/openai/v1"});
        assert_eq!(derive_provider(Some(&azure), "my-deployment"), "azure");

        let anthropic =
            serde_json::json!({"provider":"anthropic","api_base":"https://gateway.example/v1"});
        assert_eq!(
            derive_provider(Some(&anthropic), "opaque-model"),
            "anthropic"
        );

        let copilot = serde_json::json!({"provider":"copilot"});
        assert_eq!(
            derive_provider(Some(&copilot), "opaque-model"),
            "github-copilot"
        );
        assert_eq!(derive_provider(Some(&copilot), "gpt-5"), "openai");

        let local =
            serde_json::json!({"provider":"openai-chat","api_base":"http://127.0.0.1:60082/v1"});
        assert_eq!(derive_provider(Some(&local), "opaque-model"), "freehand");
        assert_eq!(derive_provider(None, "opaque-model"), "freehand");
    }

    #[test]
    fn url_host_strips_scheme_userinfo_port_and_path() {
        assert_eq!(
            url_host("https://user:pass@api.example.com:8443/v1?x=1").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            url_host("http://127.0.0.1:60082/v1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(url_host("not-a-url"), None);
    }

    #[test]
    fn token_buckets_clamp_malformed_overlaps() {
        let tokens = tokens_from_usage(100, 150, 50, 10, 40);
        assert_eq!(tokens.input, 0);
        assert_eq!(tokens.cache_read, 100);
        assert_eq!(tokens.cache_write, 0);
        assert_eq!(tokens.output, 0);
        assert_eq!(tokens.reasoning, 10);
        assert_eq!(tokens.total(), 110);
    }

    #[test]
    fn freehand_related_paths_are_stable_for_existing_and_missing_files() {
        let fx = fixture();
        let related = freehand_related_paths(&fx.session_json);
        let suffixes: Vec<&str> = related.iter().map(|(suffix, _)| suffix.as_str()).collect();
        assert_eq!(
            suffixes,
            vec![
                "config.json",
                ".state/meta.json",
                "trace/requests.jsonl",
                "trace/blobs.jsonl"
            ]
        );
        assert_eq!(related[2].1, fx.trace_dir.join("requests.jsonl"));
        assert_eq!(related[3].1, fx.trace_dir.join("blobs.jsonl"));
    }
}
